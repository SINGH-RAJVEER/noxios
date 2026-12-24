# Build scheduling

noxi adds two extensions to how builds are scheduled: adaptive local scheduling, which holds builds back while the machine is short of memory or busy, and a pool of remote builders, which can drain machines, avoid unreachable ones, limit the memory of builds sent to a machine and choose machines by measured cost. Both are off by default. Without them, `max-jobs`, `cores`, `builders` and the machines file behave as in CppNix 2.35.2, nothing extra is printed and nothing is recorded.

## Adaptive local scheduling

The environment variable `NOXI_ADAPTIVE_JOBS` of the process that builds enables it: the command, or the daemon for builds that go through a daemon. It is not a `nix.conf` setting, so CppNix sharing the same configuration sees no unknown setting, and a daemon's clients cannot change it. A drop-in for `nix-daemon.service` with `Environment=NOXI_ADAPTIVE_JOBS=1` enables it for daemon builds.

`max-jobs` stays the limit of each command or daemon connection. The policy only decides whether another local build may start next to running ones, and never stops a build. A build that finds no other running on the store starts whatever the sources say. The decision is made when a build would take a local slot: its outputs are missing, its inputs are there, and no machine of the `builders` setting took it. Every `build-poll-interval` seconds a build held here is offered to the machines again, and noxi looks whether another process has made its outputs. A build that is held back holds no lock and no slot, and is looked at again every 50 ms. The decision uses these sources:

- Memory pressure: the share of time in which some task stalled on memory, from `/proc/pressure/memory` and from the `memory.pressure` file of the cgroup v2 noxi runs in. In each file the larger of two values counts: `avg10`, the kernel's average over about ten seconds, and the growth of the `total` field since the last reading, which shows a stall that has just begun. The growth counts only if the last reading is at most 3 seconds old, because over a longer time a short stall would seem small. The higher of the two files counts. `avg10` falls slowly, so builds stay held for some seconds after a stall has ended: after ten seconds of a full stall, about 20 seconds until it is under 10%.
- Available memory: `MemAvailable` of `/proc/meminfo`, or less when `memory.max` or `memory.high` of the cgroup or one of its parents is closer than that. Inactive page cache of the cgroup counts as available. A build waits unless the available memory covers the reserve, the memory the running builds are still expected to take, and what the build itself is expected to need.
- Load: the one-minute load average against the number of CPUs.

### Expected memory

Each local build is measured while the policy is enabled. The memory of the processes in the builder's session is sampled, first after 20 ms and then at growing intervals up to 250 ms, with shared pages divided among the processes that map them where the kernel lets noxi read that. The largest resident process that `wait4` reports also counts, but only if it is clearly larger than the noxi process the builder was forked from, because Linux keeps that value across `exec`. The larger of the two is the build's peak. A build that ended before the first sample and has no such process is recorded as having needed at most what `wait4` reported, which is then mostly noxi's own size.

The latest five peaks and durations of each derivation are kept by derivation name (the store path name without `.drv`, which stays the same when inputs change) in `STATE_DIR/noxi/build-history.json`, at most 4096 names. A new measurement is appended to `build-history.log` and merged into that file when the log reaches 64 KiB, so recording a build costs the same however long the history is. Only builds whose outputs were registered are recorded. The largest recent peak is the estimate for the next build of that name. A derivation that was never measured counts as 1 GiB, which `unmeasured` changes. That is an assumption, not a measurement: it makes the first builds of an unknown set start one after another when little memory is free, instead of all at once. The memory a running build is still expected to take is its estimate minus what it used at the last sample.

### Order

Builds start in the order in which they became ready. One that does not fit may be passed by later builds that do, for 60 seconds after it was first held (`pass-for`). After that, no later build of the same command starts before it, so it gets its turn once the running builds have ended. It keeps its place and the time it has waited while it is offered to a machine that has no free slot, and while another process holds the lock of its outputs. In that last case it does not stop later builds, since it could not start itself.

### Builds of other commands

The builds of other commands and of other clients of a daemon count too, if they run on the same store with the policy enabled. Each running build has a file in `STATE_DIR/noxi/running`, which its process keeps locked, with its expected and current memory and its cores. A file whose lock is free belongs to a process that is gone and is removed. A command decides while it holds `STATE_DIR/noxi/running.lock`, so two commands cannot both find the store idle.

A command that runs no build itself does not wait for those of others without end: after 300 seconds (`others-wait`) its next build starts anyway. A Nix command that a running builder calls does not wait for that build, which waits for it: noxi recognises recursive Nix, and commands in the session of a running builder. A command that a builder runs in a session of its own, or that builds through a daemon, is not recognised, and `others-wait` bounds its wait. If the directory cannot be written, a warning says that the builds of other commands are not counted. The same happens if another process, for example a stopped one, holds the lock for more than 5 seconds; later attempts then wait 1 second each. The lock of the history is waited for 2 seconds, after which one warning says that what builds need is not recorded, and builds go on. A wait for a lock of more than 2 seconds is reported with the path of the lock.

### Cores

A build that starts while no other runs on the store gets `NIX_BUILD_CORES` as the `cores` setting says. One that starts next to others gets the CPUs that the running builds were not given, but at least an equal share and at least one, and never more than `cores` allows. The value is fixed when the builder starts; a build that started alone keeps all its cores. `cores=off` turns this off.

`NIX_BUILD_CORES` is set by the builder's environment and is not part of the derivation, so derivation and output paths do not change. A build whose output depends on the number of cores is not reproducible with the `cores` setting either; with the policy, the number also depends on what else runs.

### Configuration

`NOXI_ADAPTIVE_JOBS=1` (or `on`) uses the defaults. Otherwise the value is comma-separated `KEY=VALUE` words:

| Key | Default | Meaning |
| --- | --- | --- |
| `memory-pressure` | `10` | Hold while the memory stall share, over about ten seconds or since the last reading, is above this percentage. |
| `load` | `1.5` | Hold while the load average is above this many times the CPUs; `off` ignores the load. |
| `reserve` | a tenth of `MemTotal`, at most 1 GiB | Memory kept free, with an optional `K`, `M` or `G` suffix. |
| `unmeasured` | `1G` | Memory a derivation that was never measured counts as; `0` counts nothing. |
| `cores` | `on` | Give builds that start next to others fewer cores; `off` gives each what the `cores` setting says. |
| `pass-for` | `60` | Seconds for which later builds that fit may pass one that is held back. |
| `others-wait` | `300` | Seconds a command that runs no build waits for the builds of other commands. |
| `cgroup` | `auto` | The cgroup v2 directory whose readings count with the system's; `none` uses the system's only. |
| `psi`, `meminfo`, `loadavg` | the `/proc` files | Other files to read, for tests and containers. |

The build that is next is reported at the default verbosity when it is held back, once for each kind of reason even if the reasons alternate, and again when it starts here:

```
noxi: holding back '/nix/store/...-second.drv': 1800 MiB of memory are available, the running builds are expected to take 700 MiB more, 'second' has not been measured and counts as 1024 MiB, and 1024 MiB are kept free; one build of another command runs on this store
noxi: starting '/nix/store/...-second.drv' after holding it back for 1.6 s
```

A source that cannot be read is named in one warning and left out. Without a cgroup v2 hierarchy, or without the memory controller files in noxi's cgroup, only the system's readings count. When no source can be read at all, noxi warns `adaptive jobs: no pressure source can be read; using the static max-jobs limit` and the sources hold nothing back. An invalid value is ignored with a warning that says the static limit applies.

`noxi build-load [--json] [--history]` shows what the policy reads now, the reserve, the scheduled builds that run on the store given by `--store`, whether another build that was never measured would start or why it would be held, and with `--history` the measured derivations. The command reads its own environment: it says whether the policy is enabled in this process, and shows the default policy's readings when it is not. Builds through a daemon use the daemon's environment. The JSON has `enabled`, `policy`, `readings`, `unreadable`, `staticLimitsOnly`, `runningBuilds`, `anotherBuild` and `history`. If the running builds cannot be read, `anotherBuild.starts` is `null` and the text says that it is unknown, unless the readings alone already hold a build. An invalid `NOXI_ADAPTIVE_JOBS` makes it exit with status 1.

### Limits

Only builds on the same store by processes with the policy enabled are counted; builds of CppNix, of other stores and other programs show only in the pressure, memory and load readings. Builders are not put in cgroups of their own: that needs a delegated cgroup subtree with the memory controller, which a desktop session's scope does not have. The samples miss processes that start a session of their own and short peaks between two samples; the `wait4` value shows the largest single process only if that is clearly larger than the noxi process the builder was forked from. The estimate of a build whose inputs changed may be wrong, and a build that needs more than estimated is not stopped. Builds that a machine of the `builders` setting runs are neither measured nor held, also when the machine is another local store.

## Remote builder pool

The machines remain those of the `builders` setting and the machines file, in CppNix's format. The pool keeps what is known about them in `STATE_DIR/noxi`, where `STATE_DIR` is the state directory of the store being built: the one the build hook uses for `current-load`. The policy, the drained machines, the memory limits and the last connections are in `builders.json`, the durations of builds in `builder-history.json`, at most 4096 entries. The pool exists once a `noxi builders` command has set or recorded something, which `status` never does. Without `builders.json` the hook chooses as CppNix's does and records nothing.

- `noxi builders policy static|cost` sets the pool up and selects how machines are chosen. `static` is CppNix's choice, the lowest load relative to speed. `cost` chooses the machine expected to finish the build soonest; see below. Without an operand the command prints the policy.
- `noxi builders drain MACHINE...` gives machines no new builds of this store. Builds they run finish. A drained machine is left out as if it could not build the derivation: the build goes to another machine, is built locally if it may be, or fails with CppNix's `Failed to find a machine for remote build!` and a line per drained machine. `--wait` returns once no build of this store runs on the machines, and fails if one is undrained meanwhile or if the builds cannot be counted. `noxi builders undrain MACHINE...` gives them builds again, or forgets a machine that is no longer in the `builders` setting.
- `noxi builders memory [--pass-for SECONDS] MACHINE [SIZE|none]` shows, sets or removes the memory that the builds of this store on a machine may need together, and sets how long others may pass a build that does not fit, 60 seconds by default.
- `noxi builders probe [--json] [--limit SECONDS] [MACHINE...]` connects to the machines at the same time and records whether each can be reached, with the time the connection took. A machine that does not answer within the limit, 15 seconds by default, counts as unreachable. The command exits with 1 if one cannot be reached.
- `noxi builders status [--json] [--history]` shows each machine with its drained state, its memory limit, the result of the last connection and how many of its slots run builds of this store now, then the machines the pool knows that are not configured any more, and with `--history` the builds of each derivation on each machine.

MACHINE is the store URI as in the `builders` setting, with or without its parameters, or a host, which means every configured machine on that host whatever its protocol and user. A URI on several lines of the setting is one machine here.

### Choice by cost

The expected duration of a build on a machine is the mean of the derivation's latest builds there, or of those on other machines scaled by their speed factors, multiplied by one plus the share of the machine's slots that are busy. A derivation that no machine has built is given to the machine CppNix would choose.

If a busy machine is expected to finish the build much sooner than the best free one, the build waits. That needs an expected end on the busy machine, queueing included, in at most half the time and at least 10 seconds earlier. The expected end counts the builds that run there and those that already wait for the machine, in the order in which they began to wait, so builds that wait together do not all count on the same free slot. The time already waited counts against the busy machine, so the wait ends when the advantage is used up. A build there that takes longer than before is expected to end at any moment: the wait goes on within that bound, and a wait that begins then says so. If a build there was never measured, its end is unknown and nothing waits for it. The hook reports each wait once, again after the command was interrupted and started anew, and does not sleep: the build is offered again every `build-poll-interval` seconds, as when all machines are busy.

A machine whose last connection failed is avoided for 30 seconds, doubling with each failure up to 30 minutes, or until a probe reaches it. It is still tried if no other machine can take the build and it may not be built locally. A connection that ended because the command was interrupted is not recorded. Under `static`, the hook tries every machine as CppNix does.

### Memory limits

With a memory limit, the hook counts each build it sends to the machine with the peak its derivation reached in local builds measured by `NOXI_ADAPTIVE_JOBS`, or 1 GiB without one, and sends no further build that does not fit. A build that needs more than any machine's limit goes to a machine that runs none of this store's builds. Several lines for one URI share the limit and count each other's builds.

A build that does not fit waits for the machine that is closest to having room, and later builds that fit may pass it for `--pass-for` seconds. After that the machine keeps room for it: it gets another build of this store only if the waiting one still fits next to it. The build that has waited longest comes first, and one message names it:

```
noxi: 'ssh-ng://builder' now keeps room for '/nix/store/...-bulky.drv', which counts with 1900 MiB and has waited 60 s for it
```

A waiting build counts only while the command that wants it runs: the hook keeps a file in `STATE_DIR/noxi/builder-waiters` locked, so an interrupted or killed command frees the machine at once. One exception: a hook ends with the build it sent, and the waits it noted then stay valid until the command's next hook takes them over, for at most twice `build-poll-interval` plus 15 seconds. If the command is killed in that time, the machine keeps room that long. The waits are in `builder-waits.json`. This applies only to a build that has to run on a machine; one that may be built locally is, if it finds no room.

The limit is a figure the user sets; noxi does not ask the machine what it has.

### Records and locks

Once the pool exists, the hook records each connection and the duration and result of each build on each machine, whatever the policy. The builds that run on a machine are the locked slot files of `current-load`, which the hooks of noxi and of CppNix share. They are counted by trying each lock while holding `main-lock`, as a hook does when it takes a slot, so counting never makes a slot look busy to a hook. `drain` marks the machine under the same lock: a hook that chose the machine before holds its slot by then, and every later one sees it drained. If the locks cannot be tried, the number is reported as unknown, never as none. The `noxi builders` commands and the hook wait at most 5 seconds for the lock of a pool file; the hook then warns that a connection or a build is not recorded and goes on. A hook that waits for `main-lock` itself waits without limit, as CppNix's does.

A state file that cannot be read or is damaged is not taken for a missing one: the `noxi builders` commands fail and say why, the hook warns that drained machines may get builds and goes on as without the pool, and neither replaces the file.

The state directory of the system store belongs to root, so changing the pool of builds through the system daemon needs root, as editing the machines file does. The pool of a store the user owns, such as one given by `--store` or `local?root=`, needs no privilege. The files are readable by everyone.

### Limits

Builds that other computers, or other stores on this one, send to a machine are not seen, so a drained machine without builds of this store may still be busy. CppNix's own hook ignores the pool: it sends builds to drained machines, though they are counted. A hook that is killed leaves its slot free while the machine may still run the build. The worker protocol reports neither the memory of a remote build nor what the machine has free, so local peaks stand in for them. Durations include copying inputs and outputs. Probing is on request only. The tests use local stores and an `ssh` stand-in as machines; no real remote host was used.
