---
icon: material/scale-balance
sidebar_icon: false
status: experimental
description: Sharing test concurrency between the nextest runs on a machine, following CPU and memory load.
---

# Load-aware scheduling

<!-- md:version 0.9.155 -->

!!! experimental "Experimental: This feature is not yet stable"

    - **Enable with:** Add `[experimental]` with `load-aware-scheduling = true` to [`~/.config/nextest/config.toml`](../user-config/index.md), or set `NEXTEST_EXPERIMENTAL_LOAD_AWARE_SCHEDULING=1` in the environment
    - **Tracking issue:** TBD

By default, each nextest run decides on its own how many tests to run at once. When several runs share a machine, for example, in different terminals, worktrees, or coding agents, each of them runs as many tests as there are CPUs. The machine is then oversubscribed: tests run slower, and can hit [slow and terminate timeouts](slow-tests.md) they would pass on an idle machine.

With load-aware scheduling, the nextest runs on a machine share one test capacity, which follows the machine's CPU and memory load. A test waits for room in its run's share after nextest has picked it, and before it starts. The wait counts toward neither the test's slow and terminate timeouts nor its duration. It counts toward the run's [global timeout](slow-tests.md#setting-a-global-timeout) only in part (see [_The global timeout_](#the-global-timeout)).

## Enabling load-aware scheduling

Enable load-aware scheduling in [user configuration](../user-config/index.md):

```toml title="Enabling load-aware scheduling in ~/.config/nextest/config.toml"
[experimental]
load-aware-scheduling = true
```

Or set `NEXTEST_EXPERIMENTAL_LOAD_AWARE_SCHEDULING=1` in the environment.

Only runs that enable the feature share the capacity. Other runs, including runs of other nextest versions that use an incompatible format, count only as machine load.

The number of [test threads](../running.md#other-runner-options) (`-j`) keeps its meaning: it caps how many tests the run runs at once. Its default, the number of logical CPUs, works well with load-aware scheduling.

## How the capacity is shared

The capacity is counted in test threads. A test takes as many as its [`threads-required`](../configuration/threads-required.md) setting.

* The capacity grows while CPUs are idle and the runs have tests waiting, and grows faster while their tests hardly wait for a CPU. It shrinks when the CPU is oversubscribed, that is, when the runs' tests wait for a CPU, or when the machine is short of memory.
* The capacity is divided fairly between the runs: runs that want less than an equal share get what they want, and the rest is split evenly between the others.
* Every run can always run at least one test. A test that needs more threads than its run's share runs once nothing else of its run is running.
* A test takes its threads from its admission, but until its process runs, the machine's load can't show it, so it doesn't count toward growing the capacity until then.
* On Windows, and on Unix platforms without atomic CLOEXEC other than macOS, where process creation is serialized, a run starts one test process at a time. Waiting for the other tests' processes to start counts toward neither a test's timeouts nor its duration.
* Running tests are never stopped. A smaller capacity takes effect as tests finish.

Tests that sleep or wait for I/O leave CPUs idle, so the capacity grows past the number of CPUs around them.

### Retries

If [retries have a delay](retries.md#delays-and-backoff), a test gives up its threads during each delay. Before the next attempt, it waits again, ahead of its run's other waiting tests. Without a delay (the default), the test keeps its share between attempts.

### The global timeout

A run's [global timeout](slow-tests.md#setting-a-global-timeout) counts the run's time in proportion to the share of its test threads in flight that run rather than wait for load-aware scheduling. A moment counts fully while no test waits, a quarter of it counts while 1 of 4 threads in flight runs, and none of it counts while tests wait and none runs. So a run that is slowed down because it shares the machine is not cut for that: a run held to 1 of its 16 test threads can take up to 16 times the global timeout. Two rules keep the global timeout a bound:

* A test attempt that has run for the global timeout still cuts the run, as without load-aware scheduling, so a hung test is cut on time. An attempt's time counts from when it is reported as started.
* A run whose tests wait while none runs, without a break, for the global timeout is cut too, so a run that gets no room ends. A run that keeps running tests, even one at a time, is never cut by this rule.

Threads are counted as [`threads-required`](../configuration/threads-required.md) says. The cancellation message and the scheduling summary say how much time the global timeout did not count, or that no test could run. Without a global timeout, or with load-aware scheduling off, nothing changes.

## Output

The progress bar shows how many tests are waiting, and the run's share of the capacity:

```
     Running [ 00:00:12] 389/1022: 14 running, 9 waiting, 389 passed, 0 skipped; share 14/28 across 2 runs
        WAIT [ 00:00:01] my-crate tests::heavy_test
```

Tests that wait are listed as `WAIT`, next to the running tests. If the capacity is held back from what the runs want, the reason follows the share: `[cpu saturated]` or `[memory pressure]`.

Querying test status (for example, by [pressing `t`](../reporting.md#live-output)) also shows the share, and how long each waiting test has waited:

```
info: 14 running, 9 waiting, 389 passed, 0 skipped; share 14/28 across 2 runs in 12.034s
```

If tests waited, or other runs shared the capacity, a line after the run summary shows how long tests waited, the range of the capacity, and the most runs that shared it:

```
  Scheduling 52 tests waited 31.402s in total (longest 2.105s); capacity 20-28 test threads; up to 2 runs
```

If runs of a nextest version with an incompatible format are active, nextest warns once that it does not coordinate with them.

## When coordination fails

A run never goes on unthrottled because it cannot coordinate with the other runs: that would oversubscribe the machine.

* If the [ledger](#scope) cannot be used when the run starts (for example, because its directory cannot be created or written), the run fails before any test starts. The error names the path and the operating system's error, and says how to turn the feature off.
* If the ledger cannot be used during the run, the run keeps its current share, never more, and retries. After a second, it warns. After 3 seconds without a successful sync, the other runs no longer count it, so the run is cancelled with an error like the one above: its running tests finish, and no more start.

## Scope

**Per user.** Runs of different users do not share a capacity, but each user's runs see the others' tests as machine load. (For why, see the [design document](../design/architecture/load-aware-scheduling.md#scope).)

**The ledger.** Runs coordinate through the ledger, a directory with a small file per run, in `nextest/load-aware-scheduling` under the user's cache directory: `$XDG_CACHE_HOME` or `~/.cache` on Unix (including macOS), and `%LOCALAPPDATA%` on Windows. No run ever waits for another, so runs at a low priority on a busy machine do not hold each other up. Runs share a capacity only with runs that use the same directory. To use a different one, set `NEXTEST_LOAD_AWARE_SCHEDULING_DIR` (an empty value is ignored).

**Containers and restricted CPUs.** A container usually has a cache directory of its own, so its runs share a capacity among themselves, but not with the host. On Linux, if nextest may use fewer CPUs than the host has (because of a CPU quota, a cpuset, or an affinity mask), the host's load says little about the CPUs that nextest may use. The same goes for an affinity mask, or more than one processor group, on Windows. The capacity is then fixed at the number of CPUs nextest may use: runs still share it fairly, but it does not follow load. Memory pressure is read for the whole machine as well, so the memory limit of a container is not seen.

## Platform support

Load-aware scheduling needs no elevated permissions: it reads machine-wide counters, and observes only the processes of the user's own tests.

| Platform | Idle CPUs | How long tests wait for a CPU | Memory pressure |
|----------|-----------|-------------------------------|-----------------|
| Linux | `/proc/stat` | per-thread `/proc/<pid>/task/<tid>/schedstat` | [pressure stall information](https://docs.kernel.org/accounting/psi.html), or swap-ins without it |
| macOS | `host_statistics` | `proc_pid_rusage` | swap-ins and compressor decompressions |
| Windows | `GetSystemTimes` | threads ready to run, from `NtQuerySystemInformation`, averaged over samples | available physical memory |

On other platforms, the capacity is fixed at the number of logical CPUs. Runs still share it fairly, but it does not follow load.

## Debugging

To see each run's share, the capacity, and the readings the capacity follows, set `NEXTEST_LOG=info,nextest_runner::runner::load_aware_scheduling=trace`.

## See also

* [_Load-aware scheduling_](../design/architecture/load-aware-scheduling.md) — design document
* [_Heavy tests and `threads-required`_](../configuration/threads-required.md)
* [_Mutual exclusion and rate-limiting_](../configuration/test-groups.md) — limits within a run
