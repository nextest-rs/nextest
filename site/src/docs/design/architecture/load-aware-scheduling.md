---
icon: material/scale-balance
sidebar_icon: false
description: Design document describing how concurrent nextest runs share a machine's test capacity.
---

# Load-aware scheduling

!!! abstract "Design document"

    This is a design document intended for nextest contributors and curious readers.

With [load-aware scheduling](../../features/load-aware-scheduling.md), the nextest runs on a machine share one test capacity, which follows the machine's CPU and memory load. This document describes how the runs coordinate, how the capacity moves, and the alternatives that were considered.

## Design principles

* **Waiting is not running.** The time a test waits for capacity must count toward neither its timeouts nor its duration. Otherwise, the feature would cause the very timeouts it is meant to prevent.
* **Nextest stays the scheduler.** Test selection, priorities, test groups, cancellation, retries, timeouts, and job control work as they do without the feature. There is no new protocol with test binaries.
* **One dimension.** The capacity is counted in test threads, weighted by the existing [`threads-required`](../../configuration/threads-required.md). Memory is not modeled as a resource: memory pressure only slows down or reverses growth.
* **No daemon and no privileges.** Runs coordinate through a file, and read counters that any user can read.
* **Failures must not break test runs.** If coordination fails, the run warns and proceeds as it would without the feature.

## Where tests wait

A test waits after nextest's own scheduler has picked it (bounded by the number of test threads and by [test groups](../../configuration/test-groups.md)), and before the executor reports it to the [dispatcher](runner-loop.md) as started. So:

* A waiting test is not running: it counts as running, and its clock starts, only at admission. Until then, the progress bar and [status queries](../../reporting.md#live-output) show it as waiting.
* A waiting test holds its place in nextest's own scheduler, including its test group's slot. Load-aware scheduling only ever runs fewer tests at once than nextest would without it.
* Setup scripts do not wait.

A test that is admitted within 20 ms is never reported as waiting, so in a run with room, nothing changes in the output. Once that time has passed, the executor tells the dispatcher, which can then reach the test to query it or to end it.

## The per-run gate

Each run has a gate: a queue of waiting tests in the order nextest picked them, each with a weight (its `threads-required`, capped at the number of test threads). The head of the queue is admitted when the run's held threads plus its weight fit the run's share, **or when nothing of the run is running**. That floor guarantees that every run makes progress, and that a test heavier than its run's share still runs, alone. Keeping the queue in order preserves nextest's priorities, and keeps a heavy test from being overtaken forever.

The gate is owned by an actor: a thread per run, since ledger access is blocking file I/O. Tests communicate with it over a channel:

* A test sends an admission request carrying a one-shot reply channel, and waits for the reply, which carries a guard.
* Dropping the guard sends a release. Sending does not block, so this works in `Drop`.
* A test that stops waiting (because the run was cancelled) drops its end of the reply channel, and the actor skips it.
* A test's process is registered with the actor from its spawn until it is reaped, so that the actor can measure how long the run's tests wait for a CPU.

Between requests, the actor syncs with the ledger: 100 ms after what the run holds or wants changes (so that the brief dip between one test finishing and the next one starting is not synced at all), every 250 ms while tests wait, and otherwise every second as a heartbeat. The actor syncs once before any test is admitted, so that the first tests start at the run's share instead of one at a time. After each sync, it publishes a snapshot over a watch channel, which the dispatcher turns into events for the reporter.

## The ledger

The runs coordinate through a small JSON file, the ledger. It holds:

* `minor`: the newest minor format version that wrote the file (see [_Compatibility_](#compatibility) below).
* `capacity`: the machine-wide capacity in test threads, when it was last updated, the raw counters it was computed from, and why it is held back, if it is.
* `runs`: an entry per run, keyed by run ID. An entry records the threads the run holds, the threads it wants (held plus those of its waiting tests, capped at its test threads), its running tests, how long they waited for a CPU, and a heartbeat. Until a run's first test asks for admission (for example, while setup scripts run), the run wants all of its test threads.

Every access takes an exclusive lock on the file (`flock` on Unix, `LockFileEx` on Windows), reads it, applies one sync, and writes it back. The kernel releases the lock if the holder dies. A run waits up to 20 ms for the lock, so that the run's tests are never held up by a slow sync. If another run still holds it, the run keeps its share, and retries with backoff: after 50 ms, then after twice as long each time, up to a second. Each delay is cut to a random point in its upper half, so that runs that found the lock held at the same time do not retry at the same time.

The lock is held for a fraction of a millisecond, but every run waits for its holder, so a holder that is descheduled while it holds the lock holds up all of them: a priority inversion. That happens when nextest runs at a low priority on a saturated machine. On Windows, a thread of a process in the idle priority class (for example, one started with `start /low`, or one whose executable is given that class through the `PerfOptions` of the Image File Execution Options) gets no CPU at all while threads of normal priority are ready to run, until the scheduler's boost for starved threads picks it up, after about 4 seconds. So on Windows, if nextest runs in the idle or below-normal priority class, the thread that uses the ledger raises its priority to `THREAD_PRIORITY_TIME_CRITICAL` until it is done: in those classes, that is as high as any thread of the normal priority class gets. In higher classes, threads of normal priority cannot starve it, so its priority is left alone. It also releases the lock before it closes the file, so that whatever closing involves (such as a file system filter that scans a modified file) happens outside the lock. On Unix, an unprivileged process cannot raise its priority again once it was lowered, and a lower priority (a higher `nice` value) shrinks a thread's share of the CPU rather than starving it.

The ledger needs no cleanup to stay correct:

* A run whose heartbeat is more than 3 seconds old is dropped. This covers crashed runs, and runs suspended with Ctrl-Z (whose tests are suspended too).
* The file is overwritten in place, then truncated. A writer killed midway leaves either the old contents or a file that does not parse. The latter is read as empty, and every live run rewrites its own entry within one sync.
* A capacity that nobody has updated for 5 seconds is reinitialized to half the CPUs, so that a run starting long after the last one does not act on an old reading.
* A removed directory is recreated.
* After 3 seconds in which every sync found the ledger unusable (for example, because it could not be written), a run admits tests freely until the ledger works again.
* A ledger that is locked is not unusable, though: other runs use it, and if its holder is slow to release it, the most likely reason is that the machine is saturated, where admitting more tests would make things worse. So a run that finds the ledger locked keeps the share of its last successful sync (or, before the first one, admits a test at a time), however long that lasts. Finding it locked also ends a suspension because the ledger could not be used. Since the gate admits a test whenever nothing of its run is running, a ledger lock held by a stopped process slows the other runs down to their last shares, but cannot stall them.

By default, the ledger lives in the user's cache directory. Since `NEXTEST_LOAD_AWARE_SCHEDULING_DIR` can point anywhere, the ledger is also hardened against shared directories. On Unix, directories that nextest creates are accessible only to the user, and the ledger is used only if it is a regular file with a single link, opened without following symbolic links and without blocking on a FIFO. So another user cannot redirect the writes or block the run.

### Compatibility

Runs of different nextest versions should coordinate whenever possible: two versions that ignore each other oversubscribe the machine, which is the problem this feature exists to solve. So the format has a major and a minor version:

* The major version is part of the file name (`ledger-v1.json`), and the minor version is recorded in the file.
* A new minor version may only add fields, and every added field must be soft state: safe to drop or ignore, regenerated within one sync, and treated as unknown when it has its default value. A run preserves the fields it does not know: it merges the fields it knows into the entries it keeps, and keeps the rest of what it read. Since a known field is merged as a whole, new fields go at the top level of an entry. A run replaces the capacity whenever it updates it, so newer runs must tolerate older runs dropping their newer capacity fields.
* Any other change, such as a change to the meaning of a field, needs a new major version. Runs of different major versions don't coordinate, so each run looks for other ledgers in its directory that were modified in the last few seconds (every sync rewrites the ledger, so its modification time is a heartbeat), and the reporter warns once about them.

Unlike the [record store](recording-runs.md#recorded-run-versioning), which refuses to write files of a newer version, a run writes a ledger of a newer minor version: a run that refused would stop coordinating altogether. If a run cannot read a ledger of a newer minor version (which would mean that the newer version broke the rules above), it leaves the ledger alone, and proceeds without load-aware scheduling.

### Fairness

The capacity is divided between the runs by max-min fairness over what each run wants: runs that want less than an equal share get what they want, and the rest is split evenly between the others. The threads left over by integer division go to runs in turn, starting at an offset that changes every second, so that no run is systematically favored. Every run with demand gets at least one thread, even beyond the capacity.

The share is a deterministic function of the ledger, evaluated by whichever run holds the lock, so runs that sync against the same ledger compute the same division. But each run keeps the share of its last sync until its next one, so while demand changes, shares computed from different states of the ledger can add up to more than the capacity, until the runs sync again. A run's share does not depend on how often it syncs. Syncing more often while tests wait only lets a run notice sooner that another run freed capacity. Within a run, a finished test admits the next waiting test immediately, with no file I/O.

### Scope

The ledger is per user. A run reports its own demand, and any run may update the capacity, so a ledger shared by several users would let any of them claim the whole machine and starve the others. The load signals are machine-wide, though: each user's runs see the tests of other users as load, and make room for them.

Coordinating across users would need an arbiter that all users trust, such as a system service, which would give up the principle of having no daemon.

## The capacity

There is a single capacity for the machine. At most every 250 ms, whichever run syncs first after that interval samples the machine's counters, with the ledger locked, and compares them with the previous sample, which is stored in the ledger. Since all runs act on the same capacity, concurrent runs don't each react to the same signal and overcorrect together.

Each reading moves the capacity as follows:

| Condition | Action |
|-----------|--------|
| The runs still hold more threads than the capacity (an earlier decrease has not taken effect yet), and the CPU is oversubscribed or memory pressure is severe | Hold |
| Severe memory pressure | Halve |
| The CPU is oversubscribed | Decrease by an eighth (at least one thread) |
| Elevated memory pressure | Hold |
| At least one CPU is idle (or half a CPU, while the tests hardly wait for one), the capacity is in use, and the runs want more | Increase by the idle CPUs while the tests hardly wait, otherwise by half of them (at least one thread) |
| Otherwise | Hold |

The capacity is then capped at what the runs want, and is never less than one thread.

The reasoning behind these rules:

* **Decisions take effect only as tests finish or start**, since running tests are never stopped. So the capacity does not decrease again while the runs still hold more than it, and grows only while it is in use: otherwise, a few readings in a row would compound one decision. The capacity counts as in use when the runs' held threads fill it, or when some run has tests running and its next test does not fit its share (weights above one may never add up to the capacity exactly).
* **The floor is not a decrease in progress.** A run that runs a single test counts only up to its share, since it holds more than that only because of the floor.
* **Growing by all of the idle CPUs** is safe while the tests hardly wait for a CPU (see below): they run steadily, so the idle CPUs are room that the next tests will use. Otherwise, the tests wake up often, so one reading's idle time says less about the next, and **growing by half of the idle CPUs** keeps a single reading from overshooting.
* **Decreasing by an eighth** keeps the capacity near full when the CPU is only slightly oversubscribed.
* **Capping the capacity at demand** means that capacity which went unused while demand was low cannot be spent all at once when demand returns: it has to grow back through readings.

### Telling full from oversubscribed

A CPU that is exactly full and one that is oversubscribed both have no idle time. They differ in whether runnable threads wait for a CPU. So each run measures, for its own test processes, how many threads were runnable on average since its last sync, and how many of them waited for a CPU. It records that in its entry, and the run that updates the capacity combines the measurements of all runs, weighted by their runnable threads.

* With less than half an idle CPU, the CPU is full. With at least one idle CPU, the capacity may grow. In between, it may grow while the tests hardly wait: less than 3% of their runnable time. With CPU-bound tests, the wait stayed below that while there were fewer tests than CPUs, so half an idle CPU then is room that one more test fills, such as the gaps between one test ending and the next one starting.
* Without an idle CPU, the CPU counts as oversubscribed if the tests waited for 10% or more of their runnable time. With CPU-bound tests on otherwise quiet machines, the tests waited only a few percent while there were as many of them as CPUs, and about a tenth once there were a tenth more. So below the threshold, the CPU is full, but at most slightly oversubscribed.
* With an idle CPU, the CPU is not oversubscribed, whatever the tests waited: then the wait is the time it takes to wake up a thread, which is large for tests that wake up often.
* With less than one runnable thread in total, the wait says more about how often the threads wake up than about the CPU, and is not used. Without a usable wait, a full CPU counts as oversubscribed.
* Only waits reported since the last update count, so that a reading does not act on what an earlier decision already addressed. On Windows, though, each wait is an average that reaches back about a second (see below), so it can still show the wait from before a decrease for a reading or two after the decrease took effect.

Only the test process itself is observed, not the processes it spawns. Observing a process needs no privileges, since it belongs to the same user.

### Signals per platform

The platform modules only read raw cumulative counters. Interpreting two samples is shared and platform-independent, so that it is tested on every host, and so that a sample taken by one run can be compared with a sample taken later by another.

| Platform | Idle CPUs | Wait for a CPU | Memory pressure: elevated | Memory pressure: severe |
|----------|-----------|----------------|---------------------------|-------------------------|
| Linux | `/proc/stat` (time waiting for I/O counts as idle) | per-thread `schedstat`: time waiting on a run queue | PSI `memory some` ≥ 5% | PSI `memory full` ≥ 10% |
| macOS | `host_statistics` ticks (32-bit, wrapping) | per-process `proc_pid_rusage`: runnable time minus CPU time | ≥ 50 swap-ins/s, or ≥ 50,000 decompressions/s | ≥ 500 swap-ins/s |
| Windows | `GetSystemTimes` | ready threads as a share of ready and running threads, averaged over samples | < 10% physical memory available | < 5% physical memory available |

* On Linux without pressure stall information (PSI), swap-ins stand in for it, with the same thresholds as on macOS.
* macOS compresses memory before it swaps, so decompressions are the first sign of pressure, and swap-ins the stronger one. The kernel's own pressure level changes late and in coarse steps, so it is not used.
* Windows has no cumulative counter of how long a thread waited for a CPU, except through event tracing, which needs administrator rights. Thread states from `NtQuerySystemInformation(SystemProcessInformation)`, which is what Task Manager reads, are counted at each sample instead. Over many samples, the share of ready threads estimates the same share of time. A single sample of a run's few tests is too coarse for that (with 4 runs of 4 tests each on 16 CPUs, two ready threads among the 16 already read as 12.5%), so each run keeps an exponentially weighted average of its samples, in which each new sample weighs a quarter. With 4 runs of CPU-bound tests, one test per CPU, single samples crossed the threshold for an oversubscribed CPU in 4% of the readings, and each time shrank the capacity by an eighth. The average crossed it in 1% of them, and the capacity no longer shrank.
* On Linux, `/proc` describes the whole host, not the cgroup or the CPU set that nextest runs in. When nextest may use fewer CPUs than the host has, no counters are read. Reading the cgroup's own `cpu.stat` and `cpu.pressure` would lift this limitation. Likewise, on Windows, no counters are read when the affinity mask does not cover the whole machine, or the machine has more than one processor group.
* Memory pressure is read for the whole host, too, so the memory limit of a container is not seen. The cgroup's own `memory.pressure` would show it, but every run that shares a ledger must read the same counters, since any run compares its sample with the previous one.
* Without counters, and on other platforms, the capacity is fixed at the most CPUs that any of the runs updating it may use, so that it does not depend on which run updates it.

A sample that fails keeps the capacity. An interval that cannot be interpreted (because the clock or a counter went backwards) restarts from the newer sample.

## Cancellation and job control

A waiting test has not been reported as started. When the run is cancelled (by a signal, a test failure with fail-fast, or the global timeout), the dispatcher drops its channels to the waiting tests, which then end without a result: they count as not run. The wait serves the dispatcher's requests before it takes an admission, so that a test is not admitted after a stop or a cancellation that was already sent to it. A test that is admitted just as the run is cancelled is reported as started too late, and the dispatcher ends it, as it does for any test.

A stopped test (Ctrl-Z) is not admitted until it continues, and does not count the stopped time as waiting. While nextest is stopped, its heartbeat stops too. Its entry expires, and the other runs take over its share.

## Retries

Without a delay between attempts, which is the default, a test keeps its admission across attempts. Releasing it would put the retry behind the run's other waiting tests.

With a delay, the test releases its threads during the delay, so that other tests can use them. Before the next attempt, it waits again, at the front of its run's queue, since a retry is work that has already started. The wait happens before the retry is reported as started, so the retry's clock does not count it either. A cancellation during that wait ends the test the same way as a cancellation during the delay.

## Rejected alternatives

### A target runner or wrapper script

A [target runner](../../features/target-runners.md) or [wrapper script](../../configuration/wrapper-scripts.md) could wait for a machine-wide lock before running the test. But nextest starts a test's clock before it runs the runner, so the wait would count toward the test's timeouts and its duration. The same is true of throttling running tests with `nice` or cgroup CPU weights. Such a wrapper would also need its own coordination between processes, and could not see cancellations.

### Fixed slots

A fixed number of machine-wide slots, for example a counting semaphore or lock files, is simple. But no fixed number is right: the machine's other work varies, and tests that sleep need no CPU. Fixed slots also give no fairness between runs beyond first come, first served.

### Back-off per run

Each run could watch the machine's load and reduce its own concurrency, like `make -l` or `ctest --test-load`. But all runs see the same load and react to it at the same time, so they overcorrect together and oscillate. Load averages also lag by tens of seconds, and nothing divides the machine fairly between runs.

### A central daemon

A daemon could hand out capacity to runs over IPC. But it has to be started, stopped, and upgraded across nextest versions, and its failures would affect every run. A file with kernel-managed locks gives the same coordination with no process to manage: a crashed run's lock is released by the kernel, and its entry expires.

### The GNU make jobserver

The [GNU make jobserver](https://www.gnu.org/software/make/manual/html_node/Job-Slots.html) shares a fixed number of tokens between the processes that a single `make` (or Cargo) invocation starts. That doesn't fit the main use case: runs started from different terminals or agents share no parent that could own a jobserver. Its token count is fixed, with no feedback from load, it is not fair between clients, and a client that dies while holding tokens leaks them. (Tests should not inherit a jobserver either: see [_Why process-per-test?_](../why-process-per-test.md).)

## Limitations

* All runs weigh the same: there are no priorities between runs.
* Stopping the nextest process alone (as opposed to Ctrl-Z, which stops its tests too) leaves its tests running while its entry expires. Other runs then admit more tests than the capacity, until those tests finish.
* Heartbeats use the wall clock, so that they can be compared between processes. A jump of the wall clock by more than 3 seconds briefly makes the other runs look expired.
* A run that finds the ledger locked for more than 3 seconds keeps its share, but its entry expires, so the other runs no longer count its tests and can admit more than the capacity until it syncs again. The run warns once when that happens, until it syncs again.
