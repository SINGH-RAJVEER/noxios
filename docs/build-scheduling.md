# Build scheduling

noxi adds two extensions to how builds are scheduled: adaptive local scheduling, which holds builds back while the machine is short of memory or busy, and a pool of remote builders, which can drain machines, skip unreachable ones and choose machines by measured cost. Both are off by default. Without them, `max-jobs`, `cores`, `builders` and the machines file behave exactly as in CppNix 2.35.2, nothing extra is printed and nothing is recorded.

## Adaptive local scheduling

The environment variable `NOXI_ADAPTIVE_JOBS` of the process that builds enables it: the command, or the daemon for builds that go through a daemon. It is not a `nix.conf` setting, so CppNix sharing the same configuration sees no unknown setting, and a daemon's clients cannot change it. A drop-in for `nix-daemon.service` with `Environment=NOXI_ADAPTIVE_JOBS=1` enables it for daemon builds.

`max-jobs` stays the limit. The policy only decides whether another local build may start next to running ones, so at least one build always runs and no build is ever stopped. While a source says the machine is busy, the next ready build waits, and the scheduler checks again every 50 ms. Builds that a build hook may send to another machine are not held. The decision uses these sources:

- Memory pressure: the share of time some task stalled on memory since the last reading, from the growth of the `total` field of `/proc/pressure/memory` and of the `memory.pressure` file of the cgroup v2 noxi runs in. The higher of the two counts. The first reading, with nothing to compare with, uses `avg10`.
- Available memory: `MemAvailable` of `/proc/meminfo`, or less when the cgroup has a `memory.max` limit closer than that. A build waits unless the available memory covers the reserve, the memory the running builds are still expected to take, and what the next derivation needed before.
- Load: the one-minute load average against the number of CPUs.

Each local build is measured: the resident memory of the processes in the builder's session, sampled every 250 ms, and the largest resident process that `wait4` reports when the builder is reaped. The larger value is the build's peak. The latest five peaks and durations of each derivation are kept by derivation name (the store path name without `.drv`, which stays the same when inputs change) in `STATE_DIR/noxi/build-history.json`, at most 4096 names. The largest recent peak is the estimate for the next build of that name, and the memory a running build is still expected to take is its estimate minus its current sample. A derivation that was never measured counts as needing nothing beyond the reserve. Only successful builds are recorded, and only while the policy is enabled.

`NOXI_ADAPTIVE_JOBS=1` (or `on`) uses the defaults. Otherwise the value is comma-separated `KEY=VALUE` words:

| Key | Default | Meaning |
| --- | --- | --- |
| `memory-pressure` | `10` | Hold while the memory stall share is above this percentage. |
| `load` | `1.5` | Hold while the load average is above this many times the CPUs; `off` ignores the load. |
| `reserve` | a tenth of `MemTotal`, at most 1 GiB | Memory kept free, with an optional `K`, `M` or `G` suffix. |
| `cgroup` | `auto` | The cgroup v2 directory whose readings count with the system's; `none` uses the system's only. |
| `psi`, `meminfo`, `loadavg` | the `/proc` files | Other files to read, for tests and containers. |

A held build is reported at the default verbosity, once for each reason, and again when it starts:

```
noxi: holding back '/nix/store/...-second.drv': 100 MiB of memory are available, the running builds are expected to take 0 MiB more, 'second' has not been measured, and 1024 MiB are kept free
noxi: starting '/nix/store/...-second.drv' after holding it back for 1.6 s
```

A source that cannot be read is named in one warning and left out. Without a cgroup v2 hierarchy, or without the memory controller files in noxi's cgroup, only the system's readings count. When no source can be read at all, noxi warns `adaptive jobs: no pressure source can be read; using the static max-jobs limit` and the builds run as without the policy. An invalid value is ignored with a warning that says the static limit applies.

`noxi build-load [--json] [--history]` shows what the policy reads now, the reserve, whether another build would start or why it would be held, and with `--history` the measured derivations of the store given by `--store`. The command reads its own environment: it says whether the policy is enabled in this process, and shows the default policy's readings when it is not. Builds through a daemon use the daemon's environment. The JSON has `enabled`, `policy`, `readings`, `unreadable`, `staticLimitsOnly`, `anotherBuild` and `history`. An invalid `NOXI_ADAPTIVE_JOBS` makes it exit with status 1.

### Limits

Builders are not put in cgroups of their own: that needs a delegated cgroup subtree with the memory controller, which a desktop session's scope does not have. The session sample misses processes that start a session of their own, and short peaks between two samples; the `wait4` value covers the largest single process. The policy does not change `cores`, so a build that uses every core still makes the load rise. It holds builds of the local scheduler only, not builds started by a remote build hook on another machine. Builds that were never measured can still start together while the machine is idle and only then grow; the policy holds back the builds after them, and never stops a running one.

## Remote builder pool

The machines remain those of the `builders` setting and the machines file, in CppNix's format. The pool keeps what is known about them in `STATE_DIR/noxi/builders.json`, where `STATE_DIR` is the state directory of the store being built: the one the build hook uses for `current-load`. The file exists only after a `noxi builders` command created it. Without it the hook is CppNix's.

- `noxi builders policy static|cost` sets the pool up and selects how machines are chosen. `static` is CppNix's choice, the lowest load relative to speed. `cost` chooses the machine expected to finish the build soonest: the mean duration of the derivation's latest builds on that machine, or the durations on other machines scaled by their speed factors, multiplied by one plus the share of the machine's slots that are busy. When no machine has built the derivation, the estimate is the inverse of the speed factor, which ranks machines as CppNix does. Without an operand the command prints the policy.
- `noxi builders drain MACHINE...` gives machines no new builds. Builds they run finish, and `--wait` returns once none does. A drained machine is left out as if it could not build the derivation: the build goes to another machine, is built locally if it may be, or fails with CppNix's `Failed to find a machine for remote build!` and a line per drained machine. `noxi builders undrain MACHINE...` gives them builds again. MACHINE is the store URI as in the `builders` setting, or its host.
- `noxi builders probe [--json] [MACHINE...]` connects to the machines and records whether each can be reached, with the time the connection took. It exits with 1 if one cannot.
- `noxi builders status [--json]` shows each machine with its drained state, the result of the last connection, the retry time of an unreachable machine, how many of its slots run builds now and the builds of each derivation there.

Once the pool exists, the hook records each connection and the duration and result of each build on each machine, whatever the policy. Under the `cost` policy, a machine whose last connection failed is skipped without a new attempt for 30 seconds, doubling with each failure up to 30 minutes, or until a probe reaches it. Under `static`, the hook tries it as CppNix does. The busy slots are the locks of `current-load` that a running hook holds, found in `/proc/locks`, so looking does not take them. The file is changed under its own lock and replaced whole.

The state directory of the system store belongs to root, so changing the pool of builds through the system daemon needs root, as editing the machines file does. The pool of a store the user owns, such as one given by `--store` or `local?root=`, needs no privilege.

### Limits

Memory plays no part in the choice of a machine: the worker protocol does not report what a remote build used or what the machine has free, and the peaks of `noxi build-load --history` are of local builds only. Durations include copying inputs and outputs. The cost policy does not postpone a build to wait for a busy machine that would finish sooner, and probing is on request only. The tests use local stores and an `ssh` stand-in as machines; no real remote host was used.
