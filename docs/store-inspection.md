# Store and build inspection

These commands of `noxi` have no counterpart in CppNix. They answer questions about a store and its builds: what a path costs and who keeps it, why a build differs or fails, whether a fixed output still matches its source, and whether a command works without a network. They exist only in the native `noxi` command, so the output of the compatible commands does not change. Every command has `--help` and `--json`, and works on the store that `--store` or the settings name.

They are implemented in `crates/noxi-commands/src/nix/native`, on top of `noxi_store::liveness`, `noxi_store::trace`, `noxi_build::replay` and `noxi_build::artifact_diff`.

## What keeps a path

`noxi store why-alive PATH...` lists the garbage collector roots that keep each path and the shortest way from each root to it. A root is a generation of a profile, a link in the store's `gcroots`, an indirect link such as `result`, a running process, or a running Nix command. For a process it says whether the path is its executable, its working directory, an open or mapped file, or in its environment. Ways include the edges that `keep-outputs` and `keep-derivations` add, since these keep paths too.

## What giving up a root frees

`noxi store reclaim [TARGET...]` previews what removing roots frees. A target is a result link, a generation link, a profile, a project directory or a store path. Without a target it lists what each root holds. The report separates the bytes only the target keeps from the bytes it shares, names the other roots it shares them with, and lists the generations that could not be rolled back to afterwards.

File sizes are counted once per inode, and a file that another store path or `.links` still holds is not counted as freed, so the numbers hold for optimised stores. The preview also gives the figure that `nix store gc` would print, which counts differently: the collector counts a file with two links at its full size. Tests delete the same paths with noxi and with CppNix and compare the figures.

Nothing is deleted without `--delete`. Without more flags, `--delete` removes only generations that are not current and that no link in `gcroots` pins, and indirect roots that a link in `gcroots/auto` names. Links outside the state directory must also belong to the caller, and, for root, be in root's home directory. A preview of something that `--delete` alone would refuse says so and gives the reason, in JSON as `deleteRefused`.

The current generation of a profile needs `--include-current`, and the current generations of system and user profiles are always refused. Links in the store's `gcroots` directory, indirect roots of other users and indirect roots that no `gcroots/auto` link names need `--include-system`.

A link in `gcroots` may point at another link instead of at a store path. NixOS does this with `gcroots/booted-system -> /run/booted-system`, and `ln -s /nix/var/nix/profiles/system-12-link /nix/var/nix/gcroots/keep` pins a generation this way. Each such link is a root of its own, shown with the link it goes through, and a path stays until all links that lead to it are gone. For a link elsewhere, `--include-system` removes only the links in `gcroots`, never `/run/booted-system`. A pinned generation is left out when a profile is the target, and the output names it and its pin; `--include-system` gives up both.

Every link is checked, including that this process may remove it, before the first one is removed. Roots of processes that belong to other users cannot all be inspected without root, and the report says how many there were. Through a daemon, the preview follows the client's `keep-outputs` and `keep-derivations`, while the daemon collects with its own; the output says so. Overlay stores are refused.

## Expiring roots by age

`noxi store expire --older-than AGE` lists the out-links, such as `result` or those of a development shell, that have not been written for `AGE` (`30m`, `12h`, `14d`, `2w`) and that the caller owns and `gcroots/auto` names; run as root, only those below root's home. `--match REGEX` narrows them by path. `--generations` adds old generations of profiles; the current generation, the booted system and the running system are kept, and `--keep-latest N` keeps the N newest of the others too. A root that `noxi store reclaim --delete` would refuse to remove without an extra flag, such as a pinned generation, is never listed. Nothing is removed without `--delete`, and removing a root deletes no store path: collect garbage afterwards.

`noxi store touch [DIRECTORY]` sets the time of every link into the store below a directory to now, so a project still in use does not expire. It does not descend into `.git` or follow links to other directories. A direnv setup can run it on entering a project.

The rules follow [angrr](https://github.com/linyinfeng/angrr). Its configuration file, per-bucket retention and scheduled service are not part of noxi.

## Reuse of fixed outputs

Nix finds a fixed output by its name and hash. If the URL or revision of a source changes and the hash does not, a build reuses the old content without a message. `noxi fod check INSTALLABLE...` compares the derivation that made each output with the one that asks for it, and reports a source that changed. It looks at the installable and its direct inputs, or at everything below them with `--recursive`. If the store does not record what fetched an output, or no attribute names the source, the report says that it is unknown.

`--verify` fetches again and compares. On a mismatch it shows the specified and the actual hash, the file, line and column where the old hash is written, and the replacement in the same encoding. If the source has a plain URL, it also downloads that and tries the specified hash against the file as downloaded, the file as a tree and the unpacked contents, to say which fetch mode the hash belongs to. If none matches, or there is no plain URL, as for Git fetchers, it says that the mode cannot be established. The hash is searched as text in the files below the directory of the expression or flake, so a hash in another flake input or a computed one is reported as not found. The verifying build never takes the fixed output from a substituter, so a cache cannot stand in for a source that moved or is gone; the derivation's inputs, such as the fetcher's tools, may still come from substituters. Hashed mirrors are not used either: a build falls back to the ones in the `hashed-mirrors` setting, which have content by its hash, and would hide that the source is gone.

A fetcher can have mirrors of its own, as `fetchurl` of nixpkgs does, so a verification also says which address the content came from. For `builtin:fetchurl` that is the only one it was given. For other fetchers it is the last one they announced in the log of this build, which is kept for the purpose; the log of an earlier build is not used. Through a daemon the log is read from its directory on this host, as `nix log` does, and a log that cannot be read is given as the reason. If that is not one the derivation names, or nothing was announced, the command downloads the plain URLs of a flat output itself and compares them. In JSON, `result` is `matches` if an address the derivation names has the content, with `fetchedFrom` and `evidence` (`only-address`, `build-log` or `download`), `mirror` if only another address is known to have it, `unproven` if the hash is right but nothing shows where the content came from, `mismatch` or `failed`. The log is what the fetcher says about itself; it is not checked against its connections. Without `--verify`, an absent output is described as fetched by a build or provided by a substituter when substituters are configured. The download that finds the fetch mode is written to a temporary file as it arrives and hashed on the way, so memory does not grow with the source. Tar archives are unpacked from that file, also as a stream. ZIP archives are read into memory, so those over 256 MiB are not unpacked, and no download over 1 GiB is hashed in other modes; the output says when that happened. The file and the unpacked tree are in the temporary directory, so they take memory after all if that is a `tmpfs`. The exit status is 102 for a wrong hash, 1 for a source that cannot be fetched or that only a mirror has, and 2 if it is not known where the content came from.

## Differences between two builds

`noxi build-diff INSTALLABLE...` builds a derivation again and compares the outputs. `noxi build-diff --paths FIRST SECOND` compares two trees that exist. It looks inside tar and zip archives, `ar` libraries, gzip, xz, bzip2 and zstd streams, ELF sections and Python bytecode, and names a cause for each difference: a timestamp, an embedded date, the order of the same entries, the build directory, archive metadata or random bytes. A cause that follows from the data is marked as certain, for example a time that falls within the build it comes from. A likely one is marked as likely, and what has no evidence is listed as unexplained. The exit status is 104 if something differs. Two equal builds do not prove that a derivation is reproducible.

## The sandbox of a failed build

`noxi build-replay INSTALLABLE|DIRECTORY` opens a shell in the sandbox of a failed build. `--command COMMAND...` runs a command, `--rerun` runs the phase that failed and `--phase PHASE` another phase. The mounts, the environment, the user, the network policy and the inputs are those of the build, and the shell starts in a copy of the build directory, so the kept one stays as it was. The variables and functions that `stdenv` had at the failing phase are restored from the `env-vars` file it writes. Differences that remain, such as a terminal in place of a log, are printed first.

This works for builds that failed with `--keep-failed`. The kept directory has the names, modes and contents it has with CppNix. What noxi adds is in `noxi-replay` in the state directory, usually `/nix/var/nix/noxi-replay`, which no sandboxed builder can reach: `record.json` with the sandbox, the phase and the failure, a copy of `env-vars` if a build user wrote it, and `outputs`, the partial outputs, which CppNix discards. It is written after the last process of the builder has ended. `outputs` is mode 0700, so only the user who ran the build can read what it wrote, such as what a fetcher was given. A build run as root, as by a daemon for other users, keeps no outputs. The values of impure variables are left out of the record. A record is deleted when a later build is kept and the directory it belongs to is gone.

The record does not decide what a replay may reach. The mounts, the network, the user and the privileges are worked out again from the derivation in the store and the current settings, as for a build, and the record is only compared with them. What differs is printed before the program starts: a mount that was added or is gone, one that comes from another place, a changed setting, or a network the derivation does not have. If `sandbox-build-dir` has changed, or inputs or the derivation are gone from the store, the replay is refused and says how to go on. The builder, its arguments and its environment are those the record holds.

A record is used only if it and the directories it is in belong to the caller or to root and no one else can write to them, and if the kept directory is still the one of that build. A `noxi-replay.json` in the kept directory, where versions before this one had their record, is refused, as the builder could have written it; build again with `--keep-failed` to replace it. A kept directory without a record is refused too, and never read as a flake.

Replaying as root, and replaying builds without a sandbox, with an external builder or with `recursive-nix`, is refused. A builder without a sandbox runs with all access of its user, who may be the caller, so it could change records as well as anything else of that user. The derivation must be in the store that keeps the record: a build on a remote machine leaves its record there. If a failed build was not kept, the installable is built now. Ordinary builds and their sandboxes are unchanged.

## Working without a network

`noxi offline check -- COMMAND` runs a `noxi` command in a network namespace that has only a loopback interface, and reports what it lacks:

```sh
noxi offline check -- develop .#
noxi offline check --stage -- build .#package
```

COMMAND is one of `build`, `develop`, `eval`, `flake check`, `flake metadata`, `flake show`, `print-dev-env`, `run` and `shell`. It writes no result link and no lock file, and does not use cached evaluations, because they would hide inputs that a later evaluation needs. `run`, `shell` and `develop` stop once the program they would start is found; `--execute` starts it in the namespace too. The process compares its namespace with the one of the caller, and a system that refuses to make one gives the result "not proven" with exit status 2. The check never falls back to the host's network.

A failed check lists flake inputs, metadata such as the flake registry, outputs, the sources needed to build them, and store paths. An evaluation ends at the first input it cannot get. The other inputs in the lock file are then tried one by one and listed separately, because the command may not need them. What lies behind the missing input is not known until that input is there. A check that works although something was missing, such as the interactive bash of `develop`, names what it did without.

Not every failure is for want of a network. If a build in the namespace fails although everything to download was there, or nothing asked for the network, the report says that the command may fail with a network too, and lists no missing outputs. In JSON, `failedBuilding` tells the first case.

Builds run inside the namespace if this process uses the store directly. A daemon has a network of its own, so with a daemon the check refuses to let it build or substitute anything, and reports the outputs as missing. A fixed-output derivation without its output counts as missing, even if its builder would need no network.

`--stage` runs the command with the network, makes the outputs and sources it used garbage collector roots in `$XDG_STATE_HOME/nix/offline`, one directory for each command and working directory, and checks again. Remove the directory to give the roots up. A successful check without `--stage` lists the needed paths that a garbage collection would remove. Metadata such as the revision of a branch is in the cache directory of the user, which a collection does not touch.
