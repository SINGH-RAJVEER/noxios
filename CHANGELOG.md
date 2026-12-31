# Changelog

Changes to each crate in this workspace, grouped by crate and version, newest first. New release entries use publication dates; older entries retain their recorded commit dates. A version marked *unpublished* or *pending publication* exists only in this repository. Published versions are permanent on crates.io, so add a new version section before raising a crate's version, and keep the entries for already published versions unchanged.

Changes that have not reached a version yet go under an `Unreleased` heading for that crate.

## noxi 0.0.7 - 2026-12-31

- The release workflow now identifies itself when reading Cachix pins. This fixes the HTTP 403 that prevented automatic pinning of 0.0.6.

## Workspace release of 2026-12-30

Publishes 15 crates at their next patch version: `noxi` 0.0.6, the crates described below, and every crate that requires one of them. Those without an entry changed only the versions they require: `noxi-commands` 0.0.7, `noxi-build` 0.0.6, `noxi-store` 0.0.7, `noxi-daemon` 0.0.7, `noxi-flake` 0.0.6, `noxi-flakeref` 0.0.5, `noxi-system` 0.0.6 and `noxi-locate` 0.0.2.

## noxi 0.0.6 - 2026-12-30

- Evaluation takes about a third fewer instructions than the source before this work on two Nixpkgs evaluations, with the same output. See [performance](docs/performance.md).
- The package builds of this and later releases are pinned in the `noxios` cache, which keeps the last 10.

## noxi-eval 0.0.7 - 2026-12-30

- A closed function or thunk gets its own identity each time its code runs, as in CppNix. Function comparisons and repeated `builtins.trace` calls could differ before. Importing Nixpkgs with a literal system inside a loop no longer shares one instance, so such a query is slower; bind the package set outside the loop to share it.
- Common builtins run without a generator, frames no longer store their error traces, captures are read without decoding, and attribute sets, strings, parsing and derivation serialization copy and hash less.
- Strings belong to one thread.

## noxi-eval-builtin-macros 0.0.6 - 2026-12-30

- Generates builtins that run without a generator when they never suspend.

## noxi-compat 0.0.7 - 2026-12-30

- Derivations are serialized and hashed with fewer copies.

## noxi-hash 0.0.5 - 2026-12-30

- Faster Nix base32 encoding.

## noxi-glue 0.0.6 - 2026-12-30

- Reuses the hash already computed for a derivation when it records it.

## noxi-analysis 0.0.2 - 2026-12-30

- Follows the evaluator's changed interfaces; its checks are unchanged.

## Workspace release of 2026-12-29

Publishes 22 crates: the 13 below at their next patch version, `noxi-system` 0.0.5, which an earlier release prepared and never uploaded, and eight names that are new on crates.io: `noxi` 0.0.5, which replaces `noxi-cli`, and `noxi-analysis`, `noxi-locate`, `noxi-telemetry`, `noxi-types-ast`, `noxi-types-check`, `noxi-types-comment` and `noxi-types-ty` at 0.0.1. Every crate is GPL-3.0-or-later. Older entries that this file still calls *pending publication* were published as part of later versions or are contained in this release.

## noxi 0.0.5 on crates.io - 2026-12-29

- `noxi why` explains a failed evaluation from the expression in your own files, shows an infinite recursion as the cycle of values that need each other, and lists where a string or derivation got or lost its store dependencies, as text or JSON. What an evaluation does not prove is named as not determined.
- `noxi lint`, `noxi names`, `noxi fix --with` and `noxi lsp`: errors in attribute names, arguments and builtin calls found without evaluation, explanations of what a name refers to, a rewrite of `with` that keeps the meaning, checks of shell code in strings, and a language server that resolves flake inputs from `flake.lock`.
- `noxi inputs ambient`, `compare`, `duplicates` and `releases`, and `noxi outputs show` and `check`.
- `noxi store why-alive`, `store reclaim`, `fod check`, `build-diff`, `build-replay` and `offline check`.
- `noxi build-load` and `noxi builders`: a pool of remote builders with draining, probing and measured costs.
- `noxi package search` searches the nixpkgs of the nearest `flake.lock`.
- `noxi telemetry` shows and changes the switches for usage counts and for diagnostics sent to an OpenTelemetry endpoint of your own. Builds name no receiver, so nothing is counted or sent. See [telemetry](docs/telemetry.md).
- A closed output pipe is reported as an error instead of a panic.
- `noxi package init DIRECTORY|URL` writes a first `package.nix`: the builder for the source layout, the fetcher and hash for a URL, native libraries it can recognise, and notes on what it could not decide. The approach follows nix-init and nurl (2026-12-23).

## noxi-system 0.0.5 - 2026-12-29

- `noxi system preview` explains every expected local build and joins input, package, service and disk changes in one report. System commands report failures by phase with stable codes, and as events with `--events`.
- `noxi system candidate` builds configuration changes in a staged copy and saves them only after they build and evaluate again to the same system. It keeps every version of a file it replaces and names where it is.
- `noxi system` checks the boot partition before a switch, reports units an activation left behind, recovers from interrupted activations with `noxi system recover`, restores the configuration of a generation, and backs up and restores declared service data around a rollback. Data at a declared path is only renamed, never deleted or overwritten.
- `noxi system deploy --target-host` builds a system, copies it to another machine and switches it there; the machine switches back by itself unless the deployer can reach it again and confirm. The protocol is adapted from deploy-rs (2026-12-23).

## noxi-eval 0.0.6 - 2026-12-29

- Records failures, string contexts and the inputs an evaluation read, for `noxi why` and `noxi inputs`, when asked to.
- `builtins.unsafeGetAttrPos` returns positions for attributes of sets made by `removeAttrs`, `intersectAttrs` and `listToAttrs`, as CppNix does.
- Expressions whose operand cannot be reached, such as `true || (a || a)`, no longer crash the compiler, and boolean operands that do not decide the result are checked.
- Source is compiled from a compact syntax tree, and several paths of the evaluator are faster.
- Removed the `no_leak` feature, which copied every string and was slower and larger than the reference counting that replaced it.
- A parenthesis closed by another token, such as `(1 + 2 ]`, and an attribute name such as `${"a"; "b"}` are syntax errors. Both were accepted before. `(a /*`, `(a ^` and `x.${}` report a syntax error instead of a panic, and a comment that never ends is reported as CppNix reports it (2026-12-24).
- Source text is tokenized from its bytes, without the `String` rnix allocates for each token, which takes a further 3.9% to 6.9% off the instructions of two Nixpkgs evaluations (2026-12-23).
- Interpolating a path into a path literal no longer copies it into the store, and `unsafeGetAttrPos`, `__curPos` and source positions count columns in bytes, both as CppNix does (2026-12-23).

## noxi-commands 0.0.6 - 2026-12-29

- `--offline` uses expired cached downloads as CppNix does, and does not blame the network for a failed local build.
- `noxi store expire` lists, and with `--delete` removes, out-links and profile generations older than a given age; `noxi store touch` refreshes the links of a project. The rules follow angrr (2026-12-23).
- Values aligned to at most a word are allocated without mimalloc's alignment checks, which takes 2.9% to 3.2% off the instructions of two Nixpkgs evaluations (2026-12-23).
- `noxi env up` and `noxi env task` run the processes and tasks of a devenv project in the foreground, with dependency order, readiness probes, restarts and ordered shutdown (2026-12-23).

## noxi-build 0.0.5 - 2026-12-29

- Opt-in scheduling that holds back local builds on a busy machine (`NOXI_ADAPTIVE_JOBS`).
- Successful unsandboxed builds no longer fail with signal 9 under load, builders start with default signal actions, and a builder ends when noxi is killed.
- Failed builds kept with `--keep-failed` can be repeated from a record that the builder cannot write.
- A binary cache that fails no longer counts as one without the path. Its error is logged when the next cache is asked, and ends the command only if the last one fails and `fallback` is off, as in CppNix. What a package refers to is still looked for in every cache. Before, a dry run hid the error, and a build stopped at the first failing cache although a later one had the path.

## noxi-store 0.0.6 - 2026-12-29

- Garbage collection handles damaged stores as CppNix does and explains why a path is alive.
- `store reclaim` keeps pinned generations and everything a content-addressed output needs.

## noxi-daemon 0.0.6 - 2026-12-29

- Workers no longer share the interrupt pipes of the daemon, so that it exits at once on a signal with a client connected.

## noxi-telemetry 0.0.1 - 2026-12-29

- New crate: consent, anonymous usage counts, and OpenTelemetry traces, metrics and events for an endpoint of the user's choice.

## noxi-analysis 0.0.1 - 2026-12-29

- New crate behind `noxi lint`, `names`, `fix --with` and `lsp`.

## noxi-types-ast, noxi-types-check, noxi-types-comment and noxi-types-ty 0.0.1 - 2026-12-29

- New crates and `noxi types check` command: infer the types of a Nix file and its imports and report type errors, using the inference copied from tix (2026-12-23).

## noxi-locate 0.0.1 - 2026-12-29

- New crate and `noxi locate` command: find the package and output that hold a file, from an index of the locked nixpkgs built out of binary cache listings, or from a nix-index database. The database format and search are copied from nix-index (2026-12-23).

## noxi-events 0.0.2 - 2026-12-29

- Stable codes and structured events for system operations.

## noxi-glue 0.0.5, noxi-flake 0.0.5, noxi-compat 0.0.6, noxi-compat-derive 0.0.4, noxi-hash 0.0.4, noxi-flakeref 0.0.4 and noxi-eval-builtin-macros 0.0.5 - 2026-12-29

- `noxi-glue` reports the fetches made during an evaluation. The others follow the versions of the crates they depend on and carry the new license.

## noxios Settings - Unreleased

- `remove`, `pin` and `migrate` no longer take a word of a script, a string or a comment in a package list for a package, which could delete that line. `list`, `why` and `install` do not count such words either.
- An import is written into the module's own `imports`, and no longer into the first set or the first word `imports` of the file, such as a set in a `let`, a script or the module of a Home Manager user. `pin` leaves the package list alone when the import cannot be added.
- `scan`, `install`, `pin` and `migrate` see every list of a value joined with `++`, `lib.optionals`, `lib.mkIf` or `lib.mkMerge`.
- `pin` refuses when the target's package list, also in a file that it imports, has the package in a form that Settings cannot take out, such as `(NAME)` or a list from a `let`. Both versions would be installed otherwise. An import that a condition can leave out does not count as one.
- `scan` and `migrate` leave the packages of containers, virtual machine variants, specialisations (whose packages `scan` lists as not movable) and, for NixOS, Home Manager users where they are. Before, `migrate --all` moved them to the host.
- Settings refuses to write a package list or an option beside `config.NAME = ...`, as it did beside `config = { ... }`, since such a module does not evaluate.
- `migrate` changes nothing when the package list cannot be written. Before, the package was already out of its old place. Its plan names the option that a package leaves.
- The Settings app is part of the one cargo workspace, in `crates/settings/`.
- It answers package search from the locked nixpkgs, explains where a package comes from, pins versions, and manages applications of a user, a machine or a project without a system rebuild.
- Changes are built in a staged copy before they are saved. A file that changed on both sides offers both versions, hand edits are kept, and files stay whole on a full disk or a kill.

## Repository - Unreleased
- Every crate, including the noxios Settings workspace, is licensed GPL-3.0-or-later and carries the GPLv3 text in its `LICENSE`. The LGPL `COPYING` files, `NOTICE`, `THIRD_PARTY.md` and the cargo-about configuration are gone; copied CppNix, Nix and devenv files are distributed under GPL-3.0-or-later, and provenance stays in each crate's `PROVENANCE.md`. Published versions keep their existing license metadata (2026-12-22).
- Removed `noxi-serde`, the serde bridge imported from `snix-serde`. No crate in the workspace used it. Published versions up to 0.0.4 stay on crates.io and receive no further releases (2026-12-22).
- The package builds libarchive without OpenSSL and libxml2, which noxi never uses. Each launch maps two fewer large libraries, making `noxi --version` and small evaluations about 0.8 ms (1.35 to 1.40 times) faster. AES-encrypted zip and xar archives can no longer be unpacked (2026-12-15).
- `NIX_GET_COMPLETIONS` completes flags with their descriptions, `--option` setting names, path and flake reference flag values, and flake and `--file` attribute paths as CppNix 2.35.2 does; `completions.sh` passes (2026-12-02).
- Completing a flake input name exits 1 with CppNix 2.35.2's `error: MESSAGE` when no flake is found or a flake cannot be read, after the names found before the error, instead of printing an evaluator trace and exiting 0. It parses every flake reference before reading any and reads none for commands without installables, such as `why-depends`. A missing path flake is reported as `getting status of "PATH": No such file or directory` (2026-12-02).
- Legacy `nix-env` queries read only the requested metadata and match CppNix diagnostics for invalid package fields. Installs report invalid output selections after building components, and `nix-build` preserves the original output order in its multi-output diagnostic.
- Modern `nix --help`, command-specific help, `nix help` and `nix help-stores` display the bundled CppNix 2.35.2 manual pages. Flag feature gates still apply before help.
- `nix flake check` accepts `--impure` and evaluates in pure mode by default. On a local store it builds the checks in one parallel worker run and reports each failed check by attribute. It prints the reference's evaluation progress. Without `--keep-going`, it omits checks that were cancelled or never started from the failure list (2026-12-02).
- `nix repl` supports `:doc` as CppNix 2.35.2 does: functions show their name, position and RFC 145 doc comment from a file, functors are applied to themselves first, and a selected attribute without one shows the comment before its definition. Output is the raw Markdown that CppNix prints with `_NIX_TEST_RAW_MARKDOWN=1`. Terminal rendering is not supported, and `:doc` of a builtin is an explicit error, because noxi does not have CppNix's builtin documentation.
- `nix repl` lists `:ll` in the order the loaded names were first created, as CppNix lists a set by symbol, instead of sorting them. Names CppNix creates at startup, such as builtin names, can still be listed in a different order.
- `nix repl` and `nix eval` print `«repeated»` for sets and lists they have already printed, as CppNix 2.35.2 does, instead of failing on a cycle. Empty sets count as one set. `nix repl` continues a binding whose string is unfinished on the next line.
- `nix repl` supports `:e` and `:edit` as CppNix 2.35.2 does: files, functions (including the `derivation` builtin) and packages with `meta.position` open in `$EDITOR`, sources without a physical path open as read-only temporary copies, and the REPL reloads after a real file is edited. The embedded `<nix/fetchurl.nix>` starts with the reference's leading newline, so its positions match.
- `nix-build` applies the `store` parameter of its store URL before it reads its arguments, as CppNix 2.35.2 opens its store first, so `--store 'DIR?store=/other'` works when `NIX_STORE_DIR` is set and nested sandboxed builds can run `nix-build` against their own chroot store (2026-12-03).
- `nix build`, `nix eval`, `nix-build`, and `nix-instantiate` accept a separate local `--eval-store`. The evaluator writes derivations there, and the build store realises outputs.
- `builtins.fetchClosure` fetches signed input-addressed and content-addressed closures, and shares the recursive rewriting used by `nix store make-content-addressed`. Enable the `fetch-closure` experimental feature.
- `nix eval --inputs-from` resolves flake installables through the provider's locked inputs, including inputs with a `dir` parameter.
- `nix flake metadata` and `info` honor `--eval-store`, including dummy-store evaluation.
- Flake expression installables decode percent escapes in output selectors, including names with spaces.
- A command-line override keeps the child input's original declaration even when an ancestor supplies a second override.
- Flake lock resolution enforces pure-path access for relative inputs and honors `--impure`.
- Git flakes report worktree and pinned source names and distinguish missing paths from untracked paths. `__curPos.file` retains the logical store path.
- `nix eval --json` prints path values directly, including paths in lists and attribute sets.
- Verbose flake commands report when `inputs.self.submodules` causes a source to be fetched again.
- Archive fetching supports ZIP files and preserves their symlinks and executable bits in the prefetched source.
- Flake metadata includes a dirty Git fingerprint derived from changed and deleted tracked files when the repository has no submodules.
- `nix flake show` omits individual outputs that require disabled import-from-derivation. JSON retains an empty object for each omitted output and continues with sibling outputs.
- Modern `nix` accepts script shebang arguments, including double-backtick quotes. Relative expression files and flake references resolve from the script directory.
- `nix develop` resolves `bashInteractive` from the flake's locked `nixpkgs` input, or from the registry when the flake has no such input.
- Modern flake commands apply accepted root-flake settings. Local builds run an accepted `post-build-hook`, and a path-valued hook keeps its store path when unrelated flake files change.
- `nix log` finds local logs for resolved content-addressed derivations. Parallel keep-going builds count failed dependencies. `nix-store --restore` reports unordered NAR entries and rejects empty destinations and destinations ending in `/.` or `/..`.
- `noxi-cli` is licensed GPL-3.0-only, the license of every crate it links, and the repository has a root `LICENSE` with the GPLv3 text. Published `noxi-cli` versions keep their Apache-2.0 metadata (2026-11-26).
- The deliberate differences from CppNix 2.35.2 that are kept, because matching would expose a secret, weaken isolation or damage the store, are listed in `docs/compatibility-matrix.md` (2026-11-26).
- `builtins.path` and `builtins.filterSource` preserve the registered references of a store source selected with string context. Fixed-output fetches reuse valid store paths, and `nix store prefetch-file --unpack` rejects an empty download.
- `nix-store --query` exports reference graphs as Graphviz DOT or GraphML. Flake installables suggest nearby attribute names when none of the candidate paths exists.

- HTTP binary caches, and `file://` caches under `_NIX_FORCE_HTTP=1`, keep their answers in the per-user narinfo disk cache `binary-cache-v8.sqlite`, with CppNix 2.35.2's schema, lifetimes (`narinfo-cache-positive-ttl`, `narinfo-cache-negative-ttl`, `narinfo-cache-meta-ttl`) and build trace entries, shared with CppNix; `--refresh` expires them (2026-11-26).
- `external-builders` works as in CppNix 2.35.2: a program configured for a derivation's system builds it outside the sandbox, with the caller's environment and a `build.json` description, before the platform is checked; it requires the `external-builders` experimental feature. Local builds are reported started only once their environment is set up, and a builder that ends before then is reported with the reference's message (2026-11-26).
- `nix daemon` and `nix-daemon` exit at once with status 0 on SIGINT, SIGTERM or SIGHUP, as CppNix 2.35.2 does, instead of after five seconds with an error or by the signal; an interrupted `nix` command using the progress bar prints `shutting down` (2026-11-26).
- Binary cache uploads and downloads support every compression method CppNix 2.35.2 does through the same libraries: `br` through libbrotlienc, and `compress`, `gzip`, `lzip` (and, where libarchive was built with them, `grzip`, `lrzip`, `lz4` and `lzop`) through libarchive, which `noxi-store` now links. A method libarchive cannot initialize is reported with its message before any path is copied (2026-11-26).
- The `impure-env` setting passes its variables to fixed-output builders, locally and, when a trusted client sets it, through a daemon that enables `configurable-impure-env`, as in CppNix 2.35.2 (2026-11-26).
- Builds collect garbage when the free space of the store falls below `min-free`, as CppNix 2.35.2's `autoGC` does, until `max-free` bytes are free; `min-free-check-interval`, `keep-outputs` and `keep-derivations` apply (2026-11-26).
- A daemon client whose greeting cannot be written because the daemon already closed the connection reports `write of 16 bytes: Broken pipe`, as CppNix 2.35.2 does, instead of `read of 32768 bytes: Broken pipe`. Two reference comparisons retry, at most twice, a step whose output shows a race of the reference's own transport: a refused remote upload whose client error is printed before the server's, and a refused daemon connection that fails on its write instead of its read (2026-11-26).
- Binary cache transfers report a `downloading 'URL'` activity at the talkative level, as CppNix 2.35.2 does, and `file://` caches do so under `_NIX_FORCE_HTTP=1`. A substituter fetches a NAR only when the path is still missing once it holds the path's lock, so concurrent substitutions of one path transfer it once. A NAR that a cache no longer has is a warning and the derivation is built, without `--fallback`, as with `SubstituteGone` (2026-11-26).
- Security: a derivation being built is a temporary root of the building process, as in CppNix 2.35.2, so a concurrent garbage collection (noxi's or the reference's) no longer deletes it, its input sources or its sandbox directory while the build runs. The collector honours the `_NIX_TEST_GC_SYNC_1` and `_NIX_TEST_GC_SYNC_2` synchronisation points of the reference's tests (2026-11-26).
- `nix store delete` accepts `--skip-alive` (`--skip-live`) and `--also-referrers`. `auto-optimise-store` hard-links the files of added paths and build outputs, and `nix-store --optimise` follows `optimisePath_` (temporary links in the store directory, directories made read-only again). Commands accept `mounted-ssh-ng://` stores: an `ssh-ng://` daemon started with `--process-ops` (which requires the `mounted-ssh-store` feature there) that makes permanent roots itself (2026-11-26).
- Recursive Nix: builds that require `recursive-nix` get a socket served from a restricted view of the store, as in CppNix 2.35.2. A builder that closes its log is killed with its process group, as the reference does, instead of being waited for (2026-11-26).
- Sandboxed builds honour `require-drop-supplementary-groups` and fail when the caller's supplementary groups cannot be dropped and the setting is on (the default for root), as CppNix 2.35.2 does; unsandboxed builds as a build user run with that user's supplementary groups. Local store URLs accept `require-sigs` and `local://PATH`. Missing derivations are realised for the outputs that are wanted of them, so resolved content-addressed derivations are substituted output by output, and failed output substitutions are reported with the reference's messages and `--fallback` hint (2026-11-26).
- Git fetches refresh a remote default branch when its cache expires. Pure evaluation warns when a Git input relies on its NAR hash alone.
- Legacy file arguments open local `file://` archives in the selected store. `nix-instantiate --eval` applies `max-call-depth` while printing pre-forced values. The deprecated short path warning setting works unless an explicit lint policy overrides it.

- Git fetches support SSH commit verification with explicit public keys in builtins and flake inputs.

- `nix eval --write-to` writes string values and nested attribute sets to a new filesystem path. `nix run` checks the type of a flake output against the resolved attribute path. `nix build --commit-lock-file` uses the existing flake lock commit logic.
- Flake input path literals are stored relative to the declaring flake, with no redundant `./` segment. Recreating the root lock reads a dependency's own lock file.
- `nix-instantiate --readonly-mode` evaluates without writing derivations. `nix-build --verbose --version` prints the configuration paths and runtime settings.
- `nix copy --all` uploads valid local store paths to a file cache. Copying from a file cache to a local store supports `--out-link` and `--profile`.
- `nix store build-trace info --file` reports traces for realised derivation outputs. `nix log` can look up an output's deriver in a file cache.
- `nix build --stdin` reads installables from a pipe. Explicit sandbox flags select strict, disabled or relaxed mode, and `nix config show sandbox` reports the selected mode.
- `nix` runs `nix-daemon` when it is called `nix-daemon`, as CppNix's does; the executable's code moved to `noxi_daemon::nix_daemon`. `nix-daemon --stdio` stops its builds when it is interrupted, so an interrupted build on an `ssh-ng://` machine no longer leaves its builder running. A build hook that exits before its first request is reported as the reference reports it (2026-11-26).
- Remote builds work as in CppNix 2.35.2. Builds are offered to the `build-hook` before they are built locally, unless they prefer a local build. Checks and repairs stay local. `nix __build-remote` (also `build-remote`) is the default hook. It reads `builders` and machines files, picks a machine by system, supported and mandatory features, free slots (locks in `STATE/current-load` that both engines share) and load relative to speed factor, and copies the inputs there, with `builders-use-substitutes`. It builds the derivation there and copies the outputs back. A machine that does not trust its client builds only content-addressed derivations from the plan; otherwise it builds the registered derivation closure. Machines can be local stores, daemons, `ssh://` stores served by `nix-store --serve --write`, and `ssh-ng://` daemons. `ssh` is run with an argument vector, with `NIX_SSHOPTS`, `ssh-key`, the host key, `compress`, the port and `max-connections`. Users and hosts that start with `-` are refused. `nix-store --serve` serves every serve protocol command, builds included. SIGINT, SIGTERM and SIGHUP interrupt commands as in the reference, stopping builds here and on machines; before, an inherited ignored SIGINT was ignored. Outputs that come back are checked against their NAR hash, size and content address, as in the reference, which does not check their signatures. Logs, phases, failures, `--keep-failed`, `max-silent-time`, `timeout`, `max-build-log-size` and `post-build-hook` behave as in the reference. Local builds now stop at `max-build-log-size` too. A daemon offers its clients' builds to its own hook. A `file://` store builds through the hook. `binary-cache-build-remote` passes. Machines take `remote-program` and `remote-store`, and the `ssh://` and `ssh-ng://` stores of commands use the same transport, client and server. A `nix-daemon --store PATH?system-features=...` builds with those features. Seven more `build-remote-*` scripts pass (2026-11-26).
- The setting metadata moved from `noxi-commands` to `noxi-build`, which also gives `nix config show` `external-builders = []` as in the reference (2026-11-26).
- `nix flake check` reports the checks it runs and identifies failing attributes. It supports `--print-out-paths` and `--out-link`.
- `nix repl` exits when a startup installable fails to evaluate. Shell completion suggests local flake inputs for `--override-input` and `nix flake update`.
- Profile upgrades build content-addressed outputs before recording their paths. `nix profile install` warns and runs `nix profile add`. Verbose Git fetches identify the worktree being copied into the store.
- Localhost SSH stores honor `store=` and nested `remote-store=` URLs. Both SSH dialects support closure copies and substitution at the destination. `nix doctor` and `nix store info` report the remote protocol’s trust metadata, and `nix-store --dump-db` can read through a daemon.
- The store library can open local OverlayFS stores, validate the mount, reuse lower-store metadata and deduplicate upper-layer paths. The CLI and daemon can select these stores with a `local-overlay://` URL.
- `nix doctor` checks overlay mounts and reports unknown overlay URL parameters.
- Overlay validity checks import lower closures into the upper database, including self-referential paths. Differential coverage checks this during validity registration.
- `nix-channel --update` accepts local channel directory URLs and looks for `nixexprs.tar.xz` or `nixexprs.tar.bz2` inside them.
- `nix-env` keeps list indices in JSON queries, reads `NIX_PATH` before processing its flags, and finds channel expressions through symlinks to Nix files. `nix-store --query --resolve` prints the enclosing store path of a symlink or store path operand.
- Shell completion suggests command names, flake directories for `nix build`, and package names for profile removal and upgrades. Profile upgrades report when none of the requested names or patterns match.
- The REPL can build derivations with `:b`, create result links with `:bl`, and read logs with `:log`. Named `nix config show` queries respect experimental feature gates.
- `nix build` of impure derivations through a daemon shows and links their outputs, which the client takes from the daemon's build results (2026-11-25).
- `nix eval` and `nix build` accept `--override-flake` for installables, `--expr` and `--file`, and malformed references are reported even when no flake is looked up (2026-11-25).
- `nix-shell` runs shebang scripts as CppNix 2.35.2 does: the `#! nix-shell` lines give the arguments, `-i` the interpreter, with the special cases for Perl and Ruby, and file names and expressions are relative to the script unless `nix-shell-shebang-arguments-relative-to-script` is off. `nix-shell-always-looks-for-shell-nix` applies, and lookup paths of directories prefer `shell.nix` (2026-11-25).
- Security: `sandbox-paths` targets are bound into the sandbox as CppNix 2.35.2 does it, relative to the chroot's directory and without following symlinks. Before, a target below another bound path that is a symlink, or that contains one, created its mount point where the symlink led on the host, with the privileges of the building process. Targets with `..`, `.`, empty names and the root are handled and refused with the reference's messages, the first of two sources for a target is used, a source in the store brings its closure, and only one final `?` makes a path optional (2026-11-25).
- `builtin:fetchurl` downloads flat files, executables and NARs, from `hashed-mirrors` first. It runs in the builder's process, like the other builtin builders: as the build user, with the sandbox's files and network, without capabilities or the parent's environment, and under `timeout` and `max-silent-time`. `netrc-file` credentials are sent, HTTPS servers are verified against `ssl-cert-file`, and `stalled-download-timeout` applies. `builtin:unpack-channel` and `builtin:buildenv` can no longer read host files either. Builders with network access see the `ssl-cert-file` certificates at `/etc/ssl/certs/ca-certificates.crt` (2026-11-25).
- `builtin:fetchurl` downloads flat files, executables and NARs, from `hashed-mirrors` first. It runs outside the sandbox, so `file:` URLs are refused unless the builder would run unsandboxed as the same user. Builders with network access see the `ssl-cert-file` certificates at `/etc/ssl/certs/ca-certificates.crt` (2026-11-25).
- Fetch failures retain the evaluator exit status for a wrong NAR hash. Git's forced transport path caches local repositories in `gitv3`.
- Flake reference parsing warns about URI query fields without an equals sign. Flake checks report overlay types, propagate module assertion failures and collect invalid package outputs with `--keep-going`.
- `builtin:fetchurl` downloads flat files, executables and NARs, from `hashed-mirrors` first. It runs outside the sandbox, so `file:` URLs are refused unless the builder would run unsandboxed as the same user. Builders with network access see the `ssl-cert-file` certificates at `/etc/ssl/certs/ca-certificates.crt` (2026-11-25).
- Dynamic derivations build: derivations with inputs that are outputs of derivations still to be built are evaluated, written and read in the `DrvWithVersion` form, resolved and built, and `nix build DRV^out^out` and `builtins.outputOf` installables build them. A failed resolved derivation is reported as in 2.35.2 (2026-11-25).
- Text-hashed, Git-hashed and impure derivation outputs build, fixed or floating, with the reference's checks of the output's kind, references and hash, and impure derivations and fixed outputs of every method share the sandbox network exemption. `nix store add --mode text|git`, `nix hash path --mode git`, Git content addresses in the store and the worker protocol, and `nix path-info --derivation` work (2026-11-25).
- `nix build --rebuild` and `--repair` work as in CppNix 2.35.2, also through a daemon, and a repairing evaluation writes valid derivations and sources again. A failed build in a modern command exits with status 1 and is reported as `buildPathsWithResults` reports it (2026-11-25).
- Flake lock commits honor `--commit-lock-file-summary` and its `commit-lockfile-summary` setting alias.
- Flake lock files retain the implicit registry reference when an input is overridden. A root-level override can point back to the checkout and use its declared inputs.
- `builtins.getFlake` accepts path values inside evaluator-visible store objects. The Git fetcher computes `revCount` lazily, so clients can use a shallow checkout without asking for its history.
- The compatibility CLI supports text-mode store adds and stdin path queries, reports the resolved local store URL, and matches CppNix diagnostics for missing store entries and the retired `no-url-literals` feature.
- `nix-env` skips assertion failures and throws during package discovery and uses the selected logical store directory when querying derivation names without output paths.
- The `git daemon` of the fetch cache tests stops with its process group when its guard is dropped, also by a panic, and comparisons that build without a sandbox run with no other test alongside (2026-11-25).
- Tests that create stores use the new test-only `noxi-test-support` crate, whose temporary directories remove the read-only store objects `TempDir` cannot, also when a test panics, without following symlinks or crossing mounts. A workspace run left 318 directories of 5,839 MiB in `TMPDIR` before and none after (2026-11-25).
- Lookup path entries follow CppNix 2.35.2 for `flake:` references and pseudo-URLs: pseudo-URLs are always unpacked as tarballs, `channel:` uses `channels.nixos.org`, a failed download falls back to a path with both warnings, `flake:` uses the whole tree without a base directory, failures other than not-found are not catchable, `restrict-eval` resolves entries first and does not admit downloaded trees, and failed `<...>` lookups show the `findFile` frame. `nix-shell` accepts such entries without `NIX_BUILD_SHELL`. Tarball fetches of missing files, directories and Git repositories, and missing `path:` inputs, report CppNix's messages. `reference_lookup_path` compares these with the reference.
- Differential results have a versioned machine-readable format, `noxi-compat-result/1`, documented in `docs/compatibility-results.md`. `differential-eval`, `upstream_lang` and `upstream_functional` write one record per case with the case and matrix row, tier, both command lines, shared settings, noxi and reference revisions, platform, exit statuses, stdout and stderr, structured output, and store snapshots (produced paths, derivation bytes, NAR digests, `ValidPaths` rows); `upstream_functional` now runs both engines in the same scratch root so their store paths compare. `scripts/compat-results.py` wraps the tiers, converts nextest JUnit reports and VM qualification reports into records, summarizes them, keeps result sets in `tests/compat-results/` and generates `docs/compatibility-evidence.md`, which `just compat-evidence-check` (now part of `just ci`) keeps current.
- The tests are split into `fast`, `store`, `daemon` and `system` tiers: nextest profiles run by `just test-fast`, `test-store` and `test-daemon`, and `just test-system MODE` for a qualification VM. `.github/workflows/compat.yml` runs the fast tier on pushes and pull requests and the store and daemon tiers on manual dispatch. `nix/harness-tiers.nix`, imported by the qualification module and off by default, runs the same profiles from a nextest archive inside a disposable VM.
- The reference inventory records the C and C++ library consumers on the pinned Nixpkgs: which packages link the 2.35.2 libraries, which link their own older Nix, which load into the `nix` process, and which only run the commands, with the libraries' pkg-config names, SONAMEs, headers and exported symbols. `scripts/library-consumers.nix` reproduces the input listing from the qualification lock.
- The license audit covers the files embedded since 2026-10-23 (`call-flake.nix`, `ca-specific-schema.sql`, `get-env.sh`, `config-settings.json`) and the Nix 2.3.16 test commit. A root `NOTICE` records each upstream project's revision and license, and `THIRD_PARTY.md` is regenerated from `noxi-cli`'s current closure, which contains every packaged executable. The flake package installs `NOTICE`, and its check tests for it.
- `noxi-flake` gains a `LICENSE` and a `PROVENANCE.md`; `noxi-daemon` and `noxi-eval-builtin-macros` gain a `PROVENANCE.md`; `noxi-commands` gains the LGPL `COPYING` for its copied CppNix files, and its `config.rs` no longer calls the CppNix setting metadata GPL-3.0-only. The two private test crates declare `GPL-3.0-only`.

## noxi 0.0.6 - 2026-11-19, pending publication

Publishes the evaluator performance and pure flake evaluation work. `noxi system build` now evaluates a NixOS flake in pure mode, using the evaluator store's allow list as CppNix's `allowPath` does and canonicalizing string paths before access. The evaluator enters bytecode frames directly, prints `genericClosure` trace text only when an error needs it, layers small `//` updates over large sets, skips builtin error contexts for evaluated arguments, reclaims uninterned strings by default (`NOXI_RECLAIM_STRINGS=0` restores the old policy), and stores thunks in a 40-byte cell. Locked flake inputs whose store path is already valid are no longer rehashed, derivations already in the store are not written again, and mimalloc no longer requests transparent huge pages. Evaluating a real NixOS configuration fell from 48.2 s and 5.21 GiB to 25.7 s and 3.67 GiB; CppNix 2.35.6 takes 10.1 s and 1.66 GiB.

It publishes `noxi-compat`, `noxi-store`, `noxi-eval`, `noxi-commands`, `noxi-daemon` and `noxi` at 0.0.5, `noxi-eval-builtin-macros`, `noxi-build`, `noxi-glue`, `noxi-flake` and `noxi-serde` at 0.0.4, and `noxi-system` at 0.0.5. `noxi-daemon`, `noxi-flake`, `noxi-serde` and `noxi` have no source changes of their own and move because their exact requirements change. `noxi-system` gains the native `noxi install` command. The `noxi-cli` package is renamed to `noxi`, so `cargo install noxi` installs the preview command; earlier releases remain available as `noxi-cli`.

## noxi 0.0.5 - 2026-11-17, pending publication

Publishes `noxi-daemon` 0.0.4 with `NOXI_DAEMON_IDLE_TIMEOUT`, which lets a socket-activated daemon exit when idle. It also publishes `noxi-commands` 0.0.4 with two changes: the `auto` store falls back to a per-user chroot store, and the store execution helper runs programs in a chroot when the store directory is missing. Together they let a user without root use noxi on a host without `/nix`, with no daemon. `noxi-system` 0.0.3 and `noxi-cli` 0.0.4 follow because their exact requirements on these crates change.

## noxi 0.0.4 - 2026-11-14, pending publication

Publishes the crates whose 0.0.3 publication failed (`noxi-compat` and `noxi-eval` and `noxi-store` at 0.0.4; `noxi-build`, `noxi-commands`, `noxi-daemon` and `noxi-glue` at 0.0.3) together with `noxi-flake` 0.0.3, `noxi-serde` 0.0.3, `noxi-system` 0.0.2, `noxi-cli` 0.0.3 and the new `noxi-events` 0.0.1. The 0.0.3 publication failed because the published `noxi-flake` 0.0.2 still required `noxi-glue` 0.0.2 and `noxi-store` 0.0.3, so verifying `noxi-commands` resolved two copies of the evaluator. `noxi-flake` now has its own version instead of the workspace version, and `noxi-serde` moves to 0.0.3 because its published 0.0.2 requires `noxi-eval` 0.0.3. The release carries the language compatibility work that matches all 466 active copied language fixtures, the rustc-style `noxi system` output, and `noxi explain`.

## noxi 0.0.3 - 2026-11-12

Release of the whole workspace. The seven previously published crates move to 0.0.3; `noxi-serde`, `noxi-glue`, `noxi-build`, `noxi-flake`, `noxi-daemon`, `noxi-commands` and `noxi-cli` are published for the first time under the `noxi-` names at 0.0.2; the new `noxi-system` crate is published at 0.0.1. The release carries the native `noxi flake update`, `noxi system` and `noxi snapshot` commands, the profile, `nix-env`, flake and channel compatibility work since 0.0.2, and the dependency bumps that tie each crate to the versions released together. Per-crate entries remain under `Unreleased` until they are split by version.

## noxi 0.0.2 - 2026-11-10

Patch release of the seven published crates: `noxi-hash`, `noxi-eval-builtin-macros`, `noxi-compat-derive`, `noxi-flakeref`, `noxi-compat`, `noxi-eval`, and `noxi-store`. It carries the evaluator diagnostics and arithmetic fixes, the store, build and profile work, flake reference and lock handling, and the pure-evaluation path guard that refuses symlink and `..` escapes from fetched sources. The per-crate entries below list each change under `Unreleased` until they are split by version.

## noxi 0.0.1 - 2026-10-31, publication in progress

The workspace is being published under the `noxi-` names. `noxi-hash`, `noxi-eval-builtin-macros`, `noxi-compat-derive`, `noxi-flakeref`, `noxi-compat`, `noxi-eval`, and `noxi-store` are published. crates.io rate-limited the remaining uploads. Historical `nix-rs-` entries below describe the previous package names.

| Crate | Current version | crates.io | License |
|---|---|---|---|
| [`nix-rs-cli`](#nix-rs-cli) | 0.1.1 | [published](https://crates.io/crates/nix-rs-cli/0.1.1) | Apache-2.0 |
| [`nix-rs-eval`](#nix-rs-eval) | 0.2.2 | [published](https://crates.io/crates/nix-rs-eval/0.2.2) | GPL-3.0-only |
| [`nix-rs-eval-builtin-macros`](#nix-rs-eval-builtin-macros) | 0.0.1 | [published](https://crates.io/crates/nix-rs-eval-builtin-macros) | GPL-3.0-only |
| [`nix-rs-compat`](#nix-rs-compat) | 0.1.2 | [published](https://crates.io/crates/nix-rs-compat/0.1.2) | GPL-3.0-only |
| [`nix-rs-hash`](#nix-rs-hash) | 0.1.0 | [published](https://crates.io/crates/nix-rs-hash/0.1.0) | GPL-3.0-only |
| [`nix-rs-flakeref`](#nix-rs-flakeref) | 0.1.0 | [published](https://crates.io/crates/nix-rs-flakeref/0.1.0) | GPL-3.0-only |
| [`nix-rs-compat-derive`](#nix-rs-compat-derive) | 0.1.0 | [published](https://crates.io/crates/nix-rs-compat-derive/0.1.0) | GPL-3.0-only |
| [`nix-rs-serde`](#nix-rs-serde) | 0.1.0 | [published](https://crates.io/crates/nix-rs-serde/0.1.0) | GPL-3.0-only |
| [`nix-rs-glue`](#nix-rs-glue) | 0.1.2 | [published](https://crates.io/crates/nix-rs-glue/0.1.2) | GPL-3.0-only |
| [`nix-rs-commands`](#nix-rs-commands) | 0.1.2 | [published](https://crates.io/crates/nix-rs-commands/0.1.2) | GPL-3.0-only |
| [`nix-rs-store`](#nix-rs-store) | 0.1.0 | [published](https://crates.io/crates/nix-rs-store/0.1.0) | GPL-3.0-only |
| [`nix-rs-build`](#nix-rs-build) | 0.1.0 | [published](https://crates.io/crates/nix-rs-build/0.1.0) | GPL-3.0-only |
| [`nixrs-compat-tests`](#nixrs-compat-tests) | 0.1.0 | internal, `publish = false` | none declared |
| [`nix-compat-derive-tests`](#nix-compat-derive-tests) | 0.1.0 | internal, `publish = false` | GPL-3.0 |

## nix-rs-hash

### Unreleased

- `CAHash::from_nix_hex_str` accepts base-16 and base-64 digests as well as nix32, chosen by length as CppNix's `ContentAddress::parse` does (2026-11-20).

### 0.1.0 - 2026-10-01

- Extracted Nix hash values, digest helpers, Nix base32 encoding, and their tests from `nix-compat`. `nix-compat` reexports the previous paths.

## nix-rs-flakeref

### Unreleased

- `Error::sys` words an I/O error as CppNix's `SysError` does, without Rust's ` (os error N)`. A missing path flake reference is reported with it as `getting status of "PATH": ...` (2026-12-02).
- `SuppressWarnings` drops `warn` output on the current thread while held. The flake commands use it so that the re-resolution after a lock write does not repeat lock warnings (2026-11-21).
- Expose fetcher-attribute parsing and formatting for evaluator builtins, with reference checks for common inputs and repeated query parameters. (2026-10-03).

#### Changed

- **Breaking:** `FlakeRef::Mercurial` has a required `url` field holding the transport URL without the `hg+` prefix or its `ref` and `rev` attributes (2026-10-03).

#### Fixed

- Parsing and formatting round trip for forge references with refs, revisions and hosts, transport query parameters (which stay out of the fetcher attributes and survive formatting), Mercurial and plain Git locations, explicit `file` and `tarball` types, and relative paths. A repeated query parameter keeps its first value, as CppNix 2.35.2's `decodeQuery` does, and boolean attributes accept only `1` (2026-10-03).

### 0.1.0 - 2026-10-01

- Extracted flake reference parsing, formatting, and their tests from `nix-compat`. The `flakeref` feature still exposes `nix_compat::flakeref`.

## noxi-system

### Unreleased

- `noxi system version`, `noxi system enter`, `noxi system option` and `noxi system init` replace `nixos-version`, `nixos-enter`, `nixos-option` and `nixos-generate-config`. On this NixOS host their output matched the upstream tools, apart from the extra `--json` keys of `version` and the generator name in `init`'s header (2026-11-21).
- `noxi install` replaces `nixos-install`. It prints a plan of what it writes, builds the system into the target store with the running system's store as the `auto?trusted=1` substituter, sets the system profile, copies the channel for non-flake systems, installs the boot loader through `noxi system enter`, and sets the root password on a terminal (2026-11-21).
- On noxios, `noxi system init --flake` writes a flake whose configuration imports the noxios modules, with the live image's inputs and its `flake.lock`. A system installed from it keeps noxi as its package manager; before, the stock NixOS flake installed CppNix (2026-11-21).
- The `noxi-daemon.service` and `noxi-daemon.socket` aliases of the nix-daemon units are set by `nixosModules.noxios`, because NixOS ignores the `Alias=` lines of packaged units (2026-11-21).
- New crate behind the native `noxi flake`, `noxi system` and `noxi snapshot` commands. `noxi flake update|lock` runs the shared lock algorithm in-process and reports changed, added and removed inputs; `noxi system build|test|boot|switch|dry-activate|rollback` evaluates and builds a NixOS toplevel through the in-process compatibility implementation, registers the system profile generation as `nix-env --set` does, runs `switch-to-configuration`, and reports built closure, running generation and boot default separately; `noxi snapshot list|show|diff|rollback` keeps a per-rebuild journal of source revision, lock copy, closure, generations and outcome under the state directory, and rolls back to a recorded generation with optional lock restoration. Offline integration tests use diverted profiles, activation programs and journal directories; no VM qualification yet (2026-11-12).
- `noxi system` prints cargo-style status verbs for each phase and a closing `Finished`, `Failed` or `Stopped` line with the elapsed time, and reports a failure as one rustc-style diagnostic with a stable code, notes for the phase and the resulting system state, and help. Color follows the terminal, `NO_COLOR`, `CLICOLOR_FORCE` and `TERM`. The `--json` output and the stdout report are unchanged (2026-11-14).

## noxi-events

### Unreleased

- New crate for structured operation events and their terminal rendering: a versioned event type with an emitter, null, recording, JSON and fan-out sinks and secret redaction; whole-line splitting of each activity's output; cargo-style status lines with the rustc palette; diagnostics rendered through `annotate-snippets`; and a table of stable diagnostic codes (2026-11-14).

## nix-rs-cli

The `nixrs` preview command. It evaluates pure Nix expressions and does not own a store or daemon.

### Unreleased

- The `noxi` binary dispatches `flake`, `system` and `snapshot` to `noxi-system` and drops its own mimalloc declaration, which `noxi-commands` now supplies through that dependency (2026-11-12).
- `noxi explain CODE` prints the summary and explanation of a diagnostic code (2026-11-14).

### 0.1.1 - 2026-10-01

- Depends on `nix-rs-eval` 0.2.0 so the preview reports integer-overflow and division-by-zero errors consistently in debug and release builds.
- Includes package-local README, license, and provenance notices. The command remains a pure-evaluation preview, not a CppNix replacement.

### 0.1.0 - 2026-09-29

Published to crates.io; `cargo install nix-rs-cli` installs the `nixrs` binary.

#### Added

- `nixrs eval --expr EXPRESSION` and `nixrs eval --file PATH` evaluate a pure expression and print the result, with the file path used in diagnostics. Exit status is 1 for evaluation or read errors and 2 for usage errors (2026-09-26).
- `nixrs --version` prints `nixrs 0.1.0 (preview)` (2026-09-26).
- Flake package `nixrs`, the flake's default package, and an app that runs it (2026-09-26).

#### Changed

- Evaluation deeply forces the result before printing, matching `nix-instantiate --eval --strict` and the differential runner in `nixrs-compat-tests` (2026-09-27).
- Licensed Apache-2.0, with crates.io metadata and a versioned dependency on `nix-rs-eval` (2026-09-29). The binary links the GPL-3.0 evaluator, so distributed binaries fall under GPL-3.0 terms.

## nix-rs-eval

Nix language parser, compiler and bytecode VM with the pure builtins, imported from `snix-eval`.

### Unreleased

- Calling a functor counts toward `max-call-depth`, as CppNix's `callFunction` does, so a functor that returns a new functor each time fails with `stack overflow; max-call-depth exceeded` and CppNix's trace frames instead of running forever (2026-12-04).
- Doc comments (RFC 145) are attached as CppNix's lexer and parser attach them, and `generators::request_doc_comment` returns one for a lambda or attribute position in a file source. `strip_indentation` is CppNix's `stripIndentation` and `Lambda::name` is public. Builtins can count a call with `request_add_call_depth` and set a repeated context frame with `request_builtin_context_repeated` (2026-12-03).
- `NixString::intern_order` gives the order in which short strings were first interned, which the REPL uses as CppNix's symbol order (2026-12-02).
- Empty attribute sets share one identity, like CppNix's `Bindings::emptyBindings`, so printed values show a second empty set as `«repeated»`. `removeAttrs` and `intersectAttrs` that leave nothing of nonempty sets, and literals whose dynamic names are all `null`, make sets of their own, as CppNix's nonzero-capacity builders do. `NixAttrs::as_ptr` and `Thunk::as_ptr` are public (2026-12-02).
- String coercion through `__toString`, `outPath` and nested lists is limited by `max-call-depth`; an endless chain looped forever before. The upstream `eval.sh` functional script passes (2026-11-25).
- `builtins.appendContext` prints a context key that is not a store path as CppNix prints the symbol, quoted unless it is a plain identifier (`context key '"/bad"' is not a store path`) (2026-11-21).
- Avoid recursive JSON conversion, serialization and release, and release long attribute-set chains iteratively. The two recorded deep-value crashes now return controlled errors (2026-10-03).

### 0.2.2 - 2026-10-03

#### Added

- `builtins.break`, which returns its argument, as CppNix does without a debugger (2026-10-03).
- `builtins.convertHash`, after CppNix's `prim_convertHash`: SRI, `algo:digest` and bare digests in base16, nix32 or base64, printed as `base16`, `nix32`, `base32` (with CppNix's deprecation warning), `base64` or `sri`. BLAKE3 is refused as when the `blake3-hashes` experimental feature is disabled. The evaluator now depends on `nix-rs-hash` 0.1.0 (2026-10-03).
- `ErrorKind::EvalError`, for errors CppNix reports as a plain `EvalError` with a message (2026-10-03).
- `EvaluationBuilder::experimental_features` and `experimental_feature_enabled`, the CppNix experimental features builtins consult. `builtins.convertHash` accepts BLAKE3 when `blake3-hashes` is enabled (2026-10-03).

#### Fixed

- `builtins.fromJSON` and `builtins.fromTOML` reject NUL bytes and match CppNix's integer range, timestamp feature, and errors; `builtins.sort` uses stable peeksort and propagates catchable comparator errors; `builtins.genericClosure` orders keys using Nix comparison.
- The compiler rejects duplicate static attribute bindings and embedded NUL bytes in string literals, and derivation construction rejects invalid or empty output sets.
- `EvaluationBuilder::max_call_depth` applies the configured recursion limit to `builtins.toJSON`.
- `builtins.replaceStrings` forces a replacement only when it is first used, matches an empty pattern after the last character, and rejects `from` and `to` lists of different lengths, after CppNix's `prim_replaceStrings` (2026-10-03).
- `builtins.floor` and `builtins.ceil` return an integer argument unchanged and reject a rounded float outside the integer range (2026-10-03).
- `builtins.baseNameOf` removes one trailing slash before taking the last component, so `baseNameOf "a/"` is `"a"` (2026-10-03).
- `builtins.functionArgs` gives each attribute the position of its formal argument, for `builtins.unsafeGetAttrPos` (2026-10-03).
- A lone carriage return ends a `#` comment and counts as a line break, and a carriage return, alone or before a line feed, reads as a line feed in a `"` string, as in CppNix's lexer. Indented strings and escaped carriage returns are unchanged (2026-10-03).
- `builtins.toXML` and XML output write `null` as `<null />`, as CppNix does, instead of an open and a close tag (2026-10-03).
- `builtins.appendContext` adds a context to a string that had none, and keeps an existing context (2026-10-03).
- `abort` and `throw` coerce their message weakly, as CppNix does, and propagate a `throw` raised while coercing it (2026-10-03).
- `builtins.split` advances one byte after a zero-width match, including inside multibyte input, instead of one character (2026-10-03).
- `builtins.readDir` returns entries whose names are not valid UTF-8 (2026-10-03).

### 0.2.1 - 2026-10-02

#### Added

- `Evaluation::evaluate_in_dir` evaluates code that has no file, such as an `--expr` argument, with relative paths resolved against a given directory instead of the process's current directory. Diagnostics and `__curPos` still treat the code as having no file (2026-10-01).
- `EvaluationBuilder::get_nix_path` returns the search path set so far (2026-10-01).

`nix-rs-glue` and `nix-rs-commands` require this evaluator version for these methods.

### 0.2.0 - 2026-10-01

#### Changed

- Adds public `ErrorKind::IntegerOverflow` and diagnostic code `E043`. This changes an exhaustively matchable enum, so the evaluator uses a new minor version rather than a patch release.
- Adds `Lambda::formals_ellipsis()` for callers implementing Nix function-argument behavior.
- Includes standalone provenance and the license text for bundled LGPL language fixtures.

#### Fixed

- Integer operators and arithmetic builtins return evaluation errors for overflow in debug and release builds instead of panicking or wrapping. Negating the minimum integer follows checked `0 - value`, and builtin division now rejects integer and float zero with the reference's divisor-first behavior. Full reference diagnostic rendering remains open.

### 0.1.0 - 2026-09-29

Published to crates.io.

#### Added

- Imported from `snix-eval` at the Snix revision above (2026-09-25). The library is `nix_rs_eval`. The evaluation algorithms are unchanged from Snix; the placeholder `nixVersion` string now carries nix-rs branding.

#### Changed

- crates.io metadata: description, `GPL-3.0-only` license with the GPL text included, repository link, and a versioned dependency on `nix-rs-eval-builtin-macros` (2026-09-29).

#### Known gaps

- Pure evaluation only. Without Snix's `glue` crate there is no `derivation`, `derivationStrict`, fetchers or store-aware builtins, so Nixpkgs cannot be evaluated to `.drv` paths.
- 104 of the 467 CppNix 2.35.2 language fixtures pass. `crates/compat-tests/expectations/upstream-lang.txt` records the outcome of every case.

## nix-rs-eval-builtin-macros

Procedural macros for defining `nix-rs-eval` builtins, imported from `snix-eval-builtin-macros`.

### 0.0.1 - 2026-09-29

Published to crates.io.

#### Added

- Imported from `snix-eval-builtin-macros` at the Snix revision above (2026-09-25), keeping the original author entry.

#### Changed

- crates.io metadata: description, `GPL-3.0-only` license with the GPL text included, and repository link (2026-09-29).

## nix-rs-compat

Nix formats and protocols: store paths, nixbase32, hashes, NAR, ATerm derivations, narinfo, realisations, flake references, `nix.conf` and daemon wire types.

### Unreleased

- A `.narinfo` names its `StorePath` in the configured store directory instead of always `/nix/store`, and derivation JSON that needs a disabled experimental feature fails with CppNix's message (2026-11-25).
- `log::logger::LogSink` and `set_sink` let a process replace its rendered logger: every message, activity start and stop and result goes to the sink unrendered, as CppNix's `TunnelLogger` receives them in a daemon worker. `start_activity`, `stop_activity` and `result` are public for activities another process started, such as a daemon's, and keep their ids, parents and types (2026-11-21).
- `DerivationBuilder::build_resolved` builds a resolved derivation as `tryResolve` does, setting output environment variables without the platform, builder and input checks of a new derivation (2026-11-21).
- `cppnix_json::derivation::Derivation::from_aterm` ports CppNix 2.35.2's `parseDerivation` to the full derivation model: floating, impure and text-hashed outputs and the `DrvWithVersion("xp-dyn-drv", ...)` form with nested dynamic inputs parse behind the experimental features the reference requires, with its error messages, its optional list separators, its first-output-wins and last-entry-wins duplicate rules, lexical store path canonicalisation and fixed-output hashes in any encoding. `cppnix_json::derivation_aterm::parse_store_path` is `parseStorePath` with the reference's messages (2026-11-20).
- `cppnix_json::dump` reproduces nlohmann's `json::dump()`, and `Derivation::unparse` writes structured attributes with it, so `__json` floats (`1e+100`, `1.5e-07`) and the derivation paths that hash them match the reference (2026-11-20).
- Store path names, output names and output specifications reject a first dash-separated component of `.` or `..`, as CppNix's `checkName` does (2026-11-20).
- `cppnix_json::DrvOutput::parse` and `render` read and write the 2.35.2 `<derivation path>^<output>` form with the reference's messages; the older `realisation::DrvOutput` keeps the pre-2.35 `<hash>!<output>` form (2026-11-20).
- `log::logger` implements CppNix's simple, `internal-json` and progress-bar loggers behind one activity API (`Activity`, `BuildLog`, `log`, `warn`, `log_error`) and the worker's progress counters (`WorkerGuard`, `worker_update`). `filter_ansi_escapes_width` truncates to a terminal width, and `prefix_build_logs` now follows the selected format (2026-11-21).
- `Settings::forwarded` follows CppNix for settings that need an experimental feature: one given while its feature is disabled is ignored but still forwarded with its default once a later file, `NIX_CONFIG` or flag enables the feature, and none is forwarded while its feature is disabled (2026-11-09).
- `nixcpp::settings` parses integer settings with CppNix's `K`/`M`/`G`/`T` suffixes in each setting's own C++ type and signedness, reports invalid `max-jobs` and `sandbox` values with the reference's messages, and tracks CppNix's overridden flag: settings from the system `nix.conf` are no longer forwarded to a daemon (`Settings::forwarded`) (2026-11-09).

### 0.1.2 - 2026-10-03

#### Added

- `nixcpp::settings` reads configuration as CppNix 2.35.2 does: `$NIX_CONF_DIR/nix.conf`, the user configuration files from `NIX_USER_CONF_FILES` or the XDG directories in reverse order, then `NIX_CONFIG`; `include` and `!include` relative to the including file; `experimental-features` lines before the others; `extra-NAME` appending to list settings and their defaults; aliases; settings flags (`--option`, `--NAME`, `--no-NAME`, `--extra-NAME`); ignored settings of disabled experimental features; and the reference's warnings and error messages. The table of the 134 known settings and 21 experimental features is generated from the reference inventory by `scripts/settings-table.py` (2026-10-03).

#### Fixed

- The async NAR reader rejects reuse of a node after an abandoned child or an exhausted directory, and poisons its reader tree after an error or a cancelled, partially polled directory read. The three poisoning tests that were ignored now run (2026-10-03).

### 0.2.1 - 2026-10-02

#### Added

- `store_path::downstream_placeholder`, CppNix's `DownstreamPlaceholder::unknownCaOutput`: the placeholder string for an output of a content-addressed derivation that has not been built (2026-10-02).

#### Fixed

- `cppnix_serve` is compiled only with the `daemon` feature, whose wire implementations it needs. Enabling `serde` and `wire` without `daemon` failed to compile (2026-10-02).

### 0.1.0 - 2026-10-01

#### Changed

- Renamed the package from the occupied `nix-compat` name to `nix-rs-compat`; the library remains `nix_compat`. Registry dependencies on the extracted crates and derive macro are versioned. This is the first public release of this project's implementation, not an update to upstream's crate.
- Moved Nix hash and Nix base32 implementation into `nix-rs-hash`, retaining `nix_compat::nixhash`, `nix_compat::nixbase32`, and `format_sha256!` as reexports (2026-09-30).
- Moved flake reference parsing and formatting into `nix-rs-flakeref`, retaining `nix_compat::flakeref` behind the existing feature (2026-09-30).
- Derivation ATerm parsing follows CppNix 2.35.2 instead of the 2.36.0 development rules. The five collections may appear in any order; a repeated output keeps the first entry, a repeated input derivation or environment key keeps the last, and repeated output names and input sources collapse. Input derivations may list no outputs. Every string field decodes escapes as 2.35.2 does, including store paths, output names and the platform, and raw newlines, carriage returns and tabs are accepted. Parsed derivations skip the builder's field validation. The `Unsorted`, `DuplicateMapKey`, `DuplicateInputSource`, `DuplicateInputDerivationOutputName` and `InputDerivationWithoutOutputs` parse errors are removed (2026-09-29).
- Input-addressed hashing lets the later of two input derivations with the same hash replace the earlier one's output names, as 2.35.2 does, instead of merging them (2026-09-29).
- The derivation platform, builder, arguments, environment keys and output names are byte strings. ATerm parsing and writing keep non-UTF-8 bytes and output names that a new derivation could not use, as 2.35.2 does; JSON serialisation returns an error for fields that are not UTF-8 (2026-09-29).
- `hash_derivation_modulo` and `HashDerivationModuloLookup` use `DrvHashModulo`, which keeps a fixed-output derivation's hash under its output name. A requested fixed output is masked as `out`, an empty request contributes nothing, and a missing output is an error, as in 2.35.2 (2026-09-29).

#### Added

- `cppnix_serve`, with serve 2.x value codecs, versioned build options, and client/server handshakes. Copied fixtures check exact bytes and decoded values, including the deliberately lossy 2.6 build result; real serve commands remain unimplemented.
- `cppnix_json`, with CppNix 2.35.2's JSON encodings of store paths, SRI hashes, content addresses, output specifications, and deriving paths. Nested deriving paths and `git` content addresses return `Error::Unsupported` with the experimental feature they need (2026-09-30).
- `cppnix_json::{PathInfo, NarInfo, Signature, PathInfoFormat}`: CppNix's `UnkeyedValidPathInfo` and `UnkeyedNarInfo` JSON in format versions 1, 2 and 3, including the version-1 fallbacks for a missing `version` and `storeDir` (2026-09-30).
- `cppnix_json::{DrvOutput, Realisation, UnkeyedRealisation, BuildResult}`: CppNix's realisation and build-result JSON, realisation fingerprints, and signing and verification with Nix signing keys (2026-09-30).

### Pre-publication history

#### Added

- Imported from Snix's `nix-compat` at the revision above (2026-09-25).
- BLAKE3 hashes: `NixHash::Blake3` and `HashAlgo::Blake3`, parsing and printing in the `blake3:` and SRI forms, and digesting. CppNix 2.35.2 gates these behind the `blake3-hashes` experimental feature, which nix-rs does not enforce yet (2026-09-26).
- `ValidPathInfo` can be written to the daemon wire (2026-09-27).
- `BuildResult` keeps built outputs by output name (`BuiltOutputs`, `UnkeyedRealisation`), with the string-map encoding for clients without the `realisation-with-path-not-hash` feature (2026-09-27).

#### Changed

- Derivation ATerm parsing follows CppNix's 2.36.0 development rules: outputs, input derivations, each input derivation's output names, input sources and environment keys must be strictly ascending without duplicates, and an input derivation must name at least one output. Store paths, output names and the platform may not contain escape sequences, and newline, carriage return and tab must be escaped in strings (2026-09-26).
- Derivation outputs can be deferred, and a parsed derivation may have no outputs. Verification rejects zero outputs and accepts deferred ones with a warning. Output environment variables are blanked in the masked form for every output when a derivation is built, and only where present when one is validated. Parsing no longer adds output environment variables (2026-09-26).
- Derivation outputs on the daemon wire are written with their count (2026-09-26).
- Worker protocol: `UnkeyedValidPathInfo` carries `ultimate`, signatures and CA only from protocol 1.16, and writes its NAR hash as Base16. Lengths read off the wire no longer size allocations directly (2026-09-27).
- `NixHash` ordering breaks ties on the algorithm, so equal digests of different algorithms stay distinct in ordered collections (2026-09-26).

#### Fixed

- `StorePath` ordering breaks ties on the name when two paths share a digest, as CppNix compares `<hash>-<name>`. Previously a set of input sources silently dropped one of them (2026-09-26).
- The NAR reader fails a copy whose destination accepts zero bytes instead of looping on it (2026-09-26).
- `Option<StorePath>` reports end of stream instead of an absent path, and `Option<CAHash>` reads CppNix's empty string as absent (2026-09-27).

#### Known divergences from CppNix 2.35.2

- 2.35.2 accepts the five ATerm collections in any order and resolves duplicates per collection, so the original import rejected its `hello.drv` and `firefox.drv` fixtures. Resolved in this project's first public release.
- Input-addressed hashing merged the output names of input derivations whose hashes collide, as imported from Snix and as CppNix fixed in issue #16307 after 2.35.2. 2.35.2 overwrites one of them, so such derivations could get different output paths. Resolved in this project's first public release.

## nix-rs-compat-derive

Procedural macros for `nix-compat`'s daemon wire serialisation.

### 0.1.0 - 2026-10-01

#### Added

- Imported from Snix's `nix-compat-derive` at the revision above (2026-09-25).
- Published package name is `nix-rs-compat-derive`; the library remains `nix_compat_derive`, preserving existing generated-code paths and dependency aliases.

#### Fixed

- Deserialising an enum that does not cover every protocol version now reports the uncovered version as a compile error before generating the async code that triggered a rustc internal compiler error (2026-09-27).

## nix-rs-serde

Serializes Rust values into Nix and deserializes Nix values into Rust types, imported from `snix-serde`.

### 0.1.0 - 2026-10-01

#### Added

- Imported from `snix-serde` at the revision above (2026-09-25), with local `from_value` and Rust-to-Nix serialization APIs recorded in the package provenance.
- Exposes `from_str`, `from_str_with_config`, `from_value`, `to_value`, and `to_string`; depends on `nix-rs-eval` 0.2.0 with standalone GPL/provenance notices.

## nix-rs-glue

### Unreleased

- `fetch::flake::input_names` returns the input names of a flake as `getFlake` reads them, from every registry and without locking, for shell completion (2026-12-02).
- An invalid derivation output name is reported as the name of the output's path (2026-11-25).
- Impure and restricted evaluation with a chroot store reads a path below the store directory from the host when it exists there, before the chroot store, as CppNix's union accessor does, and lists the union of a directory both have; pure evaluation still sees only the store. Import from derivation finds content-addressed outputs built through a resolved derivation (2026-11-25).
- A flake `path:` input under the store directory that a diverted store (`--store /mnt`) lacks is read from the host's store, as CppNix's `PathInputScheme` reads it, rather than from inside the diverted store. `nixos-install --flake` relies on this for inputs locked to the installer's store (2026-11-21).
- Flake locking follows the reference's `computeLocks`. Kept inputs are rebuilt from the old lock without fetching, and a refetch happens only when a follows override has disappeared. Missing-override warnings cover command-line overrides, and "does not match any input" reflects the input paths actually visited. Errors gain the `while updating the lock file`/`while updating the flake input` trace frames and accessor-specific messages for a missing `flake.nix`. A missing `--reference-lock-file` reads as empty, and `allow-dirty = false` rejects one. Relative inputs resolve lexically (2026-11-21).
- Tarballs that do not hold exactly one top-level directory keep the archive root instead of failing, an archive time of zero adds no `lastModified`, and a download prints `unpacking 'URL' into the Git cache...`. Git work-tree reads set `GIT_OPTIONAL_LOCKS=0` and no longer rewrite `.git/index` (2026-11-21).
- `derivationStrict` writes structured attributes (`__json`) with `cppnix_json::dump` instead of serde_json, so floats such as `1.5e-7` are written `1.5e-07` as by the reference and the derivation gets the reference's store path. The `noxi-compat` dependency now enables its `serde` feature (2026-11-21).
- `builtins.getFlake`, `builtins.fetchurl` and `builtins.fetchTarball` force their argument before adding their "while evaluating" context, as CppNix does, so an error thrown by the argument no longer shows that frame; `generated_fetcher_validation` matches the reference again (2026-11-21).
- Add `addDrvOutputDependencies`, `parseFlakeRef` and `flakeRefToString` store-aware builtins, and configure writable evaluator stores through shared settings. (2026-10-03).

### 0.1.2 - 2026-10-03

- Requires `nix-rs-eval` 0.2.2 for the CppNix-compatible evaluator behavior.

#### Fixed

- Derivation construction rejects an output named `drvPath` and empty output sets, and reports duplicate output names using CppNix's error text.

#### Added

- `EvaluatorStore::writable(root)` evaluates against a diverted local store under an existing absolute `root` and registers text files, copied and filtered sources, and derivation ATerm bytes with their references. Expected source hashes are checked against the captured bytes before those bytes are registered, and source filters see logical `/nix/store` paths. `EvaluatorStore::read_only(root)` reads through the same diversion without opening the database for writing. System roots and symlinked store or state directories are rejected. Outputs are not built, and import-from-derivation is not supported (2026-10-03).
- `ReadOnlyStore` is now an alias of `EvaluatorStore` (2026-10-03).

#### Changed

- `configure` adds `builtins.fetchTree` only when the builder enables the `fetch-tree` experimental feature, which `flakes` implies, as in CppNix (2026-10-03).

### 0.1.1 - 2026-10-02

- Requires `nix-rs-eval` 0.2.1 for search-path inspection and explicit-directory evaluation.

#### Fixed

- `derivationStrict` returns a `throw` from `__ignoreNulls`, `__structuredAttrs`, `args`, `outputs`, an output name, or a value nested in a structured attribute as a catchable error, so `builtins.tryEval` catches it as CppNix 2.35.2 does. It previously reported a type error and the command exited 1 (2026-10-01).
- `configure` appends the built-in `<nix/...>` files to a search path already set on the builder instead of replacing it with `NIX_PATH` (2026-10-01).

### 0.1.0 - 2026-10-01

- Adapted store-aware builtins and derivation handling from the recorded Snix glue crates. Read-only evaluation computes derivation, file, and filtered-source store paths while retaining dependencies in memory; it does not write to the store or build derivations.
- Includes `derivation`, `derivationStrict`, path and text-file handling, and embedded Nix support expressions. Network fetchers and flake evaluation remain explicitly unsupported.
- Unix-only preview with unstable APIs, versioned registry dependencies, and bundled GPL/LGPL provenance notices.

## nix-rs-commands

### Unreleased

- `nix-build --check` and `--repair`, `nix-store --realise --check` and `--repair`, `nix-store --verify --repair`, and repairs that rebuild the deriver (2026-11-25).
- `nix-build` and `nix-shell` accept store derivations, `PATH.drv!OUTPUT`, directly or through symlinks (2026-11-25).
- A `file://` cache works as `--store` for path-info, store ls, cat, dump-path, verify, sign, info and add, nix log, copy-log, instantiation and realised builds, and `nix copy --from file://` takes installables (2026-11-25).
- `nix copy` between stores no longer copies ultimate trust, and copied realisations need a trusted signature (2026-11-25).
- `nix-env` reports substitute status from caches that answer mass queries (2026-11-25).
- Modern commands accept `^outputs` for every installable, select the default outputs as CppNix does (`outputSpecified`, `meta.outputsToInstall`, else all outputs of an expression or `out` of a flake) and accept path strings with one context element. `nix build --json` works for new builds; the reference prints no build metadata there. `nix-build`, `nix-shell`, `nix run`, `nix why-depends`, `nix develop`, `nix profile` and `nix derivation show` handle floating content-addressed outputs, `nix derivation show` prints every output kind, and `nix shell` follows symlinks in its `PATH` entries and rejects those that leave the store (2026-11-25).
- The `nix-channel` download test's server runs until the comparisons end and drops a connection that is too slow to send its headers. Its 40 s limit also covered copying the reference's closure, so loaded runs lost the server (2026-11-25).
- `nix store verify`, `nix store ls`, `nix store cat` and `nix store dump-path` read paths from disk whenever the store URI resolves to a local store, so the default `auto` store works for root on NixOS as in CppNix. They used to require an explicit `--store local` (2026-11-20).
- `nix-instantiate --dry-run` computes derivation paths without writing them, as CppNix's read-only mode does, even with `--read-write-mode`. It used to be rejected as an unrecognised flag (2026-11-20).
- `nix flake lock|update|metadata` decide on writing the lock in the reference's order and under its trace frame. `nix flake lock` refuses a lock with an unlocked input, the other commands leave it unwritten and warn when `warn-dirty` is set, and an empty-diff rewrite prints `updating lock file "PATH"`. `flake prefetch` of a tarball or file reports `narHash` in `locked`. The new `reference_flake_lock` test compares 32 lock, follows, override, registry and policy cases, lock bytes included, with 2.35.2 (2026-11-21).
- `nix copy --to file://` realises derivation outputs before copying them, as `BuiltPathsCommand` does, and uploads the realisations `toRealisedPaths` collects to `build-trace-v2/<drv>/<output>.doi`, including those of content-addressed inputs read while resolving a parent. `nix-store --realise` prints content-addressed outputs known through the resolved derivation. `reference_ca_substitute` compares both commands with 2.35.2 (2026-11-21).
- `nix copy --to file://` accepts the default compression and unsigned caches, reports invalid `compression` values as a usage error, reads `secret-key` files before copying, and reports and uploads each missing path once instead of re-exporting its closure (2026-11-21).
- `nix derivation show` prints with `cppnix_json::dump`, so structured-attribute floats appear as the reference prints them (`1.5e-07`, `1e+100`). `language_boundaries` checks the `drvPath` of structured-attribute derivations with floats against the reference and against recorded paths, and `reference_nix` compares their `derivation show` output byte for byte (2026-11-21).
- `--log-format internal-json` is implemented: builds, cached outputs, failures, dependency failures, `file://` substitutions and `nix store prefetch-file` downloads print CppNix 2.35.2's `@nix` start, stop, result and msg lines, with builder `setPhase` lines as phase results and errors with `raw_msg`. `bar` and `bar-with-logs` use a port of CppNix's progress bar: on a terminal it draws the build and copy counters and the current activity, and redirected it prints like the raw logger with `NAME> ` log lines. `-Q` selects the raw logger, `nix` starts with the bar and stops it before handing the terminal to another program or printing results, and `multiline` formats are rejected as 2.35.2 rejects them. `reference_log_format` compares each case with the reference (2026-11-21).

- The store execution helper behind `nix shell`, `nix run`, `nix develop` and `nix fmt` runs programs in a temporary root of bind mounts when the logical store directory does not exist, as CppNix's `chrootHelper` does. A per-user store therefore works on a host without `/nix`. Sandboxed builds into the per-user chroot store are compared with the reference (2026-11-17).
- The `auto` store falls back to a per-user chroot store in `DATA_DIR/root` on Linux when `/nix/var/nix` and the daemon socket are missing and the user is not root, as CppNix's `resolveStoreConfig` does, with the same notice (2026-11-17).

- Pure flake evaluation reads stored `path:` inputs by name, resolves the built-in `<nix/...>` files, answers `pathExists` with false for paths it may not access, and allows `builtins.path` and `builtins.filterSource` for paths inside fetched sources, refusing others with CppNix's message. Every pure read and import is checked on its resolved path, so a symlink or `..` can no longer reach host files (2026-11-09).
- Daemon clients send only overrides through `SetOptions`, so an untrusted client on NixOS no longer prints a restricted-setting warning for every system `nix.conf` entry, and a missing `local?root=` store root is created as CppNix does (2026-11-09).

- Add diverted-store `nix-build` and selected `nix-store` operations. Build evaluation retains temporary roots, honors selected output names and creates optional permanent result roots; reference comparisons cover both output selections and six metadata/closure queries. (2026-10-03).

### 0.1.2 - 2026-10-03

- Requires `nix-rs-eval` 0.2.2 and `nix-rs-glue` 0.1.2 for the updated evaluator and derivation behavior.

#### Fixed

- `--max-call-depth` applies to recursive JSON conversion. The executable evaluates on a 64 MiB thread stack, matching CppNix's stack limit.

#### Fixed

- `nix-instantiate --eval --json` printed the JSON text as a quoted Nix string (2026-10-03).
- `nix-instantiate` no longer prints the evaluator's own lint warnings, such as unused bindings and legacy `let`, which CppNix does not have (2026-10-03).

#### Added

- `nix-instantiate` reads `nix.conf`, the user configuration files and `NIX_CONFIG` through `nix_compat::nixcpp::settings`, accepts settings flags such as `--option`, `--extra-experimental-features` and `--max-call-depth`, prints CppNix's configuration warnings, and enables the configured experimental features in the evaluator. `parse_args` takes the loaded settings. Most settings are accepted without changing behaviour yet (2026-10-03).
- `nix-instantiate` accepts `--xml` together with `--no-location` (the last of `--json` and `--xml` wins, as in CppNix), `-I` and `--include`, whose entries are searched before `NIX_PATH`, and `--show-trace` and `--no-show-trace`, which do not change the output yet (2026-10-03).
- `nix-instantiate` without `--eval` instantiates a selection that is a single derivation into an explicit diverted store given as `--store local?root=ROOT`, and prints its `.drv` path. `--eval --read-write-mode` evaluates with that store writable. Other `--store` values are rejected, `--json` requires `--eval`, and no builds or permanent roots are made (2026-10-03).

### 0.1.1 - 2026-10-02

- Requires `nix-rs-eval` 0.2.1 and `nix-rs-glue` 0.1.1 so registry builds include the corrected evaluation and builtin behavior.

#### Fixed

- `instantiate::run` resolves relative paths in `--expr` against the directory it is given rather than the process's current directory. The `nix-instantiate` binary passes its current directory, so its behavior is unchanged (2026-10-01).

### 0.1.0 - 2026-10-01

- Adds the partial `nix-instantiate --eval` command with strict/JSON output, expressions, files/stdin, attribute selection, and `--arg`/`--argstr`, backed by the read-only glue.
- Instantiation without `--eval` requires a writable store and remains unsupported. Full command/output/configuration compatibility is not qualified.
- Installing this crate provides the name `nix-instantiate`, which can shadow CppNix. Use an isolated installation prefix and an explicit executable path during development.

## nixrs-compat-tests

Internal test crate that checks the workspace crates against the CppNix 2.35.2 fixtures in `tests/nix/`. Not published.

### Unreleased

- `upstream_functional` makes its scratch roots in `NOXI_FUNCTIONAL_SCRATCH` (default `/tmp`) and refuses a directory below a `.git`, which both engines' Git discovery would find. The expectation table records the eleven scripts that now pass under both engines (2026-11-25).
- `every_protocol_version_matches_the_reference` runs with no other test alongside, as the other tests that list roots do (2026-11-25).

#### Added

- `reference_worker_wire` compares each trusted-only operation from untrusted and trusted clients, client setting overrides by name, alias and substituter URL, every operation's request truncated at several points, untrusted imports under `require-sigs = false` and `trusted-public-keys` with valid, foreign and malformed signatures, well-framed requests with malformed values, pinning seven with non-UTF-8 strings or a NUL as known differences, trusted substituters with parameters, a malformed realisation signature, builds cancelled by a disconnected client and by a SIGINT to the reference `nix-store`, a daemon restart with clients connected, and six simultaneous clients importing and building the same paths. Its daemons can be restarted in place (2026-11-21).
- `reference_worker_wire` compares the worker's `realise`, `builds` and `copy-paths` activities the daemons send, which it used to hide, and leaves out only their progress counts, which noxi does not yet count as CppNix does for `BuildPathsWithResults` with opaque paths and for repairs. Its noxi daemon takes substituter URIs (2026-11-21).
- `dummy_store_states` now passes `worker-substitution/ca-drv/store-after.json` and `issue-11928/store-after.json`: the scenarios upload the substituter's realisations to the cache and noxi's derivation goal substitutes them. `derivation_parser_extensions` expects `drv` to be accepted as an output name and as an input derivation's output, as the 2.35.2 reference evaluates `outputs = [ "drv" ]` to a `-drv` path (2026-11-21).
- `dummy_store_states` (store tier) runs the `dummy-store.cc` and `worker-substitution.cc` scenarios against a diverted local store and noxi's substitution goal from a `file://` cache, exports the store as CppNix's store JSON and compares it with the fixtures. Nine files move from gap to pass. `dummy-store/one-derivation.json` stays a gap, and the test pins the observed failure (2026-11-21)
- `reference_store`, with isolated fresh-store layout, path/NAR import and metadata, and bidirectional CppNix store checks. Five cases pass against the pinned 2.35.2 executables; broader store qualification remains open.
- `reference_hash_modulo`, which verifies derivations the 2.35.2 reference wrote for CppNix issue #16307's graph (2026-09-29).
- `derivation_parser_extensions`, which checks that non-UTF-8 fields and unchecked output names round-trip through ATerm (2026-09-29).
- `differential_eval`, which checks the comparison runner against mock executables (2026-09-29).
- `fixture_inventory` and `expectations/fixtures.txt`, which classify every file copied into `tests/nix` and fail on an unclassified fixture, a stale pattern, or a pass claim that the named test does not back (2026-09-30).
- `upstream_store_json`, which checks `nix_compat::cppnix_json` against the store-path, content-address, outputs-spec and derived-path fixtures (2026-09-30).
- `upstream_path_info_json`, which checks path-info and nar-info JSON against the values CppNix's tests construct (2026-09-30).
- `upstream_realisation_json`, which checks realisation and build-result JSON, realisation fingerprints, and signatures made with CppNix's test key (2026-09-30).
- `reference_daemon`, which runs unchanged reference clients against the reference daemon and the nix-rs daemon serving copies of one store and compares exit status, standard output and standard error (2026-10-02).
- `reference_gc`, which compares printed roots, live and dead paths, collection results and remaining paths, and specific deletions with the reference on copies of one store, and checks that a temporary root sent to the nix-rs GC socket during a collection keeps its path (2026-10-02).
- `reference_substitute`, which has the reference sign and copy a closure into `file://` caches with six compression methods and checks narinfo round trips, substitution metadata including signatures and derivers, unsigned and trusted caches, and corrupt NARs against the reference (2026-10-02).
- `upstream_lang` gives each case the configuration `common/init.sh` writes for functional tests through `NIX_CONF_DIR` (2026-10-03).
- `upstream_lang` runs `eval-*` cases through nix-rs's `nix-instantiate` with the arguments and `.flags` `lang.sh` uses, instead of the bare evaluator, and is no longer listed as an ignored test, which made `cargo nextest run` skip it (2026-10-03).
- `reference_substitute` also checks `BinaryCache::upload_closure`: a signed nix-rs upload has the same narinfo text and NAR bytes as the reference's uncompressed upload and round-trips, signatures survive key rotation, corrupt sources and failed publications advertise nothing, and the source keeps temporary roots until its handle is dropped. It checks that the same unsafe NAR URLs fail with both engines (2026-10-03).
- `reference_build`, which builds derivations the 2.35.2 reference wrote with both the reference and `nix-rs-build` in separate temporary stores and compares the outputs, `nix path-info --json` metadata, the reference's verification of the nix-rs store, a probe of the sandbox environment, and failure messages and statuses (2026-10-02).
- `upstream_derivation_options`, which reads and writes the six `derivation-options` JSON fixtures byte for byte and checks that `nix-rs-build` derives the same options, required system features, substitution and `uid-range` decisions from the eight advanced-attributes derivations as CppNix's `derivation-advanced-attrs.cc` (2026-10-02).

#### Changed

- `hello.drv` and `firefox.drv` are expected to parse and canonicalise instead of being recorded as divergences (2026-09-29).
- `differential-eval` runs both engines in a cleared environment with temporary empty configuration, a dummy store and a per-command timeout (`NIXRS_DIFF_TIMEOUT_MS`, default 20 seconds), and records timeouts in its report (2026-09-29).
- `differential-eval` records the signal that ended each run and never counts a run ended by a signal as a match, since a signal leaves no exit code and two different crashes would otherwise compare equal. Output that is not valid UTF-8 is also recorded as hex, and the report gives each executable's resolved path and SHA-256 (2026-10-01).
- `upstream_lang` records the signal that ended a `crash` case in its JSON report (2026-10-01).

### 0.1.0 - unpublished

#### Added

- ATerm derivation fixture classification against `nix-compat` (2026-09-25).
- Malformed NAR fixtures with their expected error categories, and a stalled-copy check (2026-09-26).
- BLAKE3 digest vectors and hash JSON fixtures (2026-09-26).
- Worker-protocol fixtures decoded at the version each C++ test uses, with byte-identical re-encoding (2026-09-26).
- `differential-eval` binary, which compares `nixrs eval` with a reference `nix-instantiate`; `just eval-compare-reference` runs it against the pinned CppNix 2.35.2 build and matches 10 of 10 cases (2026-09-27, 2026-09-28).
- `upstream_lang`, which runs every copied language fixture against `nix-rs-eval` in its own process and compares each outcome with a reviewed expectation table (2026-09-28).

#### Changed

- Reference moved from an unreleased 2.36.0 development commit to the CppNix 2.35.2 release. The masked-hash, valid NAR round-trip, `bad-ca-fixed-path` and `windows-store-dir` checks were removed because 2.35.2 has no such fixtures, and `hello.drv` and `firefox.drv` are recorded as divergences (2026-09-28).
- Fixtures read from `tests/nix/` instead of `tests/upstream/nix/` (2026-09-29).

## nix-compat-derive-tests

Internal trybuild tests for `nix-compat-derive`.

### 0.1.0 - unpublished

#### Changed

- Compile-error snapshots updated for the renamed crate location and the pinned nightly toolchain's diagnostics (2026-09-25 to 2026-09-27).

## nix-rs-store

### Unreleased

- `BuildMode`, `Store::build_paths_with_mode`, `repair_path`, `query_all_valid_paths`, `nar_from_path`, `query_substitutable_paths` and the realisation methods; `LocalStore::verify_store` takes a repair callback (2026-11-25).
- `secret-key-files` sign paths and realisations, and their public keys are trusted; a read-only store reports paths it has without writing (2026-11-25).
- `BinaryCache` adds NARs, build logs and signatures, lists its paths, and honors `local-nar-cache` (2026-11-25).
- `Store` gains `known_derivation_outputs` and `read_build_derivation` (2026-11-25).
- A local store substituter answers realisation queries from its database, as CppNix's `LocalStore::queryRealisationUncached` does, so content-addressed outputs are substituted from `auto?trusted=1` or `local?root=DIR&trusted=1` without being built. A source database without the content-addressed schema has no realisations. Copying from a local store substituter names the destination, `copying path '...' to 'local://'`, with `local://` as the source in the activity fields, as `makeCopyPathMessage` does for a `local` shorthand source. `reference_ca_substitute` compares a substitution from a local store with 2.35.2 (2026-11-21).
- A substitution's `copy-path` activity names the destination store as CppNix's `LocalStoreConfig::getReference` renders it: `local://` when the store was named with query parameters (`local?root=DIR`) and `local` otherwise, such as a bare path or the default store. `LocalStoreConfig::has_params` and `human_uri` record it, and the commands set it from the store URI. `BinaryCache::transfer` returns a cache's transfer settings, and a substituter with a scheme no store knows fails with the reference's `don't know how to open Nix store with scheme '...'` (2026-11-21).
- A local store (`auto`, `local` or `local?root=DIR`) works as a substituter, as in CppNix, so `nixos-install`'s `--extra-substituters "auto?trusted=1"` copies paths from the running system's store into the target instead of rebuilding them. The store is opened read-write when its state directory is accessible, as CppNix's `auto` is, and read-only otherwise. Its priority is 0 and it wants no mass queries, copied paths lose `ultimate` as in `copyStorePath`, and unsigned input-addressed paths need `?trusted=1`. The `priority` and `want-mass-query` URI parameters now override a binary cache's `nix-cache-info` (2026-11-21).
- `BinaryCache::query_realisation` and `upload_realisation` read and write 2.35.2's `build-trace-v2/<drv>/<output>.doi` realisations. `Store::deep_query_partial_derivation_output_map` answers `deepQueryPartialDerivationOutputMap`, falling back to the partial map. `LocalStore::read_derivation` and `read_build_derivation` report malformed files with the reference's `error parsing derivation '<path>': ...` message and disabled features with its experimental-feature error, instead of the parser's debug form (2026-11-21).
- A local store that rejects a derivation without outputs reports "must have at least one output", the reference's message, instead of "no outputs defined" (2026-11-21)
- A binary cache's priority defaults to 0, as `StoreConfig::priority` does in 2.35.2, rather than 50, so a cache whose `nix-cache-info` sets `Priority` is tried after caches that set none (2026-11-21).
- HTTP cache requests follow `FileTransferSettings`: transient failures (connection errors, HTTP 408, 429 and most 5xx) are retried `filetransfer-retry-attempts` times with the reference's exponential backoff, `Retry-After` floor and optional jitter, each retry warned as `...; retrying in N ms (attempt k/n)`. Errors use curl's wording (`Could not connect to server (7) Failed to connect to HOST port PORT after N ms: ...`) and include a short response body. `connect-timeout` bounds connecting, the `retry-*` cache URL parameters override the global settings, 410 reads as a missing file, and an HTTP cache without `nix-cache-info` is refused as `does not appear to be a binary cache`. `BinaryCache::open_with` takes these settings (2026-11-21).
- Binary cache uploads follow `BinaryCacheStoreConfig`: `xz` is the default compression, and `lzma`, `compression-level`, `parallel-compression`, `write-nar-listing`, `index-debug-info`, `secret-key`, `secret-keys`, `priority` and `want-mass-query` URL parameters are read, with the reference's `unknown setting` warning for others. xz and lzma go through the system liblzma, bzip2 uses level 9 and zstd writes 16 MiB frames with up to four workers, so xz, lzma, bzip2, zstd and uncompressed uploads are byte-identical to CppNix's. Unsigned uploads are allowed, the cache's `nar`, `build-trace-v2` and `log` directories are created as on open, an existing NAR is kept, and no lock file is left beside the narinfo. `BinaryCache::upload` publishes one path whose references are already cached (2026-11-21).
- Substitution from a binary cache reports CppNix's `substitute` and `copy-path` activities and the worker's substitution counts, and a cache's first narinfo query for a path reports `query-path-info` (2026-11-21).

- `unix_socket::connect` and `bind` handle paths longer than `sun_path` as CppNix's `bindConnectProcHelper` does, from a child in the socket's directory; the garbage collector's roots socket and its clients use them (2026-11-09).
- `add_perm_root` creates the directories up to a permanent root (`gc::make_root_symlink`), as Home Manager's first activation requires, and `LocalStoreConfig::diverted` creates a missing absolute root outside `/nix` (2026-11-09).

- Add NAR-hash inode deduplication and streamed compressed build-log imports, plus diverted-root validation and shared local-store settings. (2026-10-03).

- `BinaryCache::upload_closure` exports a path and its references to a `file://` cache as uncompressed NARs with signed narinfo files, publishing references first. NAR bytes are checked against the source's metadata before signing, existing signatures are kept when keys rotate, temporary files are not left behind, the root is advertised only after its closure, and the source holds temporary roots for the uploaded paths. HTTP destinations and read-only sources are rejected (2026-10-03).
- `BinaryCache::nar` refuses a narinfo `URL` in a `file://` cache that is absolute or has `.` or `..` segments, as CppNix does (2026-10-03).
- `LocalStore::verify_store` takes a log callback and reports CppNix's progress and error messages at their verbosity levels, checks the hashes of `.links` entries with `check_contents`, and reports filled-in NAR sizes (2026-10-02).
- `LocalStore::add_indirect_root` and `add_perm_root` create `gcroots/auto` links and permanent roots as CppNix does, and `CachedPath` carries the narinfo `FileSize` (2026-10-02).
- `gc` implements garbage collection after CppNix 2.35.2's `gc.cc`: roots under `gcroots` and `profiles` with indirect and stale `auto` links, live processes' temporary roots (removing stale files), runtime roots from `/proc`, the `keep-outputs` and `keep-derivations` closure rules, deletion of referrers before references under the exclusive `gc.lock`, `max-freed`, `.links` cleanup, and a `gc-socket/socket` server so clients of either implementation can add temporary roots during a collection. `collect_garbage` returns live or dead paths, deletes dead or specific paths, and reports freed bytes as CppNix estimates them (2026-10-02).

### 0.1.0 - 2026-10-02

- `binary_cache::BinaryCache` reads `file://`, `http://` and `https://` binary caches (HTTP through `ureq` with rustls; 404 and 403 mean a missing file, as in CppNix): `nix-cache-info` (rejecting a cache for another store directory), narinfo files, and NARs compressed with none, xz, bzip2, zstd, gzip or brotli. `LocalStore::substitute` substitutes a path and its references in cache priority order after CppNix's `PathSubstitutionGoal`, skipping copies not signed by a trusted key unless the cache has `trusted=1`, and imports each NAR with its hash and size checked (2026-10-02).
- `LocalStore::create_temp_dir_in_store` and `ca_hash_of` are public, for the build engine (2026-10-02).
- First registry release of the local-store preview with the schema-10 SQLite layout, validity/reference metadata, path registration, NAR import/export, canonicalization, and store locks.
- Two local unit tests and six isolated local-store comparisons pass, along with selected cache-substitution comparisons. Garbage collection, full cache behavior, daemon ownership, concurrency/crash recovery, and full existing-store downgrade qualification remain open.
- Every `LocalStore` handle to one store in a process appends to the same `temproots/<pid>` file. A second handle used to delete and recreate it, which hid the first handle's temporary roots from the garbage collector. Dropping the last handle now also removes the file, as CppNix's `~LocalStore` does (2026-10-01).

## nix-rs-daemon

### Unreleased

- `BuildPaths`, `BuildPathsWithResults` and `BuildDerivation` check builds, and `VerifyStore` repairs paths for trusted clients (2026-11-25).
- A worker cancels its builds when its client hangs up, as `processConnection`'s `MonitorFdHup` does: a thread waits for `POLLHUP` on the connection (or on standard input under `--stdio`), and the builders of `BuildPaths`, `BuildPathsWithResults` and `BuildDerivation` are killed and reaped, their output locks released, and the worker exits without reporting the interrupted operation. A client that only shuts down its writing side keeps its operation running, as in the reference. Substitutions are not cancelled yet (2026-11-21).
- Authorization follows `daemonLoop` more closely: a connection whose peer credentials cannot be read is dropped instead of stopping the daemon, a refused connection is logged as `while processing connection: user '...' is not allowed to connect to the Nix daemon`, accepted connections are logged as `accepted connection from pid ..., user ...`, with `<unknown>` for both when a trust override skips the peer, and the socket daemon serves from `/` (2026-11-21).
- Untrusted `SetOptions` accepts `timeout`, `max-silent-time`, `build-poll-interval`, `connect-timeout` and an empty `builders` by name only; the aliases `build-timeout` and `build-max-silent-time` are restricted, as in the reference. A client's substituter is trusted when, parsed as a store reference, it equals a configured one, with its parameters in any order, or does once a slash is added to its authority; a URL with a slash the configured one lacks is ignored with the reference's warning (2026-11-21).
- A request cut short by the client is reported as `unexpected end-of-file`, twice when it ends before the operation started, as `processConnection` reports it, instead of closing the connection silently. Framed uploads (`AddToStore`, `AddToStoreNar`, `AddMultipleToStore`, `AddBuildLog`) take the data that arrived when the connection ends before the closing frame and log `error (ignored): unexpected end-of-file` as `~FramedSource` does, so an upload missing only its closing frame succeeds, and a dump cut short fails with `end of string reached`. A worker whose request failed before it could reply now exits normally after reporting it (2026-11-21).
- Signatures read from the wire (`AddToStoreNar`, `AddMultipleToStore`, `AddSignatures`, `RegisterDrvOutput`) are parsed as `NAME:BASE64`, with the reference's `signature is corrupt` and `invalid character in Base64 string` errors. A malformed signature used to be stored and later split at its spaces (2026-11-21).
- Booleans read as `readNum<bool>` (`VerifyStore`, `CollectGarbage`, `AddToStore`, `AddToStoreNar`, `AddMultipleToStore` and path infos) accept only 0 and 1, with the reference's `serialised integer N is too large for type 'b'`; the `SetOptions` fields and the substitute flag of `QueryValidPaths` are `readInt`s. Build modes other than 0, 1 and 2 are `Invalid build mode`. `QueryValidPaths` with substitution runs `queryMissing` with its `querying info about missing paths` activity even without substituters, as `substitutePaths` does (2026-11-21).
- `tests/authorization.rs` runs the reference and noxi `nix-daemon` executables with the same `nix.conf` on their own sockets and compares, for the user running the tests, the trust each reports or its refusal and log line under `trusted-users` and `allowed-users` by name, `@group` for the primary and a supplementary group, `*`, unknown names and groups and empty lists, `build-users-group` set to the primary or a supplementary group, and the trust override flags on the socket, plus the socket's mode and the reference client's report against each daemon (2026-11-21).
- The daemon client keeps the daemon's activities: `processStderr` hands each `STDERR_START_ACTIVITY`, `STDERR_STOP_ACTIVITY` and `STDERR_RESULT` (every result kind, with integer and string fields kept apart) to the process's logger with the daemon's ids, parents, types and levels, and prints `STDERR_NEXT` as `printError`, so `--log-format internal-json` and `bar` render a daemon's builds, substitutions and downloads as CppNix's client does. It used to print activities as `text...` lines and drop results other than build log lines (2026-11-21).
- The daemon sends the activities and results of its work: each connection installs its `TunnelLogger` as the process's log sink (one pending queue and one writer shared with the operations' own messages, and CppNix's 1.20 gate), so the worker's `realise`, `builds` and `copy-paths` progress, `build` activities with log lines and phases, `substitute`, `copy-path` and `query-path-info` activities and warnings reach the client. `BuildPaths` runs the local backend's worker, which logs a failed input another build waits on and fails its dependents with `1 dependency failed`; `BuildPathsWithResults`, `BuildDerivation`, `EnsurePath` and substituting `QueryValidPaths` run under the worker's activities; `SetOptions` sets the worker's verbosity, as CppNix's daemon does. A repair's path check reports `path '...' is corrupted or missing!` as `printError` does, without a `warning:` prefix. `reference_daemon_log_format` compares all four client and daemon pairings with 2.35.2 (2026-11-21).
- The daemon opens its substituters through `noxi_build::backend::open_substituters`, the builder's code path, so they use the configured `connect-timeout`, `filetransfer-retry-*` settings and per-cache `retry-*` parameters, and the store's narinfo cache TTLs. As CppNix's `getDefaultSubstituters` does, each connection opens them when an operation first needs them, and one that cannot be opened is logged as the reference's warning (the error, such as `warning: don't know how to open Nix store with scheme 'foo'`, instead of `warning: disabling substituter '...': ...`) and skipped. Configured substituters stay trusted for untrusted clients whether or not they open. A client's `substituters` or transfer settings reopen them. `DaemonSettings::substituters` now holds the URIs (2026-11-21).
- The daemon asks its substituters in priority order, as CppNix does (2026-11-21).
- A substituter that cannot be opened, such as `cache.nixos.org` on an offline machine, is reported and skipped, as in CppNix. Previously the daemon exited at startup, or refused a client's options, so an offline NixOS boot crash-looped `nix-daemon.service` until systemd's start limit. Untrusted clients may still name a configured substituter that could not be opened (2026-11-20).

- `NOXI_DAEMON_IDLE_TIMEOUT` lets a socket-activated daemon exit with status 0 after the given number of seconds with no connection and no live worker. The service manager reactivates it for the next client. A self-bound daemon ignores the variable, and an invalid value is an error (2026-11-17).

- The daemon socket and its clients work at paths longer than `sun_path`. A connection refused during the handshake is reported as CppNix reports it, and the store is named `daemon` only for the default socket (2026-11-09).
- The daemon client creates the directories up to a permanent root before registering it, matching `IndirectRootStore::makeSymlink` (2026-11-09).

- Add a standalone diverted-store daemon, per-connection client settings, worker version 1.39, substitutable-path query handlers, optimisation and trusted framed build-log uploads. Reference comparisons cover client build cores, optimisation and log uploads; dedicated substitution-query wire comparisons and three further operations remain open (2026-10-03).

- Garbage collection, NAR imports, signatures and verification over the daemon: `CollectGarbage` with and without the `delete-dead-specific-referrers` feature, sending the collector's progress lines to the client as they happen; `AddToStoreNar` and `AddMultipleToStore`, which check signatures unless a trusted client asks otherwise and clear `ultimate` as CppNix does; `AddSignatures`; and `VerifyStore`, which refuses repair for untrusted clients and does not repair yet. `DaemonSettings` gains `gc_keep_outputs` and `gc_keep_derivations` (2026-10-02).
- Builds and store writes over the daemon: `AddToStore` (text, flat and recursive content addresses from a framed source), `AddTextToStore`, `AddIndirectRoot`, `AddPermRoot` for trusted clients, and `BuildPaths` and `BuildPathsWithResults`, which realise through `nix-rs-build` and report each build as an `actBuild` activity with one `resBuildLogLine` result per output line. Failed builds end their error with the log tail, as a CppNix daemon worker's do (2026-10-02).
- New crate: a Nix daemon library that speaks CppNix 2.35.2's worker protocol over a Unix socket. It performs the 1.38 handshake with feature negotiation, reports trust from peer credentials with `trusted-users`, `allowed-users` and `build-users-group`, forks a process per connection, sends log lines and structured errors on the stderr channel, applies `SetOptions` with CppNix's restricted-setting warnings for untrusted clients, and implements the path, referrer, deriver, derivation-output, validity, hash-part, temporary-root, root-listing, NAR and missing-path queries. Builds, imports, GC and permanent roots are not implemented yet, and there is no `nix-daemon` binary (2026-10-02).

## nix-rs-build

### Unreleased

- Builds take a `BuildMode`: `Check` compares a rebuild with the registered outputs, and `Repair` restores damaged paths of an output closure from substitutes or by rebuilding. `LocalBuilder::with_repair` is replaced by `with_mode` (2026-11-25).
- Unsandboxed builds write outputs whose paths are present to scratch paths and rewrite their hashes, so a derivation can be rebuilt when only some outputs are valid. Fixed outputs are copied out of the builder's reach before they are hashed (2026-11-25).
- `keep-failed`, `diff-hook` and `post-build-hook` take effect, and built paths and realisations are signed with `secret-key-files` (2026-11-25).
- `cache_store::CacheStore` is a `file://` binary cache as a store (2026-11-25).
- Registering a floating content-addressed output replaces leftovers at its path that are not a valid store path (2026-11-25).
- Write the build directory cleanup mode in octal, which clippy rejected (2026-11-25).
- `backend::Worker::cancelled` cancels the worker's builds when the flag becomes true, which the daemon sets when its client hangs up (2026-11-21).
- `backend::Worker` is the local worker of one `buildPaths` call on a borrowed store, settings and substituters, which the local backend and the daemon's `BuildPaths` both run; `backend::announce_goals` and `backend::BuildLogs` (with `repairing` for `repairing outputs of` activities) are public so the daemon's other build operations report the same goal progress and build activities (2026-11-21).
- Substituters are asked in priority order, as CppNix's `getDefaultSubstituters` sorts them, keeping the configured order among equal priorities. They used to be asked in configured order, so `--extra-substituters "auto?trusted=1"` (priority 0) came after cache.nixos.org (40), and an install fetched paths from the network that the running system already had (2026-11-21).
- Derivation goals substitute content-addressed outputs through realisations, as `DerivationGoal::haveDerivation` does: an output without a known path is looked up in the substituters' build traces, its path substituted and the realisation registered; otherwise the inputs are realised, the derivation is resolved with the reference's `resolved derivation` activity, and the resolved derivation is tried the same way and written only when it is built. `queryMissing` asks substituters for realisations of unknown outputs, the scheduler applies the same substitution before expanding inputs, a requested derivation built in the worker's ordered pass is not realised a second time, and a failed input no longer makes a floating parent fail to parse. `local::resolve_derivation` and `local::deep_query_output` expose `tryResolve` and `deepQueryPartialDerivationOutput` (2026-11-21).
- A substituter that cannot be opened is reported as CppNix's `getDefaultSubstituters` reports it, as a plain warning of the error with continuation lines indented, and HTTP substituters use the configured transfer and retry settings (2026-11-21).
- `LocalBackend::build_paths` runs as CppNix's worker for the loggers: `realise`, `builds` and `copy-paths` activities with the progress the goals report, one `build` activity per derivation whose output arrives as log lines, builder `@nix` messages handled as `handleJSONLogMessage` does, and intermediate failures logged through the logger. A carriage return now truncates the line it rewinds, as `BuildLog::flushLine` does (2026-11-21).

- Under a root daemon, sandboxed builders run as a member of `build-users-group` (`nixbld` by default) locked under `STATE_DIR/userpool`, as CppNix's `SimpleUserLock` does: the sandbox user maps to it, it owns the build directory, builder files and terminal, the chroot store is owned by root and the build group, its processes are killed before and after the build, and outputs it does not own are rejected. Previously such builders ran as host root and owned their bind-mounted inputs (2026-11-09).
- Apply shared build settings, honor substitution and fallback decisions, and reject local builds when max-jobs is zero. Execution remains sequential (2026-10-03).

- `LocalBuilder::realise_with_events` reports each build's start, output and end as `BuildEvent`s (2026-10-02).
- `missing::query_missing` follows CppNix's `queryMissing`: which paths realising some derived paths would build, substitute or not find, with download and NAR sizes (2026-10-02).
- `LocalBuilder` realises only the outputs a derivation uses from each input derivation, and `realise_outputs` realises the named outputs of a derivation (`drv^out,dev`). Previously every output of every input had to be valid, so a garbage-collected `dev` or `man` output caused the whole input to be rebuilt (2026-10-02).

### 0.1.0 - 2026-10-02

- First registry release of the experimental local builder, with versioned dependencies on `nix-rs-store` 0.1.0 and `nix-rs-compat` 0.1.1. The tested development target is x86_64-linux; this is not a complete build-engine or sandbox-security qualification.
- `LocalBuilder::with_substituters` tries configured binary caches for missing outputs and inputs before building. Complete substitution/fallback and build-engine behavior remains unqualified.

- Builds write their output to `LOGDIR/drvs/XX/REST.bz2`, or uncompressed with `compress-build-log = false`, unless `keep-build-log` is off, so `nix-store -l` reads the logs nix-rs writes. A failed build lists its outputs sorted by path and, with `show_log_tail`, ends with the last `log-lines` lines of output as CppNix's `nix build` does, leaving out `@nix` messages and text overwritten by a carriage return (2026-10-02).
- `LocalBuilder` builds derivations with structured attributes. `structured` writes `.attrs.json` with nlohmann's compact formatting, sorted keys and float notation, and `.attrs.sh` with CppNix's rules, including its conversion of numbers through `float` and 32-bit `int`. `exportReferencesGraph` entries become path-info JSON with closure sizes, and `outputs` maps each output to its path (2026-10-02).
- `local::LocalBuilder` realises a derivation in a local store, building its input derivations first, following CppNix 2.35.2's `DerivationBuildingGoal`, `DerivationBuilderImpl` and `ChrootLinuxDerivationBuilder`. It computes the input closure, locks and temporarily roots the outputs, removes invalid leftovers, builds the reference environment (including `passAsFile`, `exportReferencesGraph` and output placeholders), runs the builder in the sandbox with only the input closure visible, and then canonicalises, scans, orders and registers the outputs with the derivation as deriver. Fixed outputs are checked against their content address, and a mismatched output is kept under its actual path as CppNix does. `checkOutputs` size and reference rules apply. Builds without a sandbox, `builtin:` builders and floating content-addressed outputs are rejected (2026-10-02).
- The crate became a workspace member with a library entry point before `LocalBuilder` connected the sandbox to the local build path. Scheduling across concurrent or remote builders remains unimplemented (2026-10-02).
- `options::DerivationOptions` follows CppNix 2.35.2's `DerivationOptions<Inputs>`: it is generic over `StorePath` and `DerivedInput` inputs, reads `__sandboxProfile` and `__darwinAllowLocalNetworking`, maps content-addressed placeholders to the input outputs they stand for when `ca-derivations` is enabled, names a derivation's own outputs as `DrvRef::Output`, returns the warnings CppNix prints for top-level attributes that structured attributes ignore, and reads and writes CppNix's JSON form. `try_resolve`, `get_required_system_features`, `substitutes_allowed` and `use_uid_range` match their CppNix counterparts (2026-10-02).
- Saves draft build-option parsing, reference scanning, settings, seccomp, and Linux sandbox helpers. Until 2026-10-02 the crate had no entry point and was not in the Cargo workspace.
- Initial draft fixes were checked in a separate scratch crate before real sandbox builds were connected. The builder closes its inherited copy of the PID pipe's write end, which kept the parent's read to EOF waiting while the builder waited for the parent. A seccomp rule whose architecture or syscall number does not match skips to the next rule instead of returning `EPERM`, which denied every syscall; a test runs the filter program without installing it. The builder is killed and reaped on every error return after it starts. Reference scanning finds a hash split across more than two short writes (2026-10-01).
