# Scoped application builds

## User applications

`noxi settings apps` implements the user scope, and `noxi settings apps --machine` the [machine scope](#machine-applications), and `noxi settings apps --project` edits the package list of [a project](#project-applications).

```console
noxi settings apps add ripgrep --dry-run
noxi settings apps add ripgrep
noxi settings apps add jq --revision 43cfbab572cc6333b7431921eb79ae0027d921e3
noxi settings apps update
noxi settings apps remove ripgrep
noxi settings apps rollback
noxi settings apps connect
```

The scope has its own declaration, `applications.nix` beside the other Settings files, and its own profile, `~/.local/state/nix/profiles/noxios-applications`. The declaration records the nixpkgs revision it uses. The first application takes the revision from your `flake.lock`; after that the scope moves only with `apps update`. An application added with `--revision` keeps its own nixpkgs until you update it by name.

Each generation keeps the nixpkgs it was built from in the store, unless that is a published revision that can be downloaded again. So applications of a channel, a Git checkout, or a directory can still be changed after the original moved and garbage was collected. Generations of an earlier version of Settings do not keep it. When the nixpkgs is gone, a change stops, the active generation keeps working, and the message names the `update` that moves the applications to your current nixpkgs.

Every change is planned first and shown with its downloads, local builds, and other scopes that already have the package. Applying it builds only the application environment, saves the declaration, evaluates the saved file again, and switches the profile when both agree. A plan is refused when the declaration or the profile changed after the planning began. A failed evaluation, build, or switch leaves both as they were; the profile itself decides whether it was switched, so a switch whose command failed afterwards counts as done and is reported with that failure, and an interrupted change is undone by the next command. An edit made to the declaration while a change runs is always kept, under the limits of [writing files](settings.md#writing-files), and the declaration from before the change is then saved as `~/.local/state/noxios-settings/applications-before.nix`.

Settings rewrites the declaration, so it refuses to change a file that was edited by hand. The message shows the edit and what the active generation holds. Whitespace is no edit. When the file is gone, the next change starts from the applications of the active generation and says so. A plan lists every application it adds, changes, or removes, also those that you did not name because the declaration and the active generation already differed.

`--build-only` builds without saving. Planning evaluates the declaration and writes derivation files to the Nix store through the daemon, and building adds the application closure there; the profile generations are the garbage collector roots that keep it. The result records the running system and the boot default, which an application change never touches. When an interrupted change left a candidate root behind, the next command removes it. With `NOXIOS_SETTINGS_PROFILE_ROOT` set, for a mounted system or a fixture, the running system and boot default are read below that directory, not from the host.

`apps rollback` activates an earlier generation and restores its declaration. `--keep-declaration` leaves the declaration, and `apps list` then shows that the two differ. `apps list` also shows which executables another scope provides and which copy runs. Unfree and insecure packages need `--allow-unfree` or `--allow-insecure`, for that application only.

The profile has to be on `PATH`. `apps connect` proposes that as a separate configuration change (`environment.profiles` on NixOS, `home.sessionPath` for Home Manager) and it needs one rebuild. `apps connect --print` prints a line for a shell startup file instead. On NixOS, `environment.profiles` also covers desktop entries; `home.sessionPath` covers commands only. Services, wrappers, and settings that a NixOS module adds are never part of an application; the plan says when nixpkgs has a module of the same name.

The TUI and the desktop application offer the same operations through `ctrl-p` and **Details**.

## Machine applications

```console
noxi settings apps --machine add ripgrep
noxi settings apps --machine list
noxi settings apps --machine rollback
noxi settings --target nixos apps --machine connect
```

`--machine` works on applications that every user of the machine shares, in the profile `/nix/var/nix/profiles/noxios-applications`. Planning, building, and the refusals are those of the user scope and run as the administrator who calls the command. Only the last step needs root: `sudo nix-env --profile /nix/var/nix/profiles/noxios-applications --set PATH`, or `--switch-generation` for a rollback. A refused or failed sudo changes nothing.

There is no declaration file that one administrator would own. Each generation carries the declaration that built it, so the active generation is what the next change starts from, for every administrator, and `--keep-declaration` does not apply. Switching the profile is a single step, so nothing has to be recovered after an interruption. Administrators do not wait for each other. When one activates a new generation while another one's change is planned or built, that change is refused and has to be planned again. When one activates a new generation while another is asked for a password, the later switch wins, and Settings then names the applications of the replaced generation that are missing and the `rollback` command that brings that generation back. A rollback by the other administrator in that time leaves no new generation, so it is replaced without a message.

`apps --machine connect` proposes the profile for `environment.profiles`, which takes one rebuild, and `apps --machine list` says when it is not on `PATH`. The generations are garbage collector roots. `nix-collect-garbage --delete-old`, run as root, removes all but the active one, as for every profile in that directory.

The TUI and the desktop application list them under **Machine applications** in `ctrl-p` and **Details**, with the same report as `apps --machine list`, and name the commands that change them. Changes themselves need sudo and are made on the command line.

## Project applications

```console
noxi settings apps --project add ripgrep
noxi settings apps --project ~/work/site list
noxi settings apps --project ~/work/site remove ripgrep
```

`--project [DIR]` works on the closest `devenv.nix` at or above `DIR`, or above the current directory, found as `noxi develop` finds it. The packages belong to the project: they appear in its [environment](development-environments.md), and there is no profile, no generation, and nothing for `rollback` or `connect` to do. Version control has the earlier versions of the file.

- `add` and `remove` edit a `packages = [ ... ]` list that is written out, also `with pkgs; [ ... ]` and inside `config`. A file without a list gets one. A computed list, a `devenv.nix` that is a link, and a file with other line endings are refused, and are yours to edit. An entry that is an expression, such as `(pkgs.python3.withPackages (p: [ p.x ]))`, is left alone and named with its line. Plain names beside it on the same line are read, and so is a name in parentheses.
- A package is checked against the nixpkgs in `devenv.lock`. The lock is never changed, and without one the command stops and names `noxi env lock`. `noxi env update nixpkgs` moves it. What `devenv.yaml` does not allow, such as an unfree package, is refused with the option that would allow it. The file is read as `noxi develop` reads it: `nixpkgs.allow_unfree` and `nixpkgs.allow_broken` come before the same option at the top, `nixpkgs.permitted_insecure_packages` allows insecure packages, and other options, such as `nixpkgs.per_platform`, allow nothing.
- The edited file is evaluated by `noxi env show` before it is saved, in a temporary directory with links to everything else, so relative imports and inputs work. It is saved only when the environment gains or loses exactly the packages that were named. A list that another module overrides is therefore refused.
- The save is refused when `devenv.nix`, `devenv.lock`, `devenv.yaml`, or `devenv.local.nix` changed during the check.
- `list` shows the packages of the file with their lines, the entries that Settings does not read, and every package of the evaluated environment, also those that modules add.

A flake with `devShells` and no `devenv.nix` is not edited.

### Not yet qualified

The fixtures cover adding, updating, removing, rollback, a refused sudo, two administrators, one of whom switches while the other plans a change or is asked for a password, and garbage collection in a private store. The check `vm-applications` ([`tests/vm/applications/`](../tests/vm/applications/)) covers an ordinary rebuild, a garbage collection, and a reboot on a virtual machine with a real sudo. Real hardware is not tested.

## Planned capability

Users must be able to add, update, or remove an application in a selected scope without building or activating a complete NixOS system generation. The planner evaluates an independent application declaration and realizes its package closure and profile. It reuses existing store paths and trusted cache substitutes; local builds cover missing dependencies and the affected profile output. A scoped build can still build dependencies, including shared libraries.

Reference-compatible profiles, builds, shells, and NixOS activation remain in the unchanged compatibility gate. It uses the noxi engine and Settings's shared operations. The user and machine scopes are implemented.

## Scopes

| Selected scope | Build and apply target | Authority and visibility |
|---|---|---|
| User applications | Independent application profile for one user | Owned by that user; exposes tools and supported desktop entries to their sessions |
| Machine applications | Independent application profile shared by users on one machine | Requires administrator authority; exposes tools and supported desktop entries through preconfigured OS integration |
| Project applications | Selected project's tool closure | Owned by the user; visible inside its [native environment](development-environments.md), with that environment's lock and session rules |
| NixOS configuration | `system.build.toplevel` and the requested system activation action | Existing full system-generation workflow for declarations in NixOS modules |

- Default new application requests to the current user's application scope. Show the scope and target before apply; never silently change them.
- Keep application declarations and locked inputs independent of system configuration. Inputs may use the same pinned revision without evaluating the NixOS module graph.
- Machine scope needs initial OS integration for the stable profile path, executable lookup, and desktop discovery. Enabling that integration can require a system generation; subsequent eligible application changes update only the application profile. Report missing integration instead of silently rebuilding.
- Detect duplicate packages, executable collisions, and precedence across scopes. Removal affects only the owning declaration; report when another scope still supplies the application.

## Eligibility and system changes

An eligible change affects only package selections and supported profile integration. New services, users, groups, privileged wrappers, udev rules, kernel modules, firewall policy, boot files, or arbitrary activation scripts require a separately reviewed system plan. Installing an application's package does not enable its NixOS service or program module.

Packages declared in `environment.systemPackages`, NixOS user package options, or Home Manager keep their existing activation semantics. Building one derivation does not apply those configuration edits. Moving a package to an independent profile is an explicit migration with source and availability checks. NixOS already distinguishes system configuration packages from user-installed packages. [NixOS package management](https://nixos.org/manual/nixos/stable/#sec-package-management)

Ordinary NixOS rebuilds reuse unchanged store paths. This feature avoids constructing and activating a system generation for an eligible application change; it does not claim an ordinary rebuild recompiles every package. Building a system component separately is distinct from activating it. [Building specific parts of NixOS](https://nixos.org/manual/nixos/stable/#sec-building-parts)

## Plan, build, and apply

1. Record scope, owner, source and lock revisions, active profile generation, and package identity. Serialize mutations of that profile and check target authority.
2. Stage and evaluate the candidate application profile. Preview eligibility, file diff, package and dependency changes, reused paths, downloads, builds, collisions, and expected profile generation. Keep unrelated packages pinned unless an input update was requested.
3. Realize only the candidate profile closure through noxi. Failed evaluation or builds leave the active profile and committed declaration unchanged. Root the candidate while the operation is pending.
4. Recheck source, lock, and active profile revisions. Journal the owned source replacement, reevaluate the saved declaration, and verify it produces the built profile. Reject stale or mismatched results before switching.
5. Switch the profile generation and refresh supported application discovery. Application-only apply must not invoke `switch-to-configuration`, change the system profile or bootloader, or restart unrelated services.
6. Report saved declaration, built closure, active application generation, and discovery refresh failures separately. Record the unchanged running OS generation and boot default. Recover interrupted operations without erasing external edits.

Provide build-only, save-draft, apply, and rollback operations. Build-only does not save declarations or switch profiles. Rollback selects a retained application generation in the same scope and offers explicit source restoration. OS generations and mutable application data have separate rollback procedures. Retain active and rollback profiles as GC roots until the selected retention policy allows collection. Machine profiles must survive reboot, and ordinary system rebuilds must preserve independent application declarations and generations.

CLI, TUI, and GUI share typed scope, frozen plans, events, and results. Final command spelling, declaration schema, profile paths, precedence, and desktop refresh mechanisms remain implementation decisions. Legacy profile, shell, and rebuild commands retain reference behavior.

## Example and acceptance cases

A user adds `ripgrep` to their user application scope. Settings resolves it against that scope's locked Nixpkgs, stages its declaration, realizes missing paths, saves and verifies the declaration, and switches the user application profile. The user can run `rg` after apply. The operation creates an application generation; the running OS generation and boot default stay unchanged. Machine scope additionally requires administrator authority and shared profile integration.

Before advertising support, qualify:

- User and machine add, update, remove, build-only, and rollback; project operations follow the existing environment contract.
- Store reuse, cache hits, dependency builds, pinned unrelated packages, collisions, and packages supplied by multiple scopes.
- Trace evidence that eligible operations never target `system.build.toplevel` or invoke system activation, with actual OS and boot generations recorded before and after.
- Denied authority, stale source/lock/profile revisions, failed builds, interrupted writes, failed profile switches, discovery refresh failure, and journal recovery.
- Client parity, session visibility, desktop discovery on supported desktops, reboot persistence, subsequent system rebuilds, and GC retention.
- Required system or Home Manager activation, missing machine integration, and explicit migration from existing declarations. Repeat affected compatibility tests with native declarations present.

Publish the qualified scope/platform matrix and measured evaluation, download, build, and apply times. Comparisons with system-generation operations must use the same locked application and store/cache conditions.
