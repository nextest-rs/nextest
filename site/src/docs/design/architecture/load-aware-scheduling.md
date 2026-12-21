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
* **No daemon and no privileges.** Runs coordinate through files in a shared directory, and read counters that any user can read.
* **No run waits for another.** Nothing is locked, so a run that is descheduled, stopped, or killed delays only itself.
* **Never unthrottled.** A run that cannot coordinate with the others would oversubscribe the machine, which is the problem this feature exists to solve. So if coordination fails for longer than a brief retry, the run fails with an error that says how to turn the feature off.

## Where tests wait

A test waits after nextest's own scheduler has picked it (bounded by the number of test threads and by [test groups](../../configuration/test-groups.md)), and before the executor reports it to the [dispatcher](runner-loop.md) as started. So:

* A waiting test is not running: it counts as running only at admission, and its clock starts only after that, just before its process starts. Until then, the progress bar and [status queries](../../reporting.md#live-output) show it as waiting.
* A waiting test holds its place in nextest's own scheduler, including its test group's slot. Load-aware scheduling only ever runs fewer tests at once than nextest would without it.
* Setup scripts do not wait.

A test that is admitted within 20 ms is never reported as waiting, so in a run with room, nothing changes in the output. Once that time has passed, the executor tells the dispatcher, which can then reach the test to query it or to end it.

## The per-run gate

Each run has a gate: a queue of waiting tests in the order nextest picked them, each with a weight (its `threads-required`, capped at the number of test threads). The head of the queue is admitted when the run's held threads plus its weight fit the run's share, **or when nothing of the run is running**. That floor guarantees that every run makes progress, and that a test heavier than its run's share still runs, alone. Keeping the queue in order preserves nextest's priorities, and keeps a heavy test from being overtaken forever.

A test holds its threads from its admission, but the load signals see it only once its process runs: until then it uses no CPU, and the machine looks idle around it. So a run also reports to the ledger how many of its held threads belong to tests whose processes have not started yet: the fewest at any moment since its previous sync, so that tests that are only on their way to starting, as tests always briefly are, don't count, while tests that keep waiting for their processes to start do. Those threads use the run's share, but they don't fill the capacity, so they don't grow it (see [_The capacity_](#the-capacity)). A drop in that number is synced soon, since it may let the capacity grow; a rise is synced within 250 ms. A retry that keeps its threads counts as starting again until its next process has started.

Where process creation is serialized within a process anyway (on Windows, the standard library serializes it, and on Unix platforms without atomic CLOEXEC other than macOS, nextest serializes fork/exec spawns), a run's test processes start one at a time. Starting a process can take long, for example on a loaded machine, so tests would otherwise wait for each other's processes to start inside the spawn, after their clocks started: their durations would grow with the number of tests in flight. Instead, a test waits for its turn just before its process starts: after it is reported as started, but before its clock starts, so the wait counts toward neither its timeouts nor its duration. The turn passes on as soon as the process has started, or failed to start. The test is not shown as waiting meanwhile, and it does not answer status queries: a cancellation or a signal reaches it once its process has started, as it would if the test waited inside the spawn. A test's own process start counts, as it does without the feature. Elsewhere, test processes start concurrently, as they do without the feature.

The gate is owned by an actor: a thread per run, since ledger access is blocking file I/O. Tests communicate with it over a channel:

* A test sends an admission request carrying a one-shot reply channel, and waits for the reply, which carries a guard.
* Once the test's process has started, or failed to start, the guard tells the gate, which then no longer reports the test's threads as starting.
* Dropping the guard sends a release. Sending does not block, so this works in `Drop`.
* A test that stops waiting (because the run was cancelled) drops its end of the reply channel, and the actor skips it.
* A test's process is registered with the actor from its spawn until it is reaped, so that the actor can measure how long the run's tests wait for a CPU.

Between requests, the actor syncs with the ledger: 100 ms after what the run holds or wants changes (so that the brief dip between one test finishing and the next one starting is not synced at all), every 250 ms while tests wait, and otherwise every second as a heartbeat. The run that updates the capacity (the leader, see below) syncs every 250 ms regardless. The actor syncs once before any test is admitted, and claims the run's full width, so that the other runs make room for it. That first sync only announces the run, though: runs that start at the same time read the ledger before any of them has written its file, so each would find itself alone and take the whole capacity. So the run starts one test at a time until its second sync, 100 ms later, by when the runs that started with it have announced themselves too. After each sync, it publishes a snapshot over a watch channel, which the dispatcher turns into events for the reporter.

## The ledger

The runs coordinate through a directory, the ledger, named `runs-v1` in the scheduling directory. Each run has a JSON file in it, named after its run ID, which only that run writes. The file holds:

* `run`: the threads the run holds, how many of them belong to tests whose processes have not started yet, the threads it wants (held plus those of its waiting tests, capped at its test threads), the threads its next waiting test needs, its running tests, how long they waited for a CPU, the CPUs it may use, whether it reads the machine-wide signals, and a heartbeat. Until a run's first test asks for admission (for example, while setup scripts run), the run wants all of its test threads.
* `capacity`: the newest machine-wide capacity that the run knows of: the capacity in test threads, when it was last updated and how many times since it was initialized, the raw counters it was computed from, and why it is held back, if it is.

Each sync reads every file in the directory, computes the run's share from what it read, and writes the run's own file: to a temporary file first, which it then renames over the old one. A rename replaces the file atomically, so a run reads either the old or the new contents, never a mix. On Windows, the standard library renames with POSIX semantics where the file system supports them (as NTFS does), which replaces a file even while another run has it open for reading. Elsewhere (for example, on FAT or some network shares), a rename while another run reads the file fails, and is retried like any failed sync. Nothing is locked, so no run ever waits for another (see [_A shared file with a lock_](#a-shared-file-with-a-lock) for why that matters).

The capacity is updated by a single run, the leader: of the runs that read the machine-wide signals, the one with the smallest run ID. Every run that reads the same files agrees on which run that is. Each live run copies the newest capacity it read into its own file, so the capacity outlives the run that last updated it: when the leader leaves, the next one continues from where it left off. The newest capacity is the one with the most updates, and of those, the most recently updated one. Counting updates rather than comparing times keeps the order when the wall clock goes back, which would otherwise stamp an update earlier than the one before it. While runs see different sets of runs (for example, right after a run with a smaller ID joined), two runs may each update the capacity from the same state. The later update wins, and both are bounded steps from similar readings.

The ledger needs no cleanup to stay correct:

* A run whose heartbeat is more than 3 seconds old is not counted. This covers crashed runs, and runs suspended with Ctrl-Z (whose tests are suspended too).
* A file that has not been modified for 30 seconds is removed by whichever run sees it: the file of a run that is gone, or a temporary file left behind by a writer that was killed.
* A file that cannot be read for a moment (for example, while a scanner has it open on Windows) is taken to be unchanged. If it stays unreadable, its last contents expire like any others. A file that does not parse is skipped.
* A capacity that nobody has updated for 5 seconds is reinitialized, by any run, to half the CPUs, so that a run starting long after the last one does not act on an old reading.
* A removed directory is recreated.

By default, the ledger lives in the user's cache directory. Since `NEXTEST_LOAD_AWARE_SCHEDULING_DIR` can point anywhere, the ledger is also hardened against shared directories. On Unix, directories that nextest creates are accessible only to the user. A run reads only regular files, opened without following symbolic links and without blocking on a FIFO. It creates its temporary file anew each time (removing one left behind first), so it never writes through a link that someone else placed there, and the rename replaces a link instead of following it. So another user cannot redirect the writes or block the run.

### When the ledger cannot be used

* If the ledger cannot be set up when the run starts (its directory cannot be determined or created, the directory cannot be read, or the run's file cannot be written), the run fails before any test starts. The error names the path and the operating system's error, and says how to turn the feature off.
* If a sync fails during the run, the run keeps the share of its last successful sync, never more, and retries with backoff: after 50 ms, then after twice as long each time, up to a second. Each delay is cut to a random point in its upper half, so that runs that failed at the same time (for example, because the disk was full) do not retry at the same time. Once syncs have failed for a second, long enough to miss a heartbeat, the run warns, once until it syncs again.
* When no sync has succeeded for 3 seconds, the run's file has expired: the other runs no longer count its tests, and divide the capacity among themselves. Running more tests on the run's last share would then oversubscribe the machine, so the run is cancelled, with an error like the one above. The last retry is timed for that moment, and a sync that fails right after a longer gap (for example, after the machine slept) is retried once first. The tests that are running were admitted within the run's share, so they finish, but no more start. The run goes on syncing, so that those tests are counted again if the ledger recovers.
* If the thread that syncs stops unexpectedly (it panicked), the run is cancelled too.

The actor decides this after each attempt, though, so a file system that does not answer (such as a hard-mounted network file system whose server is gone) blocks the actor, and with it every test that waits for admission.

### Compatibility

Runs of different nextest versions should coordinate whenever possible: two versions that ignore each other oversubscribe the machine. So the format has a major version, which is part of the directory name (`runs-v1`):

* A newer version may add fields to a run's file. Every run ignores the fields it does not know, and each run writes only its own file, so the fields that a newer run writes about itself are not lost. Every added field must be soft state: safe to ignore, and treated as unknown when it has its default value. The capacity is the exception: each run copies it into its own file, so an older run drops the capacity fields that it does not know, and newer runs must tolerate a capacity without them.
* Any other change, such as a change to the meaning of a field, needs a new major version, and so a new directory. Runs of different major versions don't coordinate, so each run looks for other ledger directories with files that were modified in the last few seconds (every sync renames a file into its ledger, so the newest modification time is a heartbeat), and the reporter warns once about them.

### Fairness

The capacity is divided between the runs by max-min fairness over what each run wants: runs that want less than an equal share get what they want, and the rest is split evenly between the others. The threads left over by integer division go to runs in turn, starting at an offset that changes every second, so that no run is systematically favored. Every run with demand gets at least one thread, even beyond the capacity.

The share is a deterministic function of the runs' files, so runs that read the same files compute the same division. But each run reads the files at a different moment, and keeps the share of its last sync until its next one, so while demand changes, shares computed from different views of the ledger can add up to more than the capacity, until the runs sync again. Runs that start together are the extreme case, which the announcing first sync bounds (see [_The per-run gate_](#the-per-run-gate)). A run's share does not depend on how often it syncs. Syncing more often while tests wait only lets a run notice sooner that another run freed capacity. Within a run, a finished test admits the next waiting test immediately, with no file I/O.

### Scope

The ledger is per user. A run reports its own demand, and could make itself the leader, so a ledger shared by several users would let any of them claim the whole machine and starve the others. The load signals are machine-wide, though: each user's runs see the tests of other users as load, and make room for them.

Coordinating across users would need an arbiter that all users trust, such as a system service, which would give up the principle of having no daemon.

## The capacity

There is a single capacity for the machine. Every 250 ms, the leader samples the machine's counters, and compares them with the previous sample, which is stored with the capacity. Since all runs act on the same capacity, and only one run updates it, concurrent runs don't each react to the same signal and overcorrect together.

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

* **Decisions take effect only as tests finish or start**, since running tests are never stopped. So the capacity does not decrease again while the runs still hold more than it, and grows only while it is in use: otherwise, a few readings in a row would compound one decision. The capacity counts as in use when the runs' held threads of tests whose processes have started fill it, or when some run whose tests have all started has tests running and its next test does not fit its share (weights above one may never add up to the capacity exactly). Threads of tests whose processes have not started yet still count toward what the runs hold, so the capacity does not decrease again while they exceed it.
* **The floor is not a decrease in progress.** A run that runs a single test counts only up to its share, since it holds more than that only because of the floor.
* **Growing by all of the idle CPUs** is safe while the tests hardly wait for a CPU (see below): they run steadily, so the idle CPUs are room that the next tests will use. Otherwise, the tests wake up often, so one reading's idle time says less about the next, and **growing by half of the idle CPUs** keeps a single reading from overshooting.
* **Decreasing by an eighth** keeps the capacity near full when the CPU is only slightly oversubscribed.
* **Capping the capacity at demand** means that capacity which went unused while demand was low cannot be spent all at once when demand returns: it has to grow back through readings.

### Telling full from oversubscribed

A CPU that is exactly full and one that is oversubscribed both have no idle time. They differ in whether runnable threads wait for a CPU. So each run measures, for its own test processes, how many threads were runnable on average since its last sync, and how many of them waited for a CPU. It records that in its file, and the leader combines the measurements of all runs, weighted by their runnable threads.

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
* Memory pressure is read for the whole host, too, so the memory limit of a container is not seen. The cgroup's own `memory.pressure` would show it, but every run that shares a ledger must read the same counters, since the leader compares its sample with the previous one, which another run may have taken.
* Without counters, and on other platforms, the capacity is fixed at the most CPUs that any of the runs may use, so that it does not depend on which run updates it. A run that reads counters is preferred as the leader.

A sample that fails keeps the capacity. If the leader's samples fail for a second, it stops offering to lead, so that a run that can read them takes over, and checks every 5 seconds whether it can read them again. An interval that cannot be interpreted (because the clock or a counter went backwards) restarts from the newer sample.

## Cancellation and job control

A waiting test has not been reported as started. When the run is cancelled (by a signal, a test failure with fail-fast, or the global timeout), the dispatcher drops its channels to the waiting tests, which then end without a result: they count as not run. The wait serves the dispatcher's requests before it takes an admission, so that a test is not admitted after a stop or a cancellation that was already sent to it. A test that is admitted just as the run is cancelled is reported as started too late, and the dispatcher ends it, as it does for any test.

A stopped test (Ctrl-Z) is not admitted until it continues, and does not count the stopped time as waiting. While nextest is stopped, its heartbeat stops too. Its file expires, and the other runs take over its share.

## Retries

Without a delay between attempts, which is the default, a test keeps its admission across attempts. Releasing it would put the retry behind the run's other waiting tests.

With a delay, the test releases its threads during the delay, so that other tests can use them. Before the next attempt, it waits again, at the front of its run's queue, since a retry is work that has already started. The wait happens before the retry is reported as started, so the retry's clock does not count it either. A cancellation during that wait ends the test the same way as a cancellation during the delay.

## The global timeout

A profile's global timeout bounds how long a run takes. Waiting for load-aware scheduling should not count against it: a run that shares the machine with others would otherwise be cut for being throttled, with many of its tests never run, although none of them hung. But the global timeout must still end a run that never gets room, and still cut a hung test.

So the dispatcher counts the run's time in proportion to the test threads in flight that run rather than wait: the threads of the tests it has seen start, against those of the tests reported as waiting to start or to be admitted again before a retry. A moment counts fully while no test waits (including while setup scripts run), and not at all while tests wait and none runs. A test waiting for its turn to start its process has been reported as started, and a test in the delay before a retry keeps its place among the running tests, so both count as running. The global timeout then approximates how long the run would have taken with the room it asked for.

Two rules keep it a bound:

* A test attempt that has run for the global timeout, counted from when the attempt was reported as started, cuts the run. This restores what the global timeout guarantees without the feature, that no test runs longer than it, so a hung test is cut on time, even while the run's other tests wait behind it.
* A stall, in which tests wait and none runs, that lasts without a break for the global timeout cuts the run. The gate admits a run's next test whenever nothing of the run holds threads (see [_The per-run gate_](#the-per-run-gate)), so a run with demand normally runs no test only between one test finishing and the next being admitted and reported as started. A long stall means that the run's scheduling is stuck, for example in blocking file I/O on the ledger. The stall must last without a break: at a share of one thread, the run passes through a brief stall after every test, and those must not add up to a cut. A run that keeps running tests, however slowly, is never cut by this rule.

There is no other wall-clock limit: a run held to a small share of its test threads takes correspondingly longer before its global timeout cuts it. A fixed multiple of the global timeout would cut runs that are throttled more than that, as on a machine shared by many runs.

The accounting runs on the dispatcher's stopwatch, which does not advance while nextest is stopped; the global timeout's sleep is reset only when the threads in flight change. The time not counted, and whether a stall cut the run, are reported with the run's scheduling state, so that the cancellation message for a global timeout and the scheduling summary can name them. Scheduling events are not recorded, so a replayed run shows the cancellation message without them. With load-aware scheduling off, or without a global timeout (its default is about 30 years), the global timeout's sleep is never reset, and it counts wall time as before. A test admitted within 20 ms is never reported as waiting, so such a short wait counts fully.

## Rejected alternatives

### A target runner or wrapper script

A [target runner](../../features/target-runners.md) or [wrapper script](../../configuration/wrapper-scripts.md) could wait for a machine-wide lock before running the test. But nextest starts a test's clock before it runs the runner, so the wait would count toward the test's timeouts and its duration. The same is true of throttling running tests with `nice` or cgroup CPU weights. Such a wrapper would also need its own coordination between processes, and could not see cancellations.

### Fixed slots

A fixed number of machine-wide slots, for example a counting semaphore or lock files, is simple. But no fixed number is right: the machine's other work varies, and tests that sleep need no CPU. Fixed slots also give no fairness between runs beyond first come, first served.

### Back-off per run

Each run could watch the machine's load and reduce its own concurrency, like `make -l` or `ctest --test-load`. But all runs see the same load and react to it at the same time, so they overcorrect together and oscillate. Load averages also lag by tens of seconds, and nothing divides the machine fairly between runs.

### A shared file with a lock

The runs could keep the ledger in a single file, and lock it for each sync, so that every sync sees a consistent state. But then every run waits for whichever run holds the lock, and a holder that is descheduled holds up all of them: a priority inversion. Nextest is often run at a low priority, precisely so that it yields to interactive work, and on a saturated machine its threads are then descheduled for long. On Windows, a thread of a process in the idle priority class gets no CPU at all while threads of normal priority are ready to run, until the scheduler's boost for starved threads picks it up, after about 4 seconds. On Linux, `SCHED_IDLE` and a high `nice` value, and on macOS, the background QoS class, starve such threads less severely, but likewise. Raising the priority of the thread that holds the lock works only where an unprivileged process may raise its priority again, which it cannot on Unix.

The consistency buys little, either: each run keeps its share between syncs, so shares computed from consistent states still add up to more than the capacity while demand changes.

### A central daemon

A daemon could hand out capacity to runs over IPC. But it has to be started, stopped, and upgraded across nextest versions, and its failures would affect every run. A directory of files gives the same coordination with no process to manage: a crashed run's file expires.

### The GNU make jobserver

The [GNU make jobserver](https://www.gnu.org/software/make/manual/html_node/Job-Slots.html) shares a fixed number of tokens between the processes that a single `make` (or Cargo) invocation starts. That doesn't fit the main use case: runs started from different terminals or agents share no parent that could own a jobserver. Its token count is fixed, with no feedback from load, it is not fair between clients, and a client that dies while holding tokens leaks them. (Tests should not inherit a jobserver either: see [_Why process-per-test?_](../why-process-per-test.md).)

## Limitations

* All runs weigh the same: there are no priorities between runs.
* Where process creation is serialized within a process (Windows, and Unix platforms without atomic CLOEXEC other than macOS), a run starts one test process at a time, so a run of many very short tests is bounded by how fast processes start.
* Stopping the nextest process alone (as opposed to Ctrl-Z, which stops its tests too) leaves its tests running while its file expires. Other runs then admit more tests than the capacity, until those tests finish.
* Heartbeats use the wall clock, so that they can be compared between processes. A jump of the wall clock by more than 3 seconds briefly makes the other runs look expired.
* On Windows, a run in the idle priority class on a machine saturated by work of normal priority can go without CPU time for about 4 seconds, until the scheduler's boost for starved threads picks it up: longer than the heartbeat expiry. The other runs then stop counting it for a moment. Its tests are in the same priority class, though, so they are starved alike, and add little load meanwhile.
* The ledger needs a file system on which a file can be replaced while another process reads it. On Windows file systems without POSIX rename semantics, runs retry such renames, and fail if that lasts 3 seconds.
* A run that cannot sync for 3 seconds is cancelled (see [_When the ledger cannot be used_](#when-the-ledger-cannot-be-used)), even if its file system would have recovered a moment later.
