# noxios Settings

Settings is the system application for package management and declarative NixOS options. The built-in interfaces share package search, flake browsing, managed modules, configuration review, activation, and recovery state. The CLI runs in scripts and ordinary consoles. The TUI needs a terminal and works over SSH. The GPUI desktop application opens in a graphical session.

| Where | Entry point |
|---|---|
| Console or script | `noxi settings --help` |
| Interactive terminal | `noxi settings tui` |
| Graphical desktop | **noxios Settings** in the application menu, or `noxi settings gui` |

Build the console image with `nix build .#noxios-iso`. Build the graphical image with `nix build .#noxios-iso-graphical`. The graphical image starts Xfce and includes the same terminal tools. Systems installed from a generated noxios flake import the Settings module. It brings in the CLI and TUI by default and installs the desktop app when X11 is enabled or a desktop session is registered. Set `noxios.settings.graphical = true;` for a compositor started independently of those options. See [system lifecycle](system.md#noxios-installer-image).

## Configuration and privileges

Settings defaults to `/etc/nixos` and selects the running system's configured hostname. The live administrator owns the live image's ephemeral configuration directory. For an installed system, use an administrator-writable checkout through **Configuration directory** in Settings or the `NOXIOS_SETTINGS_CONFIG_DIR` environment variable. With a root-owned `/etc/nixos`, run configuration mutations from an elevated terminal. The desktop app runs as your user. It requests sudo when switching a system configuration or changing a system profile.

Set the target before managing packages. System is the default. Home Manager is available for systems with a Home Manager configuration. Preferences and queued work are stored per user under `$XDG_CONFIG_HOME/noxios-settings`, which defaults to `~/.config/noxios-settings`. Managed packages and options are written into the selected configuration's existing files, such as `configuration.nix`. The one generated module is `noxios-settings-system-overrides.nix` or `noxios-settings-home-overrides.nix`, which holds package pins and priorities set by rebuild recovery.

```console
noxi settings search ripgrep
noxi settings install ripgrep --dry-run
noxi settings list
```

The live images pin a store path so that package search can use the bundled source. The packaged commands point evaluation, search, flake locking, and profile operations at noxi's Nix-compatible binaries. System activation calls `noxi system switch`. The build view streams plain diagnostics. Usage counts and diagnostics have their switches under Privacy (desktop) and Telemetry (terminal UI); see [telemetry.md](telemetry.md).

## Packages

Search and every question below answer from the nixpkgs that the configuration's `flake.lock` pins, and each answer names its revision and platform. Settings never switches to a channel on its own: without a usable lock, search stops with the reason. A configuration without `flake.nix` answers from `<nixpkgs>` on `NIX_PATH` instead, names the revision from its `.git-revision` file when it has one, and stops with the reason when `<nixpkgs>` is not set. It is recognised by its contents, so a channel that was patched or updated in place gets a new catalog. A session that is open notices this before it installs. A Git checkout is read without its `.git` directory. Choose a channel with `--channel`, `ctrl-n` in the TUI, or the source buttons on the desktop's nixpkgs page. `--system` asks about another platform.

```console
noxi settings search ripgrep --timings
noxi settings info ripgrep
noxi settings provides --update dig
noxi settings why rg
noxi settings versions ripgrep --history
noxi settings pin ripgrep --revision 43cfbab572cc --target home-manager
noxi settings unpin ripgrep --target home-manager
noxi settings apps add ripgrep
```

The first search on a revision evaluates the whole package set and stores a catalog for that revision and platform. Later searches read the catalog. On one x86_64-linux machine, for 113,453 packages, three first loads took 30.2 to 37.6 seconds and three cached loads 0.22 to 0.28 seconds; matching a query took 0.05 to 0.06 seconds. `--timings` prints these numbers for your machine.

Installing writes `pkgs.NAME`, which builds the version in the nixpkgs your configuration uses. When the search answered from other packages than those, install refuses on the command line, in the TUI and on the desktop. It says which version the configuration would build instead, that the package is missing or unusable there, or why that is not known. A channel at the revision of your lock has the same packages and is not refused. When the shown version comes from a GitHub revision, the refusal offers the pin check that installs exactly that version, for the same target.

Several questions add to the Nix store through the daemon, although nothing is installed: the first search of a revision fetches that nixpkgs and evaluates its package list, `info` writes the derivation files of the package it evaluates, `versions` fetches each channel it reads, `pin` fetches the revision it checks, `provides --update` downloads an index of about 42 MB without a garbage collector root, and `apps` builds applications, which their profile keeps. Each command says so in its `--help`. Garbage collection may remove what has no root.

In the TUI, `ctrl-p` on the nixpkgs and Installed tabs opens these questions for the selected package. On the desktop, use **Details** on a row or `ctrl-p`. Both show the same report as the command line, with buttons for the next steps. Commands accept `--json`.

Without Settings, `noxi package search REGEX...` searches the nixpkgs locked by the nearest `flake.lock`. It takes the same regular expressions as `nix search`: extended ones that ignore ASCII case, so `c++` is an error and `c\+\+` finds it. `--flake`, `--input`, and `--system` choose another lock, input, or platform. It prints the revision, the platform, and the input it searched before and after the results, and fails when there is no lock. It never writes a `flake.lock`, also not into a path input chosen with `--input`. The package list of a locked revision is cached in `~/.cache/noxi/package-search` (or under `XDG_CACHE_HOME`), so only the first search of a revision evaluates nixpkgs. The eight most recently used lists are kept, and `--refresh` evaluates again. References without a fixed revision or hash, and inputs whose own `flake.lock` does not fix all of their inputs, are evaluated each time. A Git tree that was locked with uncommitted changes and has changed since is an error, because the locked contents no longer exist. `noxi search` keeps the behavior of `nix search` and answers from the reference it is given.

### Availability and maintenance

`noxi settings info PACKAGE` reports what nixpkgs records: a missing attribute, a removal or another refusal in nixpkgs' own words, a deprecated alias, a broken or insecure mark, an unfree license, an unsupported platform, recorded problems, and declared maintainers. "No declared maintainer" describes nixpkgs, not the upstream project, whose activity is not checked. Alternatives are listed only after Settings has evaluated them, and each says why it is suggested. One that nixpkgs itself warns about, or that is only an old name, is not. The command exits with 1 when the package is not usable as it is. A warning belongs to the package when reading the package itself prints it, before its dependencies are evaluated. Every other warning, such as one about a renamed dependency, is listed under "Other warnings printed while evaluating it" and suggests no alternative.

### Which package provides a command

`noxi settings provides COMMAND` names the package and the output that contains `bin/COMMAND`. It uses the index that NixOS channel releases ship, so `--update` downloads the release made from your locked revision (about 42 MB) and keeps the index. Many nixpkgs commits never became a release. In that case the command says so; `--update --from nixos-unstable` accepts the index of the newest release instead, and every answer then says that the revisions differ.

Each candidate is checked against the files of the exact output at your revision, from the local store or the configured binary caches. A candidate whose files cannot be read, or that nixpkgs refuses to evaluate, is shown as not confirmed. A dangling link or a file that is not executable does not count. The report is titled "Packages that provide COMMAND" only when a candidate is confirmed, and lists confirmed candidates first, then open ones, then those missing from your nixpkgs or whose files lack the command. When `bin` is itself a link to another directory, the files are not checked and the candidate stays open. The index covers executables in `bin` of packages that Hydra built for the platform. It does not cover libraries, other files, unfree packages, or packages of your own.

### Why a package is installed

`noxi settings why NAME` takes a package or a command. It lists every copy on `PATH` in order, reading an empty entry as the current directory and a relative entry from it as the shell does, and marks the one that runs, then each profile that holds the package: the system, NixOS user packages, Home Manager, `nix profile`, `nix-env`, the default profile, the Settings profiles, and user and machine applications. For a copy that nixpkgs wrapped, it also names the program that the wrapper starts. A shell script counts as such a wrapper only when its last line, and no other, is an `exec` that passes on the arguments. The setuid and capability wrappers of NixOS in `/run/wrappers/bin` can only be read by root, so their program is taken from the unit of the running system that installs them; when that does not fit the wrapper, the report says that what it starts could not be determined. An application is found by the attribute it was added as, by its package name, and by its commands, and only the application that supplied the package is named for removal. When a profile holds several packages of the same name, the report says which one has the command. In a project with a `devenv.nix`, the packages its list names are declarations too. When the list has expressions, is computed, or does not name the package and nothing else has it, Settings evaluates the environment of the project with `noxi env show` and says what is there; if that fails, the file is listed as not checked. In your own configuration, the packages are found in lists that are written out, in the main files and in the files that these import with a plain path: `pkgs.NAME`, also in parentheses or behind `with pkgs;`, `pkgs.NAME.override` and `overrideAttrs`, `inherit (pkgs) NAME`, and a list that a `let` of the same file names. Everything else, such as a list that a function computes, a script or an override that uses other packages, an import with a computed path, or a module that comes from an input, is listed as not fully read, first the entries that contain the name. The answer is then "part of your configuration could not be read" instead of "your configuration does not name it", in the JSON `incomplete`. It names the declaration that asks for the package, how to remove it, and older generations that still hold it. `--evaluate` also evaluates the package lists of the target configuration, which finds packages that modules add and those in a list that could not be read. It settles only what is known to be in that configuration: its main file, what the flake gives to that output, and what these import. The other target, another host, and what a flake puts together in another way stay listed as not fully read. When that evaluation fails, the answer stays incomplete. A package can have another name than its command, such as `dnsutils` for `dig`, and `noxi settings provides` names it. The report ends with what it could not check, such as shell aliases, the `PATH` of other sessions, and an overrides module that cannot be read, was edited by hand, or is imported by nothing. `list`, `pins`, `install`, `status`, `doctor`, and the Installed list of the TUI and the desktop report such a module too. The pins of an edited module are read from its code, which is what gets built, not from the data line that Settings wrote. The pins of a module that nothing imports have no effect. No list has them, and `install` does not call such a package managed; the commands above name them, with the import that is missing. `unpin` and `remove` still take them out of the module.

### Other versions of a package

`noxi settings versions PACKAGE` lists versions with the nixpkgs revision that supplies each: the lock and other nixpkgs inputs in it, any channel named with `--from`, and with `--history` the commits that changed the package, read from GitHub. Versions from commit messages are marked as not evaluated.

`noxi settings pin PACKAGE --revision COMMIT` (or `--from CHANNEL`) evaluates that version for this platform before writing anything. A package that is missing, broken, unavailable for the platform, or refused by your nixpkgs settings is not pinned. The check uses the nixpkgs settings (`config`, such as `allowUnfree`) of the evaluated configuration. Home Manager is evaluated as `homeConfigurations.USER` or, when the flake has no such output, `homeConfigurations."USER@HOST"`, which is also what Settings then switches to. When the configuration cannot be evaluated, the check falls back to the default settings of nixpkgs, says why, and warns that your overlays and settings were not applied. Missing binary caches and recorded problems are warnings. The pin goes into the generated overrides module, and a package that was already listed moves there instead of being installed twice. `unpin` moves it back, and `pins` lists all pins. A pin change edits the overrides module and the package list as one change: when one of them cannot be written, both stay as they were, and the main file has to import the module before a pin is added. Settings refuses to change an overrides module that was edited by hand, shows the edit, and names every pin in the file; move the edit to another module and keep the file, because your configuration imports it. New whitespace, as from a formatter, is no edit. A module whose data line is damaged is read from its Nix code when that is intact. Removing a package follows the same rule when the module pins or prioritises it, and other packages can still be removed. While the module cannot be read back, no managed package can be removed, because the module might still install it, and a package that only the module pins is reported as not managed. A pin is part of the configuration, so it takes effect with a rebuild, also when quick install is on.

### User, machine and project applications

`noxi settings apps` manages applications for your user alone, or with `--machine` for every user of the machine, without evaluating or switching a NixOS or Home Manager configuration. `--project` works on the package list of a project's `devenv.nix`. See [scoped application builds](scoped-application-builds.md).

## Writing files

Settings replaces a file in one step: the new text goes to a temporary file in the same directory, is written to the disk, and takes the name of the old file. A full disk, a crash, or a kill leaves either the old text or the new one, never part of one. A symbolic link keeps pointing at its file, and the file keeps its owner, mode, and access lists, as far as you can give them to a new file. These rules hold for a file that is written directly and for one that a [staged change](#staged-changes) saves.

A file for which that is not possible is refused and stays as it is: one that you cannot write, that is in the Nix store or on a read-only file system, that is not a regular file, that has another hard link, that is a mount point (as impermanence makes them), that is immutable or append-only, or whose directory you cannot write to. The message says which it is and what to do. A staged change is refused for such a file before anything is built, and an update before the lock file is touched.

A file of another user that you may write, for example `configuration.nix` of `root:wheel` with mode `664`, is changed. Only root can keep another user as the owner, so the new file is yours; it keeps its group, mode, and access lists, and its earlier owner can do with it what the group and everybody else can. A file with a group that you are not in is changed all the same, since you own it: the new file gets your group. Its group and everybody else can then do only what both of them could do before. `chgrp` gives it another group. Settings names every file that got another owner or group: the CLI prints it, and the GUI on the Build page and the TUI on the Building tab show it until something else is changed. If Git refuses the repository because it belongs to another user, the change is still made and recorded; `noxi settings commit` then reports what Git says, and a user that Git accepts can commit it. A new file, such as the first pin, cannot be added to that repository; Settings names it, since commands that read the configuration through Git do not see it.

A configuration directory that is a link, such as `/etc/nixos`, is resolved once: the files where it leads are changed, flake references name that directory, and Settings says so when it begins.

A configuration file with Windows line endings (CRLF) is written back with Unix ones, also inside of strings. The `devenv.nix` of a project with them is refused.

An edit that somebody saves while Settings changes a file is never lost. Settings compares the file with the text that the change was made from, exchanges the two files in one step, and looks at what came out. When that is an edit, it goes back in its place, the change is refused with "changed while this change was made", and running the command again starts from the edit. The same holds when files are put back after a failure, and when a file is removed. An edit that a killed command held is put back by the next change in that directory, or, when the file has another edit by then, kept beside it as `FILE.noxios-settings-edit`, which is named. Three things cannot be covered: a program that keeps the file open and writes into it later; the last moment before the rename on a file system without `renameat2` exchange, where the file is only compared right before; and edits made while a program that Settings runs, such as `nix flake update` or `nix run .#write-flake`, writes the same file.

Before a change to several files, a copy of each is made beside it, so a full disk stops the change before it starts. When a later file fails, the earlier ones are put back from their copies. If one cannot be put back, the message names the copy that has its old text, usually `FILE.noxios-settings-before`, and later changes leave it alone. A file that was edited after Settings changed it is not put back: it keeps the edit, and its old text is in that copy. A kill between two files leaves the first one changed; a pin is written so that the package is then listed twice rather than not at all, and running the command again finishes the change. `migrate` moves a package within one file in one write, and between two files adds it to the new place first.

## Applying changes

Apply builds a change in a staged copy and saves it only when that succeeds: see [staged changes](#staged-changes). Before switching a flake configuration, Settings dry-runs its build, so an evaluation error stops the switch before anything is built or activated. It also warns when the store has less than 2 GiB free or when no binary cache has a managed package. A flake update changes the lock file in the staged copy, so a lock with which the configuration does not build is never saved. Turn the dry run and the update check off with `noxi settings config set preflight-eval false`.

A failed or cancelled build leaves the edited copy pending. When Settings recognizes the failure, it offers recovery actions. These can allow a refused package, replace a removed one, or rebuild without a package. They can also pin a package to the last nixpkgs revision that built it, give one package priority in a file collision, retry, collect garbage, undo the failed batch, or bisect a batch to find the package that breaks it. Use **Recovery options** in the desktop status bar, the numbered actions on the TUI Building tab, or `noxi settings resume --recovery`. Pins and priorities are written to a generated `noxios-settings-system-overrides.nix` or `noxios-settings-home-overrides.nix` module.

Managed packages, flake outputs, and package options stay in the configuration files where they already live. Edits to a conventional module group related options into nested sets. Generated Nix code follows the indent style, width, and blank-line limit chosen in Settings (`nix-indent` and `nix-indent-width` in `noxi settings config`). Startup migrates older generated modules only after the old and new configurations evaluate to the same packages, options, and build derivations.

Quick install is experimental and off by default. Enable it under Settings > Experimental or with `noxi settings config set quick-install true`. When enabled, a nixpkgs or flake package change is written to the configuration and applied to your own profile with `nix profile` instead of a rebuild. **Sync system**, `s` on the TUI Building tab, or `noxi settings sync` rebuilds the waiting targets later and removes the temporary profile entries.

## Staged changes

A change to a system or Home Manager configuration is made in a staged copy, a [candidate](system-commands.md#candidates) of `noxi system candidate`. The CLI, TUI and GUI use the same operation:

1. The configuration is copied, and the edits, lock updates and overrides are made in the copy.
2. The copy is evaluated and built. Its comparison with the running system is shown as the step **Changes**: inputs, expected work, packages, services and disk space.
3. The files are saved, if nobody edited them since. The saved configuration is evaluated again and has to give the derivation that was built.
4. The build is activated with `noxi system switch --store-path --expect-derivation`, so nothing is built a second time and the configuration has to evaluate to the derivation that was built, or with `home-manager switch`. For a channel configuration, the user's own lookup path is passed along, since root can have other channels. New files are added to Git's index (`git add -N`) after the activation, because the index is part of what a `path:` flake is built from. The `noxi` that built and verified it activates it, from `NOXIOS_SETTINGS_ENGINE_DIR`, so a running system with an older `noxi` can still apply the change.

When a step before the save fails or is cancelled, the configuration is as it was. When the save itself is interrupted, for example because the system ran out of memory, Settings has `noxi` put the old files back at once. What Settings says about your files after a failure is compared with them: that nothing was changed, or which files already have the new text. The edited copy is kept, also after a restart, so that a recovery action or a corrected change continues from it. A change that was written directly cannot be undone when one of its files was edited since; the recovery options then say so. **Undo** in the recovery options, or `noxi settings resume --discard`, drops the copy. When only the activation fails, the change is saved and Settings says that the system does not run it yet. If the reason is that the saved configuration is no longer what was built (`E0002`), nothing is activated, and the message says what differs: another apply helps when someone edited the configuration in between, and does not when it reads something that differs for root. Home Manager's own activation has no such check.

A file edited by someone else during the build is never overwritten. The next attempt takes over edits to other files. For a file that changed on both sides, Settings names it and stops, and one of two versions has to be chosen:

- Keep your version: your files stay as they are, and the copy's version of them is put aside.
- Use the edited copy's version: it replaces your files once it builds, and your version is put aside.

The other edits in the copy stay either way. The choices are recovery actions, in the GUI under **Recovery options**, in the TUI on the Building tab, and with `noxi settings resume --recovery`, and rebuild right away. `noxi settings resume --keep-original` and `--keep-staged` make the same choice without rebuilding; the next apply continues from it. Settings names where the version that was given up is, and it stays there after the change is applied. It does the same for any other version that a step puts aside, for example an edit of the copy that is saved in the moment in which that file is replaced, also when the step succeeds. The GUI lists these places on the Build page and the TUI on the Building tab, during the rebuild and after it, until versions of another edited copy are put aside or the application is closed. The CLI prints them. A choice is only about the versions that were reported: if a file changed again, or nothing was reported yet, Settings names the files and asks again.

`noxi settings install PACKAGE --preview`, and `--preview` on the other commands that change packages, builds the change, prints the comparison and drops the copy. Nothing is saved or activated.

This works for flakes, with Git, jj or neither, including files Git does not track, and for a `configuration.nix` with channels. When that is inside a larger repository, such as a home directory under version control, only its own directory and what it names elsewhere [is copied](system-commands.md#candidates), and Settings names those files. Some changes are written directly, and Settings says so: with `--no-rebuild`, with quick install, when `noxi` is not available, and to a main file outside the configuration directory. Bisecting a failed batch needs a flake.

`NOXIOS_SETTINGS_SUDO` names the program run in place of `sudo`.

## Planned semantic package operations

For `Install { package = "ripgrep", scope = NixOS }`, Settings must:

1. Read the target configuration and immutable `flake.lock` revision. Search and resolve `ripgrep` in that exact package universe for the target system. A moving channel label is not enough to identify the candidate.
2. Construct a typed desired-state change. Determine whether the package is already provided by an application-owned definition, another module, a user profile, or a flake output. Report those sources instead of guessing from a package name.
3. Ask the noxi evaluator to compute the candidate NixOS module result and `system.build.toplevel`. Report the exact resulting derivation, affected closure, expected download/build work, and any option conflict.
4. Request needed store paths or builds through the noxi engine and stream structured events. At this stage a cache or store may change, but the active OS generation does not.
5. Persist the successful desired-state change as configuration source, re-evaluate the saved source, and verify it produces the built closure before activation.
6. Invoke the selected generation action through the system manager and report source, build, running generation, and boot default separately.

Removing a package is the same kind of semantic operation. It may remove an application-owned declaration, but it must not erase a package that still comes from another module. Garbage collection is a later explicit store operation, not an automatic side effect of removing a declaration.

[Scoped application operations](scoped-application-builds.md) give users and the machine application profiles of their own, and edit the package list of a project, whose environment follows the native environment contract. Settings resolves their declarations against the selected scope's locked inputs and builds only its candidate profile closure. It persists and verifies the owned declaration before switching that profile. The NixOS-scoped request above still requires the system-generation workflow. Application-only requests must not silently become NixOS edits or invoke system activation.

## Declarative persistence

For independent application profiles, Settings persists the owned application declaration in the selected scope rather than importing its package selection into the NixOS module graph. That declaration is authoritative for the profile; system configuration remains authoritative for system generations.

The durable desired state is expressed in configuration source written in Nix. Settings may generate a small imported Nix module for declarations it owns, and it may update a lock in an explicit input-update operation. Rendering that module is a persistence step for a typed, evaluator-checked plan, not the full implementation of package management. UI settings or an internal operation journal are not competing sources of OS truth.

For handwritten or computed definitions in either language, Settings can inspect effective options and source locations through the evaluator. It may offer a source edit when it cannot make a safe structured edit. It must not silently use `mkForce`, rewrite arbitrary expressions, or infer persistent intent from a `systemctl` change. The [configuration workflow](configuration-workflow.md) specifies staging, source revision checks, saved-source verification, and partial failure handling.

**Apply** stages and builds first, so a failed evaluation or build leaves the configuration unchanged. Writing before a build remains as `--no-rebuild`. If activation fails after persistence, keep the new desired state visible as pending and report the actual running state.

## Fleet operations

The later [fleet planner and adapters](distributed-computing.md#module-interfaces-and-responsibility) extend Settings's typed target scope to exact machine sets, independently identified clusters, and service topologies. Plans record the fleet revision, resolved identities, per-target closures, authority, dependency graph, availability gates, and resumable step identifiers. Selectors resolve before approval; the executor must not add newly discovered hosts to an approved plan.

Settings must expose connected-machine relationships and their effects, including etcd voters/learners, database primary/replicas, Kubernetes control-plane/worker roles, traffic endpoints, and capacity ownership. It delegates service transitions to qualified topology adapters and infrastructure admission to provisioning adapters. Kubernetes remains responsible for workload scheduling. Remote Nix builders and Kubernetes workers are distinct roles.

The shared interface must expose inventory and topology inspection, drift, bounded rollout, bootstrap/join, drain/removal, capacity changes, supported recovery, and resume. Results identify saved desired state and actual per-machine generations and service membership. Durable journals, identity checks, protected topology transitions, shared availability reservations, and stale-coordinator fencing must prevent an interrupted or competing operation from repeating unsafe work or jointly exceeding disruption limits. Generic shell hooks or regexes over command output cannot replace these contracts.

## Integration and qualification

The console and desktop suites exercise the shared operation engine and its frontends. The console ISO boot check runs `noxi settings` as the live user in QEMU. It tests locked offline search, dry-run, package install and removal in a temporary configuration, and an independent system profile build and rollback. It also checks CLI and TUI discovery without a display manager. Run it with `nix build .#checks.x86_64-linux.noxios-iso-boot`. Desktop startup and system generation switching have separate verification requirements.

Acceptance for staged operations includes locked-revision search, package resolution, flake output selection, duplicate packages from another module, typed option conflicts, cached and local builds, failed builds with unchanged configuration, source changes during preview, saved-source mismatch, partial activation, and recovery of interrupted operations. See the [compatibility matrix](compatibility-matrix.md) and [logging contract](logging.md).

Fleet qualification follows the [fleet acceptance cases](distributed-computing.md#acceptance-cases-and-release-evidence).
