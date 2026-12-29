# Switching and going back safely

Four things can go wrong around a switch or a rollback that the generation number does not show: the boot partition fills up while kernels are copied, units stay in their old state, the configuration no longer matches the running system, and services have data the older system cannot read. This page describes what `noxi system` checks, records and restores for each.

```
noxi system boot-space [--store-path PATH] [--profile-name NAME | --profile PATH] [--json]
noxi system fallback [list | add GENERATION... | remove GENERATION...] [--profile-name NAME | --profile PATH] [--json]
noxi system recover [--retry | --previous] [--dry-run] [--keep-data | --restore-data] [--profile-name NAME | --profile PATH] [--json] [--events]
noxi system source show [GENERATION | --snapshot ID] [--profile-name NAME | --profile PATH] [--json]
noxi system source restore [GENERATION | --snapshot ID] [--exact] [--dry-run] [--profile-name NAME | --profile PATH] [--json]
noxi system data check [--to GENERATION] [--json]
noxi system data backup [SERVICE...] [--json]
noxi system data list [--json]
noxi system data restore BACKUP [SERVICE...] [--any-version] [--dry-run] [--json]
noxi system data undo [--any-version] [--json]
noxi system data delete BACKUP
```

These flags of the existing commands belong to it:

| Flag | Command | Meaning |
|---|---|---|
| `--ignore-boot-space` | `switch`, `boot` | Install although the estimate says that the files do not fit, or that a chosen fallback leaves the boot menu |
| `--no-data-backup` | `switch`, `test` | Do not make the backups the systems declare |
| `--restore-source` | `noxi system rollback`, `noxi snapshot rollback` | Put back the configuration the generation was built from |
| `--restore-data` | the same, and `recover` | Put back the backup made when the generation was last replaced |
| `--keep-data` | the same, and `recover` | Go on with the data as it is, although the target declares that it cannot read it |
| `--any-version` | `noxi system data restore`, `noxi system data undo` | Put data in place although the running system declares that it cannot read it |

One activation goes on at a time. While one does, `switch`, `test`, `boot`, `rollback`, `noxi snapshot rollback`, `recover --retry`, `recover --previous`, and `data backup`, `restore` and `undo` stop before they change anything, those of an activation with `A0011`. That also holds when the noxi that started it was killed and its program goes on, except after `--no-snapshot`: nothing is recorded then, so a program that outlived its noxi is not noticed.

## Boot partition space

`switch` and `boot` estimate the boot partition after the build and before anything changes: before the profile moves, before services are backed up, and before the activation program runs. `noxi system boot-space` prints the same estimate for the current generation or for `--store-path`, and exits 1 when that system would be refused.

The estimate is read from the system that would be installed, not from the running one:

- The installer named by `bin/switch-to-configuration` is identified. For systemd-boot, the generated builder says where the partitions are, how many generations it lists, and which extra files it copies. For GRUB, its `install-grub-config` says which directories get the kernels, and whether kernels are copied at all.
- For every generation that stays in the menu, the kernel, initrd, device trees, initrd secrets and entries are listed as the installer names them, with their sizes. A file several generations share counts once, and one that is already on the partition does not count. Each specialisation has an entry of its own. An entry that is there and stays is neither space that is needed nor space that is freed.
- The installer's order is followed step by step, because the lowest free space on the way matters and not the final one. NixOS's systemd-boot builder removes stale files first and copies then. GRUB's installer copies first and removes last, so a deleted generation makes no room until GRUB was installed once more.

The file system needs space for itself too: for directories and long names, and on FAT for whatever the installer writes the first time. noxi keeps a `margin` for that, and a system fits only when the lowest free space is not below it. It is 17 blocks and the space of the names when files are added, and 3 blocks when none are. 17 blocks is the most that was measured on FAT. `free_after` and `lowest_free` do not include the margin.

Another installer, such as lanzaboote's, is reported as `unknown` with its name. noxi does not guess for it and does not stop the switch. Whether a generation is in the menu is not known then either, and `in_menu` is null. A partition that is not mounted is a warning. The parts an estimate leaves out are listed as `not_included`.

When the files do not fit, the switch stops with `A0010`:

```text
error[A0010]: /boot is 38.2 MiB short of the space for the new generation: 21.0 MiB are free and 59.2 MiB are copied there, and 9.5 KiB are kept for the file system itself
 |
 = note: `noxi system switch` stopped in the prepare activation phase
 = note: the profile and running system are unchanged
 = help: make room with `nix-env --profile /nix/var/nix/profiles/system --delete-generations 112 113`, then run the command again; --ignore-boot-space goes on anyway
```

The generations in the command are the oldest ones that are enough. The running system, the booted system, the profile's current generation and the chosen fallbacks are never named. A generation also counts as running or booted when one of its specialisations is. If deleting all the others is not enough, the message says so. noxi deletes nothing itself.

When the files fit, but another kernel of the same size would not, there is a warning.

A rollback and `noxi system recover` install the boot loader too. They make the same estimate and only warn, because they are the way out of a broken system.

### Fallback generations

`noxi system fallback add 117` marks a generation as one to keep. It is then never suggested for deletion, and a switch is refused when the configuration's limit of boot entries would drop it from the menu. The closure is recorded with the number, so a number that is used again later is noticed. The mark does not stop other tools: `nix-env --delete-generations` still deletes the generation.

## Units after an activation

Activation is not atomic, and its exit status does not say everything. After `switch`, `test` and `rollback`, noxi waits up to five seconds for units to settle and compares them with what the system wants, using the [service effects](system-commands.md#service-effects) it computed before the activation. It reports a unit that

- `failed`, and had not failed before, or the activation program said that it failed. A unit that systemd starts again and again counts as failed, although it runs most of the times one looks, and so does one that failed and waits for its `RestartSec=`, also after `systemctl reset-failed`,
- is `old`: it should have been restarted and still runs the process it had,
- is `running` although the new system does not have it any more,
- is `stopped` although it ran before or is wanted by the target.

Units that had failed before the switch are listed apart. When the activation program succeeded, these findings are warnings and the switch is still a success. A reload leaves no trace, so units that should have been reloaded are listed as unconfirmed. Without systemd, the report says that units were not checked.

### noxi system recover

Before anything changes, noxi writes to the journal's directory what is about to happen: both systems, the previous generation, the state of every unit and what should happen to it. The units are read before services are stopped for a backup, so one that goes down with them is not taken for one that did not run. A later `noxi system recover` starts from that, also when noxi was killed or the terminal was lost.

Without a flag it reports, and exits 1 when the last activation is not complete. It looks at the units, the running system and the profile each time:

| Status | Meaning |
|---|---|
| `none` | No activation is recorded. It still exits 1 when work on data was interrupted |
| `complete` | It succeeded, its system runs and is selected in the profile, the units are as they should be and none of them is still changing, and no work on data is open. Only this exits 0 |
| `incomplete` | It succeeded, and units are not as they should be |
| `units-changing` | Nothing is wrong so far, and units that belong to the activation are still starting or stopping, so it is not known how it ends. noxi waits for them for up to five seconds. `--retry` repeats nothing then |
| `units-unknown` | It succeeded, and systemd could not be asked how the units are |
| `superseded` | It succeeded, and another system runs or is selected in the profile by now |
| `data-interrupted` | The activation is complete, and [work on the data](#after-an-interruption) of its services is not |
| `data-unknown` | The activation is complete, and `data_error` says why it is not known whether work on data was |
| `failed` | The program failed, or the profile moved and the program was never run. After a failure of units alone it becomes `complete` once they all run. If the program did not say which ones failed, that includes the units that had failed before |
| `interrupted` | It has no end. After a reboot it is `complete` when its system was booted and is selected, and no unit fails that had not failed before |
| `running` | It still runs, perhaps without the noxi that started it. Nothing is changed then |

- `--retry` moves the profile if that had not happened, runs the activation program for the same system again, and then starts, restarts or stops the units that are still wrong. The second part is needed because `switch-to-configuration` compares `/etc/systemd/system` with the new system: after `/etc` has changed it finds nothing to do, although it never got to a unit.
- `--previous` returns to the system before the activation. If the profile had moved, this is a normal rollback with its record and checks. If not, the earlier system is activated again. Units the interrupted activation had stopped are started, although they are the same in both systems. When the earlier generation was deleted, or its number is that of another system by now, nothing is touched and the exit status is 1; `--retry` and `noxi system rollback --to` are left then.
- `--dry-run` prints the commands of either.

Going back this way asks about the [data of services](#before-a-rollback) as a rollback does: `--previous`, and `--retry` of a rollback, stop with `A0012` until `--restore-data` or `--keep-data` decides. If the program then fails without reaching the system, restored data goes back.

Neither runs when the profile was changed by something else since. An activation that needs a reboot (`A0009`) is not retried into one.

A unit that is not to run again keeps an activation incomplete. `systemctl mask --runtime UNIT` says so to systemd, and to noxi.

A rollback with `--restore-source` that was interrupted is reported with what happened to the configuration and where the replaced files are. `--retry` does not touch the configuration again; `noxi system source restore` does.

## The configuration of a generation

A rollback selects a system and leaves the configuration as it is, so the next rebuild builds the later system again. A snapshot names a commit, and that is not the source when the tree had uncommitted changes.

`test`, `boot` and `switch` therefore keep the files of a local configuration in the journal's directory before they evaluate it. In a Git repository these are all files Git does not ignore, with their uncommitted changes and including those that were never added. A file is stored once for all snapshots, and only its owner can read it: a configuration can have secrets. A configuration above 64 MiB or 20,000 files is not kept, and the run says so.

After a rollback, a note says what the generation was built from, how many files differ now, and the command that restores them:

```text
note: generation 118 was built from /etc/nixos as snapshot 0007 recorded it; 2 files there are different now, so the next switch builds another system. `noxi system source restore 118` puts them back and keeps the current versions
```

`noxi system source restore`, and `--restore-source` for both rollbacks, put the files back with the rules of [saving a candidate](system-commands.md#candidates). Every file that is replaced is put aside first, and the message names the directory with those versions. For that reason a file with another hard link or a read-only file is replaced, where `publish` refuses it: the other name of a hard link keeps the old content. The text, the JSON (`notes`) and the message after a rollback name every file that was separated from another hard link or got another owner or group, and `--dry-run` says which ones would be. A mount point, an immutable file, and a file in a directory that you cannot write are refused with `R0006` before anything is written. The commit that is checked out does not change; the files are changed as by an editor. Files the generation did not have stay, and are listed, unless `--exact` is given; then they are put aside with the others. A file Git ignores is never touched. A file that is still there keeps its mode, and one that comes back gets the mode it had.

- `--dry-run` changes nothing, not even in noxi's own state: it works on a copy in a temporary directory. If a publish of a candidate of this configuration was interrupted, it stops with `R0004` and names the command that undoes it, since only then is it known what a restoration would replace.
- A directory that is a link by now is replaced by a real one, the link is put aside, and nothing behind it is changed.
- A recorded file that Git ignores by now is left out and named, and the others are restored. The JSON has it in `ignored`.
- If a recorded file is there and cannot be read, its version cannot be put aside, so the restoration stops with `R0006`, names it and changes nothing.
- If the restoration of a rollback worked and the profile then cannot be switched, the message says which files were replaced and where their versions are.
- If a restoration is killed, the next one, or the next command that changes a candidate of this configuration, undoes it, removes its copy, and names what was put aside.

A snapshot from before this was recorded can be restored when its configuration was a clean Git commit that the repository still has. Otherwise it is refused with `R0006`: a commit with unknown changes on top is not the source. A rollback without `--restore-source` is never stopped by this.

## Data of services

A generation does not include data. noxi cannot know whether an older program reads what a newer one wrote, and does not claim to. It tells apart what a system declares and what it only finds.

### Declarations

A system declares the data of a service in `/etc/noxi/data.d/NAME.json`. In NixOS:

```nix
environment.etc."noxi/data.d/miniflux.json".text = builtins.toJSON {
	version = 1;
	units = [ "miniflux.service" ];
	paths = [ "/var/lib/miniflux" ];
	schema = 98;
	reads = [ 97 98 ];
	backup = "schema-change";
};
environment.etc."noxi/state-version".text = config.system.stateVersion;
```

| Field | Meaning |
|---|---|
| `version` | The version of this format, `1` |
| `units` | All units that use the data. They are stopped while it is copied or replaced, together with the active sockets, timers and paths that would start them. An alias, and a name without `.service`, stand for the unit systemd knows by them. A name systemd does not know, a template, and an empty list are refused, because it is not known then what uses the data |
| `paths` | The directories and files. Several services can declare the same path: it is copied and replaced once, and all their units are stopped. Directories of the system such as `/var/lib`, whole home directories, mount points, links, paths that lead through a link, paths in each other, and an empty list are refused |
| `schema` | The version of the data this system writes, a number or a text. Versions are only compared for equality |
| `reads` | The versions it can read; only `schema` by default |
| `schemaFile` | A file with the version the data really has, which counts more than `schema` |
| `backup` | When a switch backs it up: `never` (the default), `schema-change`, or `always` |

Any other field is an error. A misspelt `backup` would otherwise mean that nothing is backed up, and nothing would say so. A declaration that cannot be used stops a switch with `A0013`, and makes the verdict for its service `unknown`. It also stops restoring the data of any service, and undoing that, because it could be about the same paths. A declaration that names no unit does the same, but the versions it declares still count for the verdict. Only a restoration that was interrupted can still be completed or undone then, with the units that were known when it began.

`/etc/noxi/state-version` is optional. With it, a rollback says when `system.stateVersion` differs.

### Before a rollback

`noxi system data check` and every rollback give a verdict for each service:

- `incompatible`: the target does not declare to read the version the data should have.
- `compatible`: the target declares to read every version the data can have, and looks for it where it is.
- `unknown` is everything else: a target without a declaration, data that another system can have written to since, a `schemaFile` that is missing or cannot be read, other paths in the target, a unit with a state directory whose program has another version there, or a `PG_VERSION` the target's PostgreSQL does not read. The reasons are listed, and whether files were written since the target last ran.

This is also asked when the target runs already. After an older generation was chosen in the boot menu, its services have the data the newer one left, and `noxi system rollback --restore-data` puts back the backup it can read.

#### Which version the data has

A `schemaFile` alone decides, when one is declared. Without it, the version is that of the system that converted the data last, which need not be the running one:

- After each activation noxi writes to `versions.json`, in the directory of the backups, which system runs, since which boot, and through which link. While these are the same, no other system ran.
- When they are not, systems ran without noxi: from the boot menu, after a reboot that followed `noxi system test`, or through another tool. The systemd journal names them, by the command line of each boot and by what `switch-to-configuration` logs, and noxi follows them one after another. The journal counts only when it goes back to what noxi wrote down.
- When the journal does not tell, every generation in the profile can have run. If one of them writes a version that the running system does not make its own, the version is not certain.
- A system makes data its own when it declares to read it, or when it writes a newer version, as every upgrade does. The newer one of two versions is the one that a generation of the profile wrote first at a later time; noxi keeps that order, with the versions of systems it only tried or that were deleted. Data that was put in place under a system with another version counts as possibly not converted until the next activation. An older system that does not declare to read the newer version leaves it as it is, and can have written to it what the newer one does not read. This is so after `--keep-data`, too. The version then rules out systems that do not read it, and is no evidence for one that does.

A backup records the version with the same doubts, and is only used for a system that reads all versions it can have. A newer backup that is left out for this reason is named. Declaring `reads` with the versions a service converts, or a `schemaFile`, removes these doubts.

A backup that cannot be read is named and changes no verdict.

Only `incompatible` stops a rollback, with `A0012` and before anything changes. `--restore-data` or `--keep-data` decides. `unknown` is a warning, because a rollback is often the way out of a broken system. An unattended rollback should pass `--keep-data`.

### Backups

When the declaration of the running or the new system asks for it, `switch` and `test` stop the units, copy the paths, and start the units again, before the profile moves. Units that systemd stops along with them, because of `Requires=` or `BindsTo=`, are started again too. When systemd refuses that because of `StartLimitBurst=`, which counts these starts as well, noxi runs `systemctl reset-failed` and tries once more. The units are down for the copy and for reading the original once; the copy is compared, and the disk waited for, after they run again. If a unit does not stop, is started meanwhile by something other than its own sockets, timers and paths, or the copy fails, the switch stops with `A0013` and the units are started again. Ctrl-C, SIGTERM and a closed terminal end the copy in the same way, and noxi then ends by that signal. If a unit does not start again, the switch stops too, the finished backup is kept, and the unit stays written down until it runs. `--no-data-backup` goes on without. `boot` makes no backup and says so, because the services go on writing until the reboot; `noxi system data backup` makes one by hand. Backups are in `/var/lib/noxi/backups`, readable only by root. They are complete copies on the same machine, for going back, and not a replacement for real backups. noxi removes none by itself; `noxi system data delete` does.

`--restore-data` uses the newest backup whose recorded version the target declares to read, and is refused when there is none. When no single backup has the data of all services, each gets the newest one of its own; services that share a path get theirs from the same backup. Where no versions are declared, only a backup made while the target itself ran is used.

The copy is prepared next to the data while the services run, the units are stopped, and the two change places by renaming. If there is no space for the copy, it is removed and no service was stopped. The data that was there stays beside it as `PATH.noxi-replaced-ID`, and the report names it. If the running system is not the target afterwards, the data goes back, also when the activation program said that it succeeded.

The units stay stopped from then until the activation is over. Ctrl-C, SIGTERM and a closed terminal do not end noxi in between: it waits for the activation program, which gets a Ctrl-C itself, starts the units, says so, and then ends by that signal. If something else started a service before the new system was there, or wrote to its data, noxi says that the data may not be that of the backup any more, names the command that puts it back again, and restarts the unit.

`noxi system data undo` reverses a finished restoration, and keeps what was written since as `PATH.noxi-undone-ID`, which it names. When that name is taken, a number follows it. It and `noxi system data restore` put data under the system that runs, so they ask the same question as a rollback: they stop with `A0012` when that system declares that it cannot read the data, unless `--any-version` is given.

These rules hold for all of this:

- What was at a declared path is never deleted or overwritten, only renamed. noxi deletes its own copy of a backup alone, and one that a service could use only when it still has the content of the backup and the backup is still there.
- While units are stopped, noxi only renames. Everything that needs space is written before, so a full disk changes nothing or stops nothing half way.
- Units that ran are started again when the data is whole. If it is not, the message names them and the commands that go on.
- If the data that was replaced was removed by hand, `undo` says so and changes nothing.

### After an interruption

The names of the units are on disk before they are stopped, and each step of a restoration is journalled. When noxi was killed, `noxi system recover` names what is unfinished and exits 1, also after a reboot and when no activation is recorded.

- After a backup, `--retry` starts the units that were left stopped, with those that went down with them, and removes the incomplete copy. So does the next backup. A unit that does not run after that stays named, and `recover` exits 1.
- After a restoration, `--retry` goes on when the system it was for is the one that is completed or runs, and otherwise puts the data back. `--previous` and `noxi system data undo` always put it back. The units are stopped again before anything is replaced, because a reboot has started them. Data that a service made meanwhile, where it found none, is put aside and named. When the data had not been touched yet, putting it back only removes the copy, and stops nothing. Backups, other restorations and `delete` wait until this is done.

Only one noxi at a time works on data.

Data that no system declares is read for its times and its `PG_VERSION`. It is never copied, moved or changed.

## JSON

The [report of a rebuild](system-commands.md#json-output) has these fields, null when they do not apply:

| Field | Content |
|---|---|
| `boot_space` | `status` (`fits`, `short`, `unknown`), `loader`, `reason`, `partitions` (sizes in bytes, with `lowest_free` below `margin` when it does not fit), `generations` (with `in_menu`, `kept_because`, `own_size`), `remedy`, `fallbacks_lost`, `warnings`, `not_included` |
| `services` | `status` (`as-wanted`, `differ`, `unknown` with a `reason`), `problems` (`unit`, `fault`), `failed_before`, `changing` for units that had not settled, and `reload_unconfirmed` for units whose reload cannot be told from outside |
| `data_backup` | The backup made before the switch |
| `data` | Rollbacks: `services` (`service`, `verdict`, `declared`, `reasons`), the `backup` that fits, all `backups` when it takes more than one, `backups_unusable`, and `restored` |
| `generation_source` | Rollbacks: `found` with its `changes`, or `unknown` with the reason, and `restored` with the `kept` versions |

`noxi system recover --json` prints `status`, `action`, `from`, `to`, `running`, `boot`, `services`, `source` (what an interrupted rollback did to the configuration), `data` (what was `interrupted`: `backup`, `restore` or `undo`, with the units it left `stopped`, and why some are `broken`), the `commands` it ran or would run, `snapshot` and `error`.

## Files and variables

The journal's directory has `activation.json` (the last activation), `activation.lock` (held by the noxi that activates), `fallbacks.json`, and `sources/`. The directory of the backups has `stopped.json` (units to start again), `restore.json` (the last restoration), `restore.undo.json` (the same for the way back, while one goes on), and `versions.json`. Everything here follows the [diversions](system-commands.md#privilege-and-diversion) of the other commands, and these:

| Variable | Overrides |
|---|---|
| `NOXI_BOOTED_SYSTEM` | The link to the booted system, `/run/booted-system` by default |
| `NOXI_BACKUP_DIR` | The directory of backups |
| `NOXI_JOURNALCTL` | The program that is asked which systems ran, `journalctl` by default. Without it, the journal is only asked about `/run/current-system` |
| `NOXI_DATA_ROOT` | A directory that stands for `/` in declared paths and state directories |

## Verification

The tests are in `crates/noxi-cli/tests` and run the real `noxi` on a pretend machine, with stand-ins for the activation program and `systemctl`. The stand-in for `systemctl` knows aliases, units that depend on others, unknown names, units that fail to start, do not stop, or are started again and again:

- `system_boot.rs`: systems with systemd-boot and GRUB files on a small tmpfs in a user namespace. A switch that does not fit is refused before the profile moves, and the same switch with `--ignore-boot-space` runs out of space for real. An ignored test, `the_estimate_is_what_the_builder_of_nixpkgs_does`, runs the systemd-boot builder of `NOXI_NIXPKGS` itself, with stand-ins only for `bootctl` and `nix-env`, and with specialisations: the free space afterwards is the estimated one, the installation succeeds in exactly the space the estimate asks for, and it fails with one block less.
- `system_recover.rs`: activations that forget a unit, fail, fail again after a repair, and are killed, with retry and return, a second activation beside the first, and a way back that is gone.
- `system_source.rs`: uncommitted changes in a Git flake through each way of restoring, `--exact`, noxi killed after the configuration was replaced, directories that are links by now, a dry run after an interrupted publish, and a rollback whose profile cannot be switched.
- `system_data_sequences.rs`: random sequences of writes, backups, restorations, undoing, switches, rollbacks, reboots into any generation, and noxi killed or without space at any system call, compared with a model of what the services wrote. After each step nothing that was written may be missing, what noxi says is in place has to be there, and no unit may be down without a word. `NOXI_TEST_SEED` repeats one.
- `system_data.rs`: backups, refusals, names of units, broken backups, the version of data that was kept, the choice of a backup, restoration, a rollback that fails, a full disk, signals and kills during a backup and a restoration, services that do not start again, and evidence about undeclared services.

## Limits

- The margin for a file system's own use is a measured number and not a calculation. A file system that needs more than it, such as a full Btrfs, can still run out of space.
- The sizes of initrd secrets are not known before they are appended. The EFI program of GRUB on a partition of its own is not counted.
- `noxi snapshot rollback` does not read which units its program names. When that program fails because of units, `recover` waits for every failed unit, also one that had failed before.
- A backup of data without declared versions fits only the system that made it.
- Which systems ran without noxi is only known from the systemd journal, back to its oldest entry, and from the generations that are still in the profile. A system of another tool that was only tried, and that neither has, is not noticed.
- If something starts a service after its data was replaced, and the activation program stops it again before its own system is there, that shows only in the times of the files.
- After an interruption, a reboot starts services with whatever is in place, also when only some of several paths had been replaced. `noxi system recover` names it.
- `noxi system data restore` and `undo` know the last restoration only. The data an earlier one put aside stays where it was named.
- Units are compared by their systemd state. A service that runs and does not work is not noticed. User units are not looked at.
- Kept configurations and backups are not pruned.
- The Settings app does not show these reports yet.
