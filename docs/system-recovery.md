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
noxi system data restore BACKUP [SERVICE...] [--dry-run] [--json]
noxi system data undo [--json]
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

## Boot partition space

`switch` and `boot` estimate the boot partition after the build and before anything changes: before the profile moves, before services are backed up, and before the activation program runs. `noxi system boot-space` prints the same estimate for the current generation or for `--store-path`, and exits 1 when that system would be refused.

The estimate is read from the system that would be installed, not from the running one:

- The installer named by `bin/switch-to-configuration` is identified. For systemd-boot, the generated builder says where the partitions are, how many generations it lists, and which extra files it copies. For GRUB, its `install-grub-config` says which directories get the kernels, and whether kernels are copied at all.
- For every generation that stays in the menu, the kernel, initrd, device trees, initrd secrets and entries are listed as the installer names them, with their sizes. A file several generations share counts once, and one that is already on the partition does not count.
- The installer's order is followed step by step, because the lowest free space on the way matters and not the final one. NixOS's systemd-boot builder removes stale files first and copies then. GRUB's installer copies first and removes last, so a deleted generation makes no room until GRUB was installed once more.

Another installer, such as lanzaboote's, is reported as `unknown` with its name. noxi does not guess for it and does not stop the switch. A partition that is not mounted is a warning. The parts an estimate leaves out are listed as `not_included`.

When the files do not fit, the switch stops with `A0010`:

```text
error[A0010]: /boot is 38.2 MiB short of the space for the new generation: 21.0 MiB are free and 59.2 MiB are copied there
 |
 = note: `noxi system switch` stopped in the prepare activation phase
 = note: the profile and running system are unchanged
 = help: make room with `nix-env --profile /nix/var/nix/profiles/system --delete-generations 112 113`, then run the command again; --ignore-boot-space goes on anyway
```

The generations in the command are the oldest ones that are enough. The running system, the booted system, the profile's current generation and the chosen fallbacks are never named. If deleting all the others is not enough, the message says so. noxi deletes nothing itself.

When the files fit, but another kernel of the same size would not, there is a warning.

A rollback and `noxi system recover` install the boot loader too. They make the same estimate and only warn, because they are the way out of a broken system.

### Fallback generations

`noxi system fallback add 117` marks a generation as one to keep. It is then never suggested for deletion, and a switch is refused when the configuration's limit of boot entries would drop it from the menu. The closure is recorded with the number, so a number that is used again later is noticed. The mark does not stop other tools: `nix-env --delete-generations` still deletes the generation.

## Units after an activation

Activation is not atomic, and its exit status does not say everything. After `switch`, `test` and `rollback`, noxi waits up to five seconds for units to settle and compares them with what the system wants, using the [service effects](system-commands.md#service-effects) it computed before the activation. It reports a unit that

- `failed`, and had not failed before,
- is `old`: it should have been restarted and still runs the process it had,
- is `running` although the new system does not have it any more,
- is `stopped` although it ran before or is wanted by the target.

Units that had failed before the switch are listed apart. When the activation program succeeded, these findings are warnings and the switch is still a success. A reload leaves no trace, so units that should have been reloaded are listed as unconfirmed. Without systemd, the report says that units were not checked.

### noxi system recover

Before the profile moves, noxi writes to the journal's directory what is about to happen: both systems, the previous generation, the state of every unit and what should happen to it. A later `noxi system recover` starts from that, also when noxi was killed or the terminal was lost.

Without a flag it reports, and exits 1 when the last activation is not complete:

| Status | Meaning |
|---|---|
| `none` | No activation is recorded. It still exits 1 when work on data was interrupted |
| `complete` | It succeeded, and the units are as they should be |
| `incomplete` | It succeeded, and units are not as they should be |
| `data-interrupted` | The activation is complete, and [work on the data](#after-an-interruption) of its services is not |
| `data-unknown` | The activation is complete, and `data_error` says why it is not known whether work on data was |
| `failed` | The program failed |
| `interrupted` | It has no end |
| `running` | It still runs, perhaps without the noxi that started it. Nothing is changed then |

- `--retry` moves the profile if that had not happened, runs the activation program for the same system again, and then starts, restarts or stops the units that are still wrong. The second part is needed because `switch-to-configuration` compares `/etc/systemd/system` with the new system: after `/etc` has changed it finds nothing to do, although it never got to a unit.
- `--previous` returns to the system before the activation. If the profile had moved, this is a normal rollback with its record and checks. If not, the earlier system is activated again. Units the interrupted activation had stopped are started, although they are the same in both systems.
- `--dry-run` prints the commands of either.

Going back this way asks about the [data of services](#before-a-rollback) as a rollback does: `--previous`, and `--retry` of a rollback, stop with `A0012` until `--restore-data` or `--keep-data` decides. If the program then fails without reaching the system, restored data goes back.

Neither runs when the profile was changed by something else since. An activation that needs a reboot (`A0009`) is not retried into one.

## The configuration of a generation

A rollback selects a system and leaves the configuration as it is, so the next rebuild builds the later system again. A snapshot names a commit, and that is not the source when the tree had uncommitted changes.

`test`, `boot` and `switch` therefore keep the files of a local configuration in the journal's directory before they evaluate it. In a Git repository these are all files Git does not ignore, with their uncommitted changes and including those that were never added. A file is stored once for all snapshots, and only its owner can read it: a configuration can have secrets. A configuration above 64 MiB or 20,000 files is not kept, and the run says so.

After a rollback, a note says what the generation was built from, how many files differ now, and the command that restores them:

```text
note: generation 118 was built from /etc/nixos as snapshot 0007 recorded it; 2 files there are different now, so the next switch builds another system. `noxi system source restore 118` puts them back and keeps the current versions
```

`noxi system source restore`, and `--restore-source` for both rollbacks, put the files back with the rules of [saving a candidate](system-commands.md#candidates). Every file that is replaced is put aside first, and the message names the directory with those versions. The commit that is checked out does not change; the files are changed as by an editor. Files the generation did not have stay, and are listed, unless `--exact` is given; then they are put aside with the others. A file Git ignores is never touched. A file that is still there keeps its mode, and one that comes back gets the mode it had.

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
| `units` | All units that use the data. They are stopped while it is copied or replaced |
| `paths` | The directories and files. Directories of the system such as `/var/lib`, mount points, links, and paths in each other are refused |
| `schema` | The version of the data this system writes, a number or a text. Versions are only compared for equality |
| `reads` | The versions it can read; only `schema` by default |
| `schemaFile` | A file with the version the data really has, which counts more than `schema` |
| `backup` | When a switch backs it up: `never` (the default), `schema-change`, or `always` |

`/etc/noxi/state-version` is optional. With it, a rollback says when `system.stateVersion` differs.

### Before a rollback

`noxi system data check` and every rollback give a verdict for each service:

- `compatible` or `incompatible` come only from declarations.
- `unknown` is everything else: a target without a declaration, a unit with a state directory whose program has another version there, or a `PG_VERSION` the target's PostgreSQL does not read. The reasons are listed, and whether files were written since the target last ran.

Only `incompatible` stops a rollback, with `A0012` and before anything changes. `--restore-data` or `--keep-data` decides. `unknown` is a warning, because a rollback is often the way out of a broken system. An unattended rollback should pass `--keep-data`.

### Backups

When the declaration of the running or the new system asks for it, `switch` and `test` stop the units, copy the paths, compare the copy with the original, and start the units again, before the profile moves. If a unit does not stop, starts meanwhile, or the copy fails, the switch stops with `A0013` and the units are started again. `--no-data-backup` goes on without. `boot` makes no backup and says so, because the services go on writing until the reboot; `noxi system data backup` makes one by hand. Backups are in `/var/lib/noxi/backups`, readable only by root. They are complete copies on the same machine, for going back, and not a replacement for real backups. noxi removes none by itself; `noxi system data delete` does.

`--restore-data` uses the newest backup that was made while the target ran. The units are stopped, the copy is prepared next to the data, and the two change places by renaming. The data that was there stays beside it as `PATH.noxi-replaced-ID`, and the report names it. If the rollback fails before the target runs, the data goes back.

`noxi system data undo` reverses a finished restoration, and keeps what was written since as `PATH.noxi-undone-ID`.

### After an interruption

The names of the units are on disk before they are stopped, and each step of a restoration is journalled. When noxi was killed, `noxi system recover` names what is unfinished and exits 1, also after a reboot and when no activation is recorded.

- After a backup, `--retry` starts the units that were left stopped and removes the incomplete copy. So does the next backup.
- After a restoration, `--retry` goes on when the system it was for is the one that is completed or runs, and otherwise puts the data back. `--previous` and `noxi system data undo` always put it back. The units are stopped again before anything is replaced, because a reboot has started them. Backups, other restorations and `delete` wait until this is done.

Only one noxi at a time works on data.

Data that no system declares is read for its times and its `PG_VERSION`. It is never copied, moved or changed.

## JSON

The [report of a rebuild](system-commands.md#json-output) has these fields, null when they do not apply:

| Field | Content |
|---|---|
| `boot_space` | `status` (`fits`, `short`, `unknown`), `loader`, `reason`, `partitions` (sizes in bytes, with `lowest_free` below zero when it does not fit), `generations` (with `in_menu`, `kept_because`, `own_size`), `remedy`, `fallbacks_lost`, `warnings`, `not_included` |
| `services` | `status` (`as-wanted`, `differ`, `unknown` with a `reason`), `problems` (`unit`, `fault`), `failed_before`, `changing` for units that had not settled, and `reload_unconfirmed` for units whose reload cannot be told from outside |
| `data_backup` | The backup made before the switch |
| `data` | Rollbacks: `services` (`service`, `verdict`, `declared`, `reasons`), the `backup` that fits, and `restored` |
| `generation_source` | Rollbacks: `found` with its `changes`, or `unknown` with the reason, and `restored` with the `kept` versions |

`noxi system recover --json` prints `status`, `action`, `from`, `to`, `running`, `boot`, `services`, `data` (what was `interrupted`: `backup`, `restore` or `undo`, with the units it left `stopped`), the `commands` it ran or would run, `snapshot` and `error`.

## Files and variables

The journal's directory has `activation.json` (the last activation), `fallbacks.json`, and `sources/`. Everything here follows the [diversions](system-commands.md#privilege-and-diversion) of the other commands, and these:

| Variable | Overrides |
|---|---|
| `NOXI_BOOTED_SYSTEM` | The link to the booted system, `/run/booted-system` by default |
| `NOXI_BACKUP_DIR` | The directory of backups |
| `NOXI_DATA_ROOT` | A directory that stands for `/` in declared paths and state directories |

## Verification

The tests are in `crates/noxi-cli/tests` and run the real `noxi` on a pretend machine, with stand-ins for the activation program and `systemctl`:

- `system_boot.rs`: systems with systemd-boot and GRUB files on a small tmpfs in a user namespace. A switch that does not fit is refused before the profile moves, and the same switch with `--ignore-boot-space` runs out of space for real. An ignored test, `the_estimate_is_what_the_builder_of_nixpkgs_does`, runs the systemd-boot builder of `NOXI_NIXPKGS` itself, with stand-ins only for `bootctl` and `nix-env`: the free space afterwards is the estimated one, the installation succeeds in exactly the space the estimate asks for, and it fails with one block less.
- `system_recover.rs`: activations that forget a unit, fail, and are killed, with retry and return.
- `system_source.rs`: uncommitted changes in a Git flake through each way of restoring, and `--exact`.
- `system_data.rs`: backups, refusals, restoration, a rollback that fails, noxi killed during a backup, during the copy of a restoration and after the profile moved, and evidence about undeclared services.

## Limits

- The systemd-boot estimate was compared with the real builder on tmpfs, not on FAT and not in a VM. The GRUB rules follow `install-grub.pl` and were not run against it. A file system's own overhead, such as directories, is not counted, nor are the entry files of specialisations.
- The sizes of initrd secrets are not known before they are appended.
- Units are compared by their systemd state. A service that runs and does not work is not noticed. User units are not looked at.
- Kept configurations and backups are not pruned.
- The Settings app does not show these reports yet.
