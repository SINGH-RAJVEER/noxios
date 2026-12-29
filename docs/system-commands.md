# Native system commands

`noxi system` builds a NixOS system toplevel and applies it with the [NixOS action meanings](system.md#system-generations): `build`, `test`, `boot`, `switch`, and `dry-activate`. `noxi system rollback` returns the system profile to an earlier generation. Both commands evaluate and build through the in-process compatibility implementation. They do not start the `nix`, `nix-build`, or `nix-env` executables. Each run is recorded in the [snapshot journal](snapshots.md).

The implementation is `crates/noxi-system/src/rebuild.rs`, and the `noxi` binary dispatches to it.

```
noxi system build|test|boot|switch|dry-activate [--flake PATH[#HOST] | --file PATH [--attr ATTR]] [--update [INPUT...]] [--profile-name NAME | --profile PATH] [--install-bootloader] [--no-snapshot] [--json] [--events] [--print-build-logs] [--out-link PATH] [--store-path PATH] [--expect-derivation DRV]
noxi system preview [--flake PATH[#HOST] | --file PATH [--attr ATTR]] [--no-build] [--baseline-lock PATH] [--trace-inputs] [--json] [--events] [--print-build-logs] [--store-path PATH] [--expect-derivation DRV]
noxi system rollback [--to GENERATION] [--profile-name NAME | --profile PATH] [--restore-source] [--keep-data | --restore-data] [--no-snapshot] [--json] [--events]
```

The checks around a switch and a rollback, and `noxi system boot-space`, `fallback`, `recover`, `source` and `data`, are described in [Switching and going back safely](system-recovery.md).

## Mapping to nixos-rebuild

The behavior follows `nixos-rebuild-ng` 26.11. Its `services.py`, `nix.py` and `models.py` were the reference.

| Step | nixos-rebuild | noxi system |
|---|---|---|
| Default source | `--flake /etc/nixos` when `/etc/nixos/flake.nix` exists (its symbolic link resolved), else the classic path | The same. The classic fallback is always `<nixpkgs/nixos>`. |
| Flake attribute | `PATH#nixosConfigurations."HOST".config.system.build.toplevel`, where HOST defaults to the host name, then `default` | The same |
| File attribute | `nix-build FILE --attr ATTR.config.system.build.toplevel`, or `config.system.build.toplevel` without `--attr`. A directory means its `system.nix`, else its `default.nix` | The same, evaluated and built in-process |
| Build | `nix build --print-out-paths` or `nix-build`, with a `./result` link only for `build` | The result is read from a link. For `build` the link is `./result` or `--out-link`. Otherwise the link is a temporary one, removed after the run. |
| Profile | `--profile-name NAME` selects `/nix/var/nix/profiles/system-profiles/NAME` | The same. `--profile PATH` and `NOXI_SYSTEM_PROFILE` also select an explicit path. |
| `switch`, `boot` | `nix-env -p PROFILE --set TOPLEVEL`, then `TOPLEVEL/bin/switch-to-configuration ACTION` | The same steps, in-process, under the profile lock |
| `test`, `dry-activate` | `switch-to-configuration ACTION` only | The same |
| Bootloader | `NIXOS_INSTALL_BOOTLOADER` is `1` with `--install-bootloader`, else `0` | The same |
| Activation output | Sent to standard error | The same, read line by line on the way so that the step and the units are known |
| Rollback | `nixos-rebuild switch --rollback` runs `nix-env --rollback`, then `switch-to-configuration switch` | `noxi system rollback`, plus `--to N` |

These are the exact differences:

- noxi does not wrap activation in `systemd-run`. nixos-rebuild does this when `/run/systemd/system` exists, so that activation survives a lost terminal. noxi runs `switch-to-configuration` as a direct child.
- noxi does not run nixos-rebuild's check that `TOPLEVEL/nixos-version` exists before `--set`. Instead, `noxi system` requires the activation program to exist before it changes the profile.
- noxi does not elevate privileges. An unprivileged `test`, `boot`, `switch`, or `rollback` is refused before it reads the profile (see below). nixos-rebuild offers `--sudo` for this.
- noxi does not use the classic fallbacks `system.nix` in the current directory, `<nixos-system>`, or `/etc/nixos/system.nix`. Without `--flake` or `--file`, the only fallback is `<nixpkgs/nixos>`. `--attr` requires `--file`.
- `rollback` is a separate subcommand, and it always activates with `switch`. nixos-rebuild also has `test --rollback` and `boot --rollback`.
- Unsupported nixos-rebuild options: `--upgrade`, `--upgrade-all`, `--target-host` (for switching another machine see [Deploying to another machine](#deploying-to-another-machine)), `--build-host`, `--specialisation`, `build-vm`, `build-image`, `repl`, `edit`, `list-generations`, and pass-through Nix flags.
- A switch whose closure is already the newest generation reuses that generation instead of creating a new one, as `nix-env --set` does.

## Flags

| Flag | Meaning |
|---|---|
| `--flake PATH[#HOST]` | Build `nixosConfigurations."HOST"` of the flake. A local directory, `path:` or `git+file://` reference has its `flake.lock` reported and recorded. Any other reference is passed through unchanged. |
| `--file PATH` | Build from a Nix file, a directory, or `<lookup-path>`. |
| `--attr ATTR` | Build `ATTR.config.system.build.toplevel` of `--file`. |
| `-I PATH`, `--include PATH` | Add an entry to the lookup path of `--file`, before those of `NIX_PATH`. A flake has no lookup path, so it is refused there. |
| `--nixos-config PATH` | Use this file as `<nixos-config>`, as `-I nixos-config=PATH` does. |
| `--update [INPUT...]` | Before evaluation, re-lock the named inputs of a local flake, or all inputs when none are named. This uses [`noxi flake update`](flakes.md#native-noxi-flake-update). A failed update stops the run before any build. |
| `--profile-name NAME` | Use `/nix/var/nix/profiles/system-profiles/NAME`. `system` names the default profile. |
| `--profile PATH` | Use an explicit profile path. |
| `--install-bootloader` | Run the activation program with `NIXOS_INSTALL_BOOTLOADER=1`. |
| `--no-snapshot` | Write no journal record, and say so. |
| `--json` | Print one JSON object on standard output instead of the text report. |
| `--events` | Write one JSON object per line to standard error instead of status lines. See [Events](#events). |
| `--print-build-logs`, `-L` | Show the builds' own output, each line prefixed with its build. |
| `--store-path PATH` | Use this system, which is already built and in the store, instead of evaluating and building one. With `--expect-derivation`, the configuration is still evaluated, not built, and must give that derivation, and the derivation must build this system, so the lock file recorded in the snapshot is the one the system was built from. Both are checked before a generation is registered. |
| `--expect-derivation DRV` | Fail in the evaluate phase with `E0002` unless the configuration evaluates to this derivation. The message names what differs when the store still has the expected derivation. |
| `--out-link PATH` | `build` only. The result link; `./result` by default. |
| `--to GENERATION` | `rollback` only. The generation to select; by default, the newest one older than the current. |
| `--ignore-boot-space` | `switch` and `boot` only. Go on although the [boot partition](system-recovery.md#boot-partition-space) has no room. |
| `--no-data-backup` | `switch` and `test` only. Make no [backup of declared data](system-recovery.md#backups). |
| `--restore-source` | `rollback` only. Put back the [configuration of the generation](system-recovery.md#the-configuration-of-a-generation). |
| `--restore-data`, `--keep-data` | `rollback` only. What to do with [data of services](system-recovery.md#before-a-rollback) the target cannot read. |

## Phases and the final report

Status lines go to standard error in the cargo style: a verb right-aligned to 12 columns, then what it applies to. They come in the phase order given in [docs/logging.md](logging.md#rebuild-phases-and-visible-progress):

```text
    Resolved switch flake /etc/nixos#nixosConfigurations."host".config.system.build.toplevel, lock /etc/nixos/flake.lock sha256 ..., revision 3f9a1c2
     Updated /etc/nixos/flake.lock: 1 input changed, 0 unchanged
             changed  nixpkgs  ...
  Evaluating nixosConfigurations."host".config.system.build.toplevel of /etc/nixos
   Evaluated nixos-system-host-25.11 in 2.81s
     Planned 4 derivations to build, 12 paths to download (3.1 MiB, 11.8 MiB unpacked)
             unit-web.service: its text changed
               always built locally (allowSubstitutes is off)
               leads to 2 more builds: system-units, nixos-system-host-25.11
    Building unit-web.service
   Completed unit-web.service in 40ms [1/4]
 Substituted 12 paths from cache.nixos.org (3.1 MiB in 1.20s)
       Built /nix/store/...-nixos-system-host-25.11
    Compared 1 package added, 0 removed, 2 changed, 1 rebuilt; disk +1.2 MiB
             restart: web.service
   Preparing switch: profile /nix/var/nix/profiles/system at generation 118 -> generation 119, running /nix/store/...
  Activating running /nix/store/.../bin/switch-to-configuration switch
    Verified running system changed, boot default changed
    Finished switch in 2m 14s
```

| Verb | Line |
|---|---|
| `Resolved` | The action, the source kind, the reference and attribute, the lock path with its sha256 (or "not present yet"), and the source revision |
| `Updated` | Only with `--update`. The lock path and the change counts, followed by the change report aligned under it |
| `Evaluating` | The attribute and source being evaluated |
| `Evaluated` | The system's derivation and how long evaluation took |
| `Planned` | The expected builds, source fetches and downloads, then [why each build is needed](#why-a-build-is-expected), at most eight causes |
| `Building`, `Completed`, `Failed` | Each build, with the step it failed in |
| `Fetching` | A source that a derivation or the evaluator downloads |
| `Substituted` | How much came from which caches |
| `Built` | The realized toplevel path |
| `Compared` | What the built system changes, compared with the running one. See [Preview](#preview). |
| `Preparing` | The profile, its current generation, the proposed generation (for `switch` and `boot`) and the running system |
| `Skipped` | `build` only, in place of preparing and activating: no activation occurred |
| `Activating` | The activation program and action that are running |
| `Verified` | Whether the running system and the boot default changed |
| `Finished`, `Failed`, `Stopped` | The action and its elapsed time. `Stopped` means the run ended before changing anything. |

On a terminal the verbs are bold green, and red for `Failed` and `Stopped`. Color follows [the palette in docs/logging.md](logging.md#terminal-palette), and is off when standard error is not a terminal, when `NO_COLOR` is set, or when `TERM` is `dumb`. `CLICOLOR_FORCE` turns it on. `COLUMNS` overrides the detected width.

The activation program's output appears between these lines. On a terminal, one live line at the bottom shows the running builds and their steps; it is not written when standard error is redirected. There are no percentages. Notes such as `note: --no-snapshot ...` and warnings such as `warning: cannot write the snapshot journal ...` are separate lines.

The final report goes to standard output. It lists:

- the action and the outcome (with the failed phase)
- the built closure and, for `build`, the out link
- the profile
- `running system:` and `boot default:`, each marked `changed` or `unchanged`, with the before and after paths and their generation numbers when a generation of the profile points at them
- the current and previous generation
- the snapshot id
- a `rollback:` command

The rollback command is `noxi system rollback --to N`, followed by `noxi snapshot rollback ID` when a successful snapshot recorded generation N. After `test`, which changes only the running system, the report names `PROFILE/bin/switch-to-configuration switch` or a reboot instead. All of these values are read from the filesystem after the run. They are not inferred from the action. A successful closure alone is never reported as a successful `switch`.

The action-specific notes are:

- `build` stops after realization, and no activation occurred.
- `boot` leaves the running system unchanged until the next boot.
- `test` leaves the boot default unchanged.
- For `dry-activate`, the intended changes are listed by the activation program, and none were applied.

The boot default is the target of the profile link, that is, the profile's current generation. `switch-to-configuration boot` makes that generation the bootloader default. noxi does not read the bootloader configuration itself.

### Verification checks

After activation, the run fails in the `verify` phase if one of these checks does not hold:

- After `switch` and `boot`, the profile points at the new closure.
- After `switch` and `test`, the running-system link points at the new closure.
- After `rollback`, the profile is at the selected generation and the running-system link points at its closure.

## Failures

An error prints one rustc-style diagnostic on standard error, followed by the `Failed` or `Stopped` status line:

```text
error[A0003]: "/nix/store/.../bin/switch-to-configuration switch" exit status: 4; activation may have applied part of its changes
 |
 = note: `noxi system switch` stopped in the activate phase
 = note: the profile now points at generation 119 (boot default changed); the running system link is unchanged
 = help: inspect the activation output above; `noxi system rollback` returns the profile to the previous generation
      Failed switch after 41.20s
```

The title is the cause. The first note names the phase. The second note is the state sentence, written after the profile and running-system links are read again. If `switch-to-configuration` exits non-zero after `switch` or `boot` moved the profile, it says that the profile now points at the new generation, and whether the running-system link changed. Activation may have applied some of its changes, and the title says so. The help names `noxi system rollback`.

A failed build names the derivation, the step it was in, the end of its log, and what needs it:

```text
error[B0001]: build of `crash-2.0` failed in buildPhase after 20ms
 |
 = note: compiling crash-2.0
 = note: crash-2.0.c:3: error: expected ';'
 = note: required by `system-path` -> `nixos-system-test-1.0`
 = help: see the full log with `noxi log /nix/store/...-crash-2.0.drv`
```

The JSON report repeats these facts in `outcome`: `code`, `step`, `units`, `required_by`, `log`, `detail` (the evaluator's report, with `--events`) and `failures`, one object per failed activity with its log tail. A build that fails without its builder failing, because of a wrong hash, a timeout, a missing output or a builder machine that cannot be reached, has its reason in the printed text and the `message` events, not in `outcome`.

`noxi explain CODE` prints what a code means and what to do about it. The `--json` outcome message and the snapshot record keep the cause and the state sentence joined by `; `.

| Code | Phase | Typical cause |
|---|---|---|
| `R0001` | `resolve` | A missing flake directory or `flake.nix`, a missing file, or `--update` with a non-local flake |
| `A0005` | `resolve` | For rollback, a missing or already current generation, or a profile with only one generation |
| `R0002` | `update` | The lock operation failed |
| `E0001` | `evaluate` | The configuration failed to evaluate, or did not produce exactly one derivation. Flakes and files are both evaluated before anything is built, so this is never reported as a build failure. |
| `R0003` | `resolve` | The configuration changed since the candidate was copied |
| `R0004` | `resolve` | The files of a candidate could not be saved. The message says which files are back, which are not, and where the versions of those are |
| `R0005` | `resolve` | The candidate does not exist, is not built, or cannot be used |
| `E0002` | `evaluate` | The configuration evaluates to another derivation than `--expect-derivation`, or that derivation does not build `--store-path` |
| `F0001` | `evaluate`, `build` | A flake input, or a source a derivation downloads, could not be fetched. A fetch by the evaluator is recognised with `--events`; without it the evaluator prints its own report, and the code is `E0001` |
| `S0001` | `build` | A path a cache offers could not be copied |
| `B0001` | `build` | A derivation failed to build |
| `B0002` | `build` | The temporary directory or the out-link could not be created |
| `A0001` | `prepare activation` | The root check refused the run |
| `A0002` | `prepare activation` | The snapshot journal is unwritable (for `test`, `boot`, `switch`, `rollback`), the activation program is missing, or the profile could not be switched |
| `A0003` | `activate` | The activation program exited non-zero in another way, or could not be started |
| `A0006` | `activate` | The boot loader step failed, before any unit changed |
| `A0007` | `activate` | The activation script failed |
| `A0008` | `activate` | Units failed to stop, start, restart or reload |
| `A0009` | `activate` | The new init needs a reboot; no unit changed |
| `A0010` | `prepare activation` | The [boot partition](system-recovery.md#boot-partition-space) has no room for the new generation, or a chosen fallback would leave the boot menu |
| `A0011` | `prepare activation` | `noxi system recover`: the last activation is not complete. The other commands: another activation is still going on |
| `A0012` | `prepare activation` | The target declares that it cannot read the [data of a service](system-recovery.md#data-of-services) |
| `A0013` | `prepare activation` | The declared backup of a service's data could not be made or restored |
| `R0006` | `prepare activation` | The source of a generation cannot be restored |
| `A0004` | `verify` | A verification check failed, or a mutating run's snapshot record could not be finished |

The steps inside `activate` come from the lines `switch-to-configuration` prints, such as `stopping the following units:`, and from its exit status: 2 when the activation script failed, 4 when units failed, 100 when a reboot is needed. A system with a changed `switch-to-configuration` that prints other lines is still activated, and its failure is then reported as `A0003` without a step.

## Preview

`noxi system preview` reports what a configuration would change before anything is applied. It evaluates and builds the system, compares it with the running one, and prints one report. It registers no generation, runs no activation program, writes no lock file and no snapshot record, and needs no root. `--no-build` stops at the plan: it says which builds and downloads are needed and why, and lists packages, services and disk space as not known, because only a built system shows them.

```text
Running: /nix/store/...-nixos-system-host-25.11
Candidate: /nix/store/...-nixos-system-host-25.11
Derivation: /nix/store/...-nixos-system-host-25.11.drv
Inputs, since snapshot 0007:
  changed  nixpkgs  rev 3f9a1c2 -> 81bd0e4, last modified 2026-01-04 -> 2026-02-01
Work: 5 derivations to build
  base-1.1: base 1.0 -> 1.1
    not in https://cache.nixos.org
    changed by flake input nixpkgs
    leads to 3 more builds: tool-1.0, system-path, nixos-system-host-25.11
  unit-web.service: its text changed
    always built locally (allowSubstitutes is off)
    changed by the configuration
    defined by systemd.services.web in web.nix
Packages:
  + hello 2.0, +226.2 KiB
  - gone 3.1, -1.4 KiB
  ~ base 1.0 -> 1.1, +12.0 KiB
Services:
  stop    old.service  not in the new configuration
  restart web.service  Service.ExecStart changed
  start   new.service  new, wanted by multi-user.target
  keep    db.service   Service.ExecStart changed, but restartIfChanged is off
Disk: +236.8 KiB (512.0 KiB added, of which 512.0 KiB are new in the store; 275.2 KiB are released once no generation needs them and garbage is collected)
```

`build`, `test`, `boot`, `switch` and `dry-activate` print the same plan before they build and the same comparison before they activate, in short form, and `--json` has both in full as `plan` and `changes`. What only `preview` does is attribute a change to an input or an option, since that takes further evaluations.

### Why a build is expected

Each build has two explanations.

Why it is not substituted: every cache in `substituters` is asked on its own, so a cache that does not have the path is told apart from one that cannot be reached and from one whose signature no trusted key made. The other reasons are `allowSubstitutes = false` (unless `always-allow-substitutes` is set), `substitute = false`, an empty `substituters`, and an output path that is only known after the build. A path that a cache offers without a trusted signature is refused when it is copied, so the plan counts its derivation as a build. `preferLocalBuild` is reported as `prefer_local`; it does not keep a path from being substituted.

Why it is needed: the derivation is compared with the one in the graph of the running system, down to the nearest input that differs. The cause is a changed attribute of the derivation itself, a changed source file, a changed, added or removed input, a package that is new, or a result that is no longer in the store. A build that differs only because another build does is grouped under that one. This needs the running system's derivation, which the store keeps while `keep-derivations` is on. Without it, the report says so and groups the builds by why they are not substituted.

`preview` also says where a cause comes from:

- The lock file of the running system is the copy in its latest snapshot record, or the one given with `--baseline-lock`. If inputs changed since, the configuration is evaluated once more with that lock file. A build that no longer differs then was changed by an input, and any other by the configuration. With several changed inputs the report says "at least one of the flake inputs a, b", and `--trace-inputs` evaluates once per input to tell which. It names inputs without "at least one of" only when each could be reverted alone, the build does not change when all the others are reverted together, and, with three or more named inputs, it does change when all but one of those are reverted together. Otherwise it goes on naming all of them: some inputs evaluate only together, as Nixpkgs and Home Manager can, a change that either of two inputs is enough for does not show when one of them is reverted, and two inputs can cancel each other out. These combinations are the only ones that are tried, so with four or more named inputs, two that cancel each other out are not noticed. What could not be tested is named: "at least one of the flake inputs a, b (a could not be tested alone)", or "(a, b could not be tested together)". In JSON, `each` is true when every named input made a difference, `untested` lists the inputs that could not be tested alone, and `untested_together` those that could not be tested together. Without `--trace-inputs` nothing is tested, and both are empty. A build that an input changed is compared once more: if, with that lock file, it still differs from the running system, the configuration changed it too, and the report says "changed by flake input pkgs and by the configuration" (`"kind": "both"` in JSON). Only the build's own attributes, sources and inputs count for that, not a change further down that is listed as a cause of its own.
- When this cannot be established, the report says that it is not known and why (`"kind": "unknown"`), rather than name a side: `flake.nix` asks for other inputs than the earlier lock file has, for example after an input's URL changed without a lock update, or the configuration does not evaluate with that lock file.
- For the derivations NixOS generates from an option, namely units, unit scripts, `/etc` files, `system-path`, `nix.conf` and the user database, the report names the option and the files that define it.

Limits: substituters that a flake sets in its own `nixConfig` are not asked, and with a remote or daemon store the client's `trusted-public-keys` decide what counts as signed.

### Service effects

Service effects come from comparing the unit files of the two systems by the rules of NixOS's own `switch-to-configuration`, ported from `switch-to-configuration-ng` in nixpkgs revision 26.11pre: which keys are ignored, which only reload a unit, templates and drop-ins, `restartIfChanged`, `reloadIfChanged`, `stopIfChanged`, `stopOnRemoval`, `X-Reload-Triggers`, socket activation, mounts and swap devices in `fstab`, and the units that active targets start. `systemctl show` says which units are active, or the program in `NOXI_SYSTEMCTL`.

Some effects cannot be known before activation and are listed as unknown, never guessed:

- When the active units cannot be read, or the running-system link is not `/run/current-system`, the effects are those on a machine where every unit of the running system is active, and the report says so.
- Units with `PartOf=`, `Requires=` or `BindsTo=` on a unit that stops: systemd stops them too, and whether they run again depends on what else wants them.
- User units: every logged-in user has their own service manager.
- An activation script that asks for restarts itself.

Activation also always restarts `sysinit-reactivation.target`, which is not listed.

Packages are grouped by name as in `nix store diff-closures`, and sizes are those of unpacked store paths. Space that only the running system uses is freed when its generations are deleted and garbage is collected, not by the switch.

`noxi_system::units::compare` is the comparison as a library function. It takes two system toplevels, the active units and the location of the store, and returns every effect with its reason and the unknown ones.

## Candidates

`noxi system candidate` changes a configuration without risking the one that works. It copies the configuration to a staging directory, where it is edited and built. The original is replaced only after the copy is built, if nobody changed the original meanwhile, and if the saved configuration evaluates to the derivation that was built.

```console
$ noxi system candidate new --flake /etc/nixos#host
candidate: 19b43f0a2c8-1f4a
of: /etc/nixos
copied: the files of the repository /etc/nixos that Git does not ignore
state: not built
edit: /home/user/.local/state/noxi/candidates/19b43f0a2c8-1f4a/source
$ $EDITOR /home/user/.local/state/noxi/candidates/19b43f0a2c8-1f4a/source/configuration.nix
$ noxi system candidate build 19b43f0a2c8-1f4a
$ noxi system candidate publish 19b43f0a2c8-1f4a
```

| Command | What it does |
|---|---|
| `new [--flake PATH[#HOST] \| --file PATH [--attr ATTR] [--nixos-config PATH]]` | Copies the configuration and records the SHA-256 digest of every file |
| `build CANDIDATE [--attr ATTR]` | Evaluates and builds the copy, with the report of [`noxi system preview`](#preview), and keeps the result. `--attr` builds another output of the flake, such as `homeConfigurations.user.activationPackage`, next to the system |
| `publish CANDIDATE` | Replaces the original files, evaluates them again, and prints the command that activates the result. It has the derivation to expect and, for a file, the lookup path as `-I` entries, so it means the same for another user such as root |
| `refresh CANDIDATE [--keep-staged \| --keep-original] [FILE...]` | Takes over the files that changed in the original. A file that changed on both sides is a conflict and stays as it is (`R0003`, naming the files). `--keep-staged` settles conflicts in favour of the copy and `--keep-original` in favour of the original, and both keep the other staged edits: see [conflicts](#conflicts) |
| `show CANDIDATE`, `list` | Shows candidates with their changes and conflicts |
| `discard CANDIDATE` | Removes the copy and what was edited in it. Versions of your own files that it still has from a publish are put aside first. A build of it that still runs ends without a result |

Every command takes `--json`. `build` and `publish` take `--events`, with the [events](#events) of the other commands. Candidates are kept in `$XDG_STATE_HOME/noxi/candidates`, or the directory in `NOXI_CANDIDATE_DIR`. None of these commands activates anything or needs root, except where the original can only be written by root.

What is copied: for a flake in a Git repository the files Git knows, with a repository of its own at the same commit and with the same index, so that the revision, the dirty state and untracked files mean the same as in the original. For a `path:` flake and a jj repository without Git, everything in the directory, except that `.git` and `.jj` of a `path:` flake are copied again before each build because they are part of its hash. For a configuration file, everything in its own directory. When that directory is inside a repository, the copy also has the files of the repository that the configuration names, with a relative path in a Nix file or with a link, the files that those name, and so on; `../.` and other directories that contain the configuration stand for the files in them that Git or jj tracks. The rest of the repository, which can be a whole home directory, is not copied and not read. A path that is put together during the evaluation, such as `./. + "/../x.nix"`, is not found that way, and the build of the copy then says that the file does not exist. A configuration that asks first with `builtins.pathExists` builds without the file and says nothing, so the preview can differ from a direct build; `publish` compares the two, names the difference and puts the originals back. A `.git` without a repository in it, such as an empty directory, is passed over, and the root of the file system never counts as one. `new`, `show` and the JSON say what was copied.

A configuration directory that is a link, such as `/etc/nixos`, is resolved once, and the copy, the save and the flake references use the directory it leads to. Messages name both. A main file that is a link is edited where it leads to, unless that is in the store. A link to a file outside the configuration is copied as that file, so that it can be edited, and a link to a file inside it leads to the copy of that file. Deleting a link in the copy deletes the link, not the file it leads to. A directory that is a link is copied as that link, also when Git still lists files below it.

A file counts as removed when it is gone from the copy, not when the copy's `.gitignore` ignores it by now. A staged file that cannot be read is never taken for a removed one: `publish` refuses and names it. If you commit, stash, or add something to the index in the copy of a `path:` flake, the next `build`, which copies `.git` and `.jj` again, puts the copy's own aside and names it. If the original is a linked worktree or a submodule, its `.git` is a file that names the real repository, and so is the one in the copy of a `path:` flake: a commit there is one in the original's repository, on the same branch. In the copy of a flake in Git, `refresh` moves the branch back to the commit of the original. Commits you made there stay in the copy's reflog (`git reflog`), and stashes and other branches are not touched.

`publish` refuses, without changing a file, when a file differs from what was copied (`R0003`, naming the files) or the copy was edited after it was built (`R0005`). It also refuses a file that a new one cannot or should not take the place of (`R0004`), and says what to do: one that has another hard link, that is a mount point, that is immutable or append-only, that you cannot write, or whose directory you cannot write. `show` and the JSON name these files as soon as they are changed, and `build` warns about them before it evaluates anything. It does not refuse, because another user, such as root, can publish what you built. The files are then replaced one by one under a lock, each by a rename that keeps its mode, owner, access lists and user attributes, and each only if it still has the content that was checked and, for a link, still leads where it did; otherwise the files already replaced are put back (`R0003`). Only root can keep a file of another user, and only a member of its group can keep that. A file that a group maintains, such as one of `root:wheel` with mode `664`, can therefore be changed by a member, but it belongs to that member afterwards; its group, mode and access lists stay, and the earlier owner can do with it what the group and everybody else can. The message says so for each file. A journal has the old content, and a copy of it that was damaged since is not put back. When a file cannot be put back, or someone edited it after it was replaced, it is left alone, and the message names it and where its earlier version is. A replaced file that cannot be read, and that has the size and time of the published version, counts as one that cannot be put back: once it can be read, the next command restores it. An interrupted publish is undone by the next `new`, `build`, `refresh`, `publish` or `discard` of a candidate of the same configuration in the same candidate directory; `show` and `list` do not change files, and `noxi system build` or `switch` on the original read it as it is. If the saved configuration evaluates to another derivation than the one built, the old files are put back (`E0002`), and the message names what differs. A candidate that cannot be read, because it is damaged or from a newer noxi, does not keep the others from being used; if it has an unfinished publish, commands that would change the same configuration stop and name it.

The same rule holds for every file that a command replaces or removes, in the configuration and in the copy. The command looks at what is really there right before. It then moves the file away in one step and looks again. It deletes it only if it is a version that is recorded and is still somewhere else, or one that nobody needs: what a publish that is undone wrote, or a version of the copy that the original had too and has replaced. Anything else stays or is put aside, and is named. If the process is killed before it can name a version, the next `new`, `build`, `refresh`, `publish` or `discard` of a candidate of the same configuration does.

Edits of the configuration that are saved while files are replaced or put back are therefore kept. The last one stays in its place where that is possible. Any other is put beside its file as `NAME.noxi-edited-CANDIDATE-N`, and the original goes to the `kept` directory described below; the message names both. The file beside it is yours to look at and remove: until then, Git shows it as untracked, and it is part of a `path:` flake. A file named `.noxi-CANDIDATE-swap-N` is one that is being replaced. One that is left behind is only removed when it holds the original or the published version; otherwise the message names it.

Nothing is written, moved or removed through a link in the place of a directory, in the configuration or in the copy, whether it leads outside or to another place inside, and whether it was there before or appears while the command runs. A publish that finds such a link treats it as an edit: it stops with `R0003` and undoes what it did. In the copy, such a link is a conflict for `refresh`, or an error that names the link. If the copy itself, or the `.git` of the copy of a flake in Git, is a link, commands that would write there refuse. The environment variables with which Git tells its hooks where a repository is, such as `GIT_DIR`, are not used.

A file of the original that was copied and cannot be read by now does not count as removed. `show` and `list` give it as `unreadable`, and `refresh` and `publish` refuse and name it.

If the original files cannot be put back, for example because a directory is not writable, the commands for this configuration stop with `R0004` until they can. To leave everything as it is instead, first copy the versions that the message names to where you want them, and then remove the `publish.json` that it names. Originals that are still in the candidate after that are put aside by the next command, not deleted.

### Conflicts

No version of a file is lost when a conflict is settled. The one that is given up is put aside in the `kept` directory next to the candidates, and the command names it, also when it fails afterwards. It stays there when the candidate is discarded; nothing removes or replaces it. `--keep-staged` and `--keep-original` settle only what an earlier command reported, in the versions it reported: a file that changed again since, or a new conflict, is reported and left for another decision. With `FILE` arguments, only these files are settled.

What `refresh` finds in the copy counts, also if Git ignores the file or it cannot be read: when the original adds or changes a file of the same name, that is a conflict. An edit of the copy that is saved while `refresh` runs is a conflict too, or, in the last moment before the file is replaced, put aside and named, with exit status 0 and `kept` in the JSON.

```console
$ noxi system candidate refresh 19b43f0a2c8-1f4a
error[R0003]: both the staged copy and the configuration changed these files
  note: configuration.nix
$ noxi system candidate refresh 19b43f0a2c8-1f4a --keep-staged configuration.nix
kept: configuration.nix is kept in /home/user/.local/state/noxi/candidates/kept/19b43f0a2c8-1f4a/1/configuration.nix
```

### Candidate JSON and limits

The JSON has `candidate`, `report` (the [JSON report](#json-output) of the build), `summary` (the lines of the comparison) and `outcome`. `candidate` has `id`, `root` (the directory that was copied, without links), `given` (the name you gave it, if that is another one), `copied` (what was copied, in words), `elsewhere` (the files of the repository that were copied from outside of the configuration's own directory), `source` (the copy), `entry` and `nixos_config` (its main files), `changes` and `conflicts` as `path` and `kind` (`added`, `modified` or `removed`, and `unreadable` for a file of the original that cannot be read any more), `blocked` (changed files that cannot be published, as `path` and `reason`), `built`, `derivation`, `closure`, `builds` (one per `--attr`), `lookup_path` (for a file, the entries it is evaluated with), `published`, and `restoring` (what an interrupted [restoration](system-recovery.md#the-configuration-of-a-generation) left; the next command that changes a candidate of the configuration removes it). `outcome` has the `files` a failure is about, and `kept`, a list of `path` and `file`, for the versions of files that were put aside, by this command or by an earlier one that was killed. A command can succeed and have some. `notes` has a line for each file that is not what it was besides its text: one that got another owner; one that got another group, because you are not in the one it had, so that its group and everybody else can do only what both could do before; and one that a restoration separated from another hard link. It is there for a command that failed as well.

Limits:

- Publishing several files is a journaled sequence, not one atomic step: a program that reads the configuration in that moment can see some of the new files with some of the old ones.
- An edit in the moment in which a file is replaced is noticed and kept, because the old file is exchanged for the new one and looked at again. This needs `renameat2`, which a few file systems do not have, and it does not cover a program that keeps the file open and goes on writing to it in place: what it writes after the second look is lost if the file was deleted then. An ordinary editor opens the file again for each save. The same two limits hold for an edit of the staged copy while `refresh` replaces a file there.
- If you move a directory of the configuration away while its files are replaced, and put a link in its place, the files in the moved directory can have the new content. The message names them, and their originals are in the `kept` directory.
- Candidates in another `NOXI_CANDIDATE_DIR`, such as those of another user, are not seen. If a publish of one was killed, only a command with that directory undoes it; `new` with another one copies the files as they are.
- Directory links that lead out of the configuration are kept as links and are not staged. In a flake, so are links with an absolute target. Submodules are not copied, so a flake with `?submodules=1` does not work as a candidate.
- For a configuration file, the evaluator's trace names files in the copy.
- A `path:` flake whose system depends on its whole source is refused with `E0002` when its Git or jj state changes between the build and the publish.

## Events

`--events` replaces the text on standard error by one JSON object per line, in the schema of [docs/logging.md](logging.md#structured-event-contract). Standard output still has the report. Every object has `schema_version`, `operation_id`, `seq`, `severity` and `kind`, and a `code` when something failed.

| Kind | Fields |
|---|---|
| `phase-started`, `phase-finished` | `phase`, `text` |
| `plan` | `builds`, `fetches`, `downloads`, `download_size`, `unpacked_size`, `text`, `details` (lines of text), `explanation` (as in the JSON report) |
| `activity-started` | `activity`, `activity_kind` (`fetch`, `substitute`, `build`, `activation`), `name`, `artifact` |
| `activity-step` | `activity`, `step`: a builder's phase, or `bootloader`, `stop-units`, `activation-script`, `start-units` and so on |
| `output` | `activity`, `line` |
| `activity-finished` | `activity`, `outcome`, `log` |
| `units` | `activity`, `action`, such as `stop`, `restart`, `skip`, `failed`, or `would-restart` in a dry activation, and `units` |
| `message` | `text` |
| `diagnostic` | `title`, `phase`, `notes`, `help`: the failure, as the terminal shows it |

## JSON output

`--json` prints one object:

```json
{
	"action": "switch",
	"source": { "kind": "flake", "path": "/etc/nixos", "attribute": "nixosConfigurations.\"host\".config.system.build.toplevel", "revision": "...", "dirty": false },
	"lock": { "path": "/etc/nixos/flake.lock", "exists": true, "sha256": "..." },
	"update": null,
	"derivation": "/nix/store/...-nixos-system-host.drv",
	"closure": "/nix/store/...-nixos-system-host",
	"plan": { "builds": 4, "fetches": 0, "downloads": 12, "download_size": 3250585, "unpacked_size": 12373196, "text": "...", "explanation": { } },
	"changes": { "packages": [], "rebuilt": [], "services": { }, "disk": { } },
	"preview": null,
	"out_link": null,
	"profile": "/nix/var/nix/profiles/system",
	"current_system": "/run/current-system",
	"generation": { "before": 41, "after": 42 },
	"running": { "before": "/nix/store/...", "after": "/nix/store/..." },
	"boot": { "before": "/nix/store/...", "after": "/nix/store/..." },
	"snapshot": "0007",
	"boot_space": { "status": "fits", "partitions": [] },
	"services": { "problems": [], "failed_before": [] },
	"data_backup": null,
	"data": null,
	"generation_source": null,
	"outcome": { "status": "success", "phase": "verify", "message": null },
	"rollback": "noxi system rollback --to 41"
}
```

Field notes:

- `lock` is null for `--file` and for non-local flake references.
- `plan` is null when nothing was evaluated. `changes` is null without a running system or a built one. `preview` holds the lock comparison of `noxi system preview`, whose `action` is `preview`.
- `update` is the [`noxi flake update --json` report](flakes.md#report), or null.
- `status` is `success`, `failed`, or `not-applied`. As in the snapshot journal, a success records `verify` as its phase.
- `boot_space`, `services`, `data_backup`, `data` and `generation_source` are described in [Switching and going back safely](system-recovery.md#json).
- For a refused or unresolved run, the state pairs are null.
- For `rollback`, `source` is the source recorded by the snapshot that created the selected generation, or null when no snapshot did.

## Exit status

The exit status is:

- `0` when every phase succeeded
- `1` when any phase failed, including a refusal
- `2` for a usage error

## Privilege and diversion

`test`, `boot`, `switch`, and `rollback` change the running system or its profile. When the effective uid is not 0, they are refused before anything else happens. In particular, the refusal comes before the profile is read and before the journal is opened, unless the run is diverted:

- For `test`, the activation program must be overridden.
- For `boot`, `switch`, and `rollback`, both the activation program and the profile must be overridden.

`build` and `dry-activate` are never refused. noxi does not run sudo itself.

The environment overrides are:

| Variable | Overrides |
|---|---|
| `NOXI_SYSTEM_PROFILE` | The profile path, unless `--profile` or `--profile-name` is given |
| `NOXI_CURRENT_SYSTEM` | The running-system link, `/run/current-system` by default |
| `NOXI_ACTIVATION_PROGRAM` | The program run instead of `TOPLEVEL/bin/switch-to-configuration` (for rollback, instead of `GENERATION/bin/switch-to-configuration`) |
| `NOXI_SNAPSHOT_DIR` | The snapshot journal directory |
| `NOXI_SYSTEMCTL` | The program asked for the active units instead of `systemctl` |
| `NOXI_CANDIDATE_DIR` | The directory [candidates](#candidates) are kept in |

The store, substituters, and other Nix settings come from the usual configuration and `NIX_CONFIG`, as for the compatibility commands. Flake builds also enable `nix-command flakes`.

## Snapshots

After resolve, a run begins a journal record with:

- the action
- the source kind, path, and attribute
- the lock path
- the profile
- the running-system link

Every later exit path finishes the record with the closure (null when the build failed) and the outcome: success, a failure with its phase, or not-applied for a refusal after the record began.

For flakes, the lock is read again when the record is finished. The record therefore keeps the lock the closure was built from, including one written by `--update` or by the build itself.

A journal that cannot be opened or written is handled by action:

- For `build` and `dry-activate`, it is a warning, and the run continues without a record. An unprivileged user without `NOXI_SNAPSHOT_DIR` is the usual case.
- For `test`, `boot`, `switch`, and `rollback`, it is a failure in the prepare-activation phase, reported after the build and before anything is changed.

`--no-snapshot` skips the journal and says so.

`noxi system rollback` uses the profile generations directly, so it works for generations that no snapshot recorded. It prints the id of the snapshot that recorded the selected generation, when there is one, and writes a new `rollback` record.

`noxi snapshot rollback ID` remains the way to roll back to a recorded snapshot and optionally restore its lock.

## Library API

`noxi_system::rebuild` exposes the following:

| Item | Purpose |
|---|---|
| `parse(args, env)` | Builds an `Invocation` from the arguments, reading the variables above through the `env` function. |
| `execute`, `run`, `main` | Run an invocation. `run` and `main` read the process environment. |
| `rebuild(RebuildOptions, out, err)` | Runs one rebuild. |
| `rollback(RollbackRequest, out, err)` | Runs one rollback. |
| `RebuildOptions` | Carries the injectable pieces: the `builder`, `activation_program`, `profile`, `current_system`, `journal`, `euid`, and `hostname`. |
| `Builder` | The build trait. `build(&BuildRequest)` returns the toplevel path or a `BuildError` naming the evaluate or build phase. `realise` does the same while reporting to a console, `check_closure` accepts a system given with `--store-path`, and `changes` compares two systems. `register_generation` creates the profile generation. |
| `CompatBuilder` | The default `Builder`. It runs the compatibility implementation on a 64 MiB stack thread, one build at a time per process. Its `register_generation` uses `noxi_store::profiles::create_generation`, which also makes the generation a garbage-collector root, when the closure is a store path. |
| `link_generation` | Creates a plain generation link, numbered the same way, for any other path. It is also the default `register_generation`. |

Any `Fn(&BuildRequest) -> Result<PathBuf, BuildError>` is a `Builder`.

## Verification

`crates/noxi-system/tests/rebuild.rs` runs the commands in-process with an injected builder. Its fixture closures have a `switch-to-configuration` shell script that logs its action and `NIXOS_INSTALL_BOOTLOADER`. For `switch` and `test`, the script moves the running-system link as the real program does. The profile, link, and journal are in a temporary directory.

The tests cover:

- `build` with its out-link and no activation
- `switch`, `boot`, `test`, and `dry-activate`, with their generation, profile, and running-system effects and records
- `--install-bootloader` and `--no-snapshot`
- an activation failure and a build failure
- a closure without an activation program
- the non-root refusal without diversion, and acceptance with full diversion
- rollback to the previous generation and with `--to`, including a missing or already current target and a profile with one generation
- the JSON shape
- flake host attribute selection
- usage errors

`crates/noxi-system/tests/rebuild_e2e.rs` builds for real through `CompatBuilder`, in a diverted `local?root=` store with no substituters. The toplevel is a `builtin:buildenv` derivation linking a directory that contains `bin/switch-to-configuration`. One test uses `--file` with `--attr`. The other uses `--flake PATH#host` with `--update` of a `path:` input, and checks that the snapshot kept the lock written by the update. The `builtin:buildenv` builder is used because a `/bin/sh` builder cannot run in a diverted store without the shell's closure in that store.

`crates/noxi-cli/tests/system.rs` runs the real `noxi` executable for a pretend machine: a diverted store, sandboxed builds by a static busybox, local caches, and a stand-in for `systemctl`. It covers a flake that does not evaluate, a failed build, an unreachable source, a failed service, a preview with a changed input and changed units, and caches that lack a path, cannot be reached, or offer it unsigned. Its candidates cover Git, `path:` and jj flakes and a channel configuration, with a build that fails, a source edited in between, and a saved configuration that evaluates to something else.

The unit rules have a table of cases in `crates/noxi-system/src/units.rs`. They were not compared with a run of the real `switch-to-configuration`.

## Replacements for the nixos-* tools

noxios keeps the `nixos-*` tools as compatibility commands. These `noxi` commands replace them:

```
noxi system version [--hash | --revision | --configuration-revision | --kernel-version | --specialisations | --label | --json]
noxi system enter [--root ROOT] [--system SYSTEM] [--command COMMAND | -c COMMAND] [--silent] [-- PROGRAM ARGS...]
noxi system option [-r | --recursive] [--flake REF[#HOST] | --file PATH [--attr ATTR] | --no-flake] [-I PATH] [--show-trace] [OPTION.PATH]
noxi system init [--root ROOT] [--dir DIR] [--flake] [--force] [--no-filesystems] [--show-hardware-config] [--kernel lts|latest]
noxi install [--root ROOT] [--flake FLAKE#NAME | --file FILE [--attr ATTR] | --system PATH] [--channel PATH] [--no-channel-copy] [--no-root-passwd] [--no-bootloader] [--option NAME VALUE] [-j N] [--cores N] [-I PATH] [--substituters URIS] [--show-trace] [--impure] [--keep-going] [-v]
```

Unless a section below says otherwise, these hold for every one of them:

- Usage errors exit with status 2. The upstream scripts exit with 1.
- Failures are rustc-style `error:` diagnostics, not the scripts' `$0: ...` lines. The exit status is the same.

### noxi system version

This is `nixos-version` (`crates/noxi-system/src/version.rs`). Upstream substitutes the values of one generation into a script when the system is built. noxi reads them from the running system instead:

- the version and code name from `/etc/os-release`
- the label from `/run/current-system/nixos-version`
- the specialisations from `/run/current-system/specialisation`
- the Nixpkgs and configuration revisions and the kernel version from the JSON document that the system's own `nixos-version` embeds. The kernel version falls back to the name of the kernel module directory.

On this NixOS host, every flag prints what `nixos-version` prints, with two exceptions:

- `--json` adds `label`, `distroId` and `codeName`.
- `--label` exists only in noxi.

### noxi system enter

This is `nixos-enter` (`crates/noxi-system/src/enter.rs`). It runs the script's steps with system calls instead of util-linux:

- It creates a private mount and UTS namespace. Without root, it also creates a user namespace.
- It binds `/dev`, `/sys`, `/proc` and `resolv.conf` into the root.
- It runs the system's activation script and `systemd-tmpfiles`.
- It runs the shell, the command, or the program inside the chroot.

A root without `etc/NIXOS` exits with status 126. `noxi install` uses this command for the boot loader and the root password. The install test runs it on a real installed root.

### noxi system option

This is `nixos-option` (`crates/noxi-system/src/option.rs`). It evaluates upstream's `nixos-option.nix`, vendored as `option.nix`, with the in-process `nix-instantiate`. It chooses the configuration in upstream's order. On a probe configuration, its output for a leaf option and for an attribute set was identical to `nixos-option`'s. Its tests evaluate real Nixpkgs modules when `NOXI_NIXPKGS` names a Nixpkgs source.

### noxi system init

This is `nixos-generate-config` (`crates/noxi-system/src/init.rs`). It ports the hardware detection of `nixos-generate-config.pl` probe for probe, and it writes the same templates. On this host, `--show-hardware-config` differs from `nixos-generate-config`'s only in the header, which names `noxi system init`. With `--flake`, it pins `nixpkgs` to the running system's revision.

On noxios (`ID=noxios` in `/etc/os-release`), `--flake` writes a noxios flake instead of the stock one. It has the live image's inputs (`nixpkgs`, the `noxi` source and `rust-overlay`), and its configuration imports `noxios.modules`, so a system installed from it keeps noxi as its package manager. It also copies the running system's `/etc/nixos/flake.lock` next to it when that lock pins those three inputs, so the flake evaluates from the same sources, offline from the image's store. On other systems, the generated `configuration.nix` and `flake.nix` are stock NixOS.

### noxi install

This is `nixos-install` (`crates/noxi-system/src/install.rs`). It follows nixpkgs' `nixos-install.sh` step by step. It runs `nix build`, `nix-build` and `nix-env` in-process, and it runs `noxi system enter` as a child process where the script runs `nixos-enter`:

1. Check the root and choose the configuration:
   - The root must exist, and every directory up to it must be readable and searchable by others.
   - The configuration is `--flake`, `--file`/`--attr` or `--system`. Without one, noxi searches as the script does: `system.nix` or `default.nix` upwards from the current directory, then `/etc/nixos/system.nix` and `/etc/nixos/default.nix`, then `$NIXOS_CONFIG` and `ROOT/etc/nixos/configuration.nix`.
   - Then print the plan. It names the source, the target store, the substituter, the system profile, the channel, the boot loader, and the root password step.
2. Create a temporary directory in the root and point `TMPDIR` at it.
3. Copy the running system's root `nixos` channel into the root's channels profile, unless the system is a flake or `--no-channel-copy` is given.
4. Build the system with `--store ROOT --extra-substituters "auto?trusted=1"`. Every path the running system's store already holds is copied, not rebuilt.
5. Set `ROOT/nix/var/nix/profiles/system` to the system, as `nix-env --set` does, and create `ROOT/etc/NIXOS`.
6. Install the boot loader. noxi links `ROOT/etc/mtab` to `/proc/mounts`, then runs the script's own snippet through `noxi system enter` with `NIXOS_INSTALL_BOOTLOADER=1`. That snippet runs `switch-to-configuration boot`.
7. Run `passwd` inside the root when standard input is a terminal.

Partitioning and file systems are the caller's responsibility, as with `nixos-install`.

These are the differences from the script:

- noxi does not copy the channel for a flake system. The script copies it anyway, but a flake system does not read it.
- noxi does not resolve a flake to its locked URL with `nix flake metadata` before building. The build locks the reference in the same way.

#### The running system's store as a substituter

`auto?trusted=1` is a local store used as a substituter. noxi-store serves it as CppNix does:

- The store is opened read-write when its state directory is accessible, as CppNix opens `auto`. Otherwise it is opened read-only.
- Its priority is 0, so it is tried before binary caches, and it does not support mass queries.
- Copied paths lose `ultimate` trust.
- Unsigned input-addressed paths need `?trusted=1`.

On this host, `nix-store --store local?root=DIR -r PATH --option substituters 'auto?trusted=1'` copied the same 7 paths, with the same NAR hashes, as the CppNix reference.

A flake `path:` input under `/nix/store` that the target store lacks is read from the host's store, as CppNix's `PathInputScheme` reads it. Before this change, noxi looked for it inside the chroot store.

#### Verification

- Unit tests cover the flags, the configuration search, the permission check, the plan and the channel lookup.
- A non-root host install into a scratch root built nothing and set `system-1-link`:
  - `--flake` with a `path:` Nixpkgs input copied 5 paths from `auto?trusted=1`.
  - `--system` with `--channel` set the system and channels profiles.
- `checks.x86_64-linux.noxios-install` installs from the ISO in a VM ([system.md](system.md#install-test)).

#### Gaps

- Only GRUB on BIOS is tested. UEFI and systemd-boot are not.
- For a configuration like the test's, an offline install needs `--option always-allow-substitutes true`, or the build inputs of every `allowSubstitutes = false` derivation of the system in the image's store. The toplevel, `system-path`, `system-units` and the `/etc` entries are such derivations. This is the same for nixos-install.
- Substitution prints no `copying path ... from 'auto'` line per path, as CppNix does. This holds for every substituter.
- `auto` as a substituter reads the local store directly. For a caller without write access to the state directory, CppNix would use the daemon; noxi opens the database read-only and does not see paths registered since the last checkpoint.

## Not yet qualified

The following are not verified, or not implemented:

- VM coverage is one path. The install test ([system.md](system.md#install-test)) runs `noxi system switch --flake` in an installed noxios VM: it builds the generation, sets the real system profile, runs the real `switch-to-configuration`, and boots the result. The other actions, rollback and the offline tests' fixture activations are not qualified in a VM.
- `CompatBuilder::register_generation` through a real store (`create_generation` with a garbage-collector root) is not exercised by tests. The tests use the plain-link path.
- `test`, `boot`, `switch`, and `rollback` were never run against the real `/nix/var/nix/profiles/system` or `/run/current-system`.
- With a diverted `local?root=` store, the closure path names the logical `/nix/store` location. Activation of such a closure therefore needs `NOXI_ACTIVATION_PROGRAM`.
- There are no remote targets, build hosts, or `--sudo`.
- There is no `--upgrade` or channel update path.
- There is no Home Manager integration, and no specialisations.
- Activation does not run under `systemd-run`.
- The `nixos-version` sanity check is not performed.
- The evaluator prints its own trace above the diagnostic, which repeats only the phase and the configuration.
- Serialization against competing activations, beyond the profile lock held while the generation is created, are not implemented.

## Deploying to another machine

```
noxi system deploy --target-host [USER@]HOST [--flake PATH[#HOST] | --file PATH [--attr ATTR] | --store-path PATH] [--profile PATH] [--confirm-timeout SECONDS] [--activation-timeout SECONDS] [--remote-noxi PATH] [--sudo] [--no-copy] [--ssh-option OPTION]...
```

`deploy` switches a machine reached over SSH, and has it switch back by itself if the change cuts it off. The protocol is [deploy-rs](https://github.com/serokell/deploy-rs)'s magic rollback.

1. The system is built here, as `noxi system build` does, unless `--store-path` names a built one.
2. It is copied with `noxi copy --to ssh-ng://HOST`, together with this `noxi` when it runs from the store. Otherwise `--remote-noxi` names the `noxi` on the target.
3. The target runs `noxi system switch --store-path` in a transient systemd unit, which survives the loss of the connection, and records it in its own snapshot journal.
4. It then waits, 30 seconds by default (`--confirm-timeout`), for the deployer to confirm over a new SSH connection that shares nothing with the earlier ones.
5. If the activation fails, or no confirmation arrives, it runs `noxi system rollback` to the generation that was current before.

The command succeeds only when the new system is confirmed. The connecting user must be root on the target, or have passwordless `sudo` and pass `--sudo`. State is in `/run/noxi-deploy`, which only root can write.

The limits: a target that reboots or loses power while waiting comes back with the new system as its boot default. A profile without a generation is refused, because there would be nothing to return to. The rolled-back generation stays in the profile. One machine is deployed at a time, and nothing orders or coordinates several. Confirmation shows that a new SSH login works, not that services are healthy. Deploying to a real remote machine has not been tried; the tests stand a local script in for `ssh`.
