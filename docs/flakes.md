# Flake operation library

The `noxi` command enables the modern interface and standard flakes by default. Existing `flake.nix` projects keep their ordinary `flake.lock` and installable syntax. `noxi flake init` and `noxi flake new DIR` default to [standalone `devenv.nix` projects](development-environments.md#standalone-projects). The separate `nix` compatibility executable keeps its reference feature gates and template defaults.

Noxi does not emit dirty Git tree warnings, including when `warn-dirty` is enabled. Dirty source contents and revision metadata are still recorded, and `allow-dirty = false` still rejects dirty trees. The `warn-dirty` setting remains accepted for command compatibility.

`noxi-flake` provides operations for the `nix` command owner. It adds no executable or command-line parser. Its evaluator operations run inside an existing evaluator generator and take that generator's `GenCo`; the caller owns the evaluator, feature settings, fetch configuration and store. Use `noxi_glue::configure` with `flakes` enabled before evaluating. The `operations.rs` integration tests show a builtin callback that invokes each operation.

| Entry point | Result and effects |
|---|---|
| `lock(store, co, reference, options)` | Returns `LockedFlake` without writing the checkout's lock file. Reuses unchanged entries. |
| `update(store, co, reference, options)` | Updates `options.update_inputs`; when that set is empty, recreates all input locks. |
| `LockedFlake::write_lock_file(path)` | Atomically writes version-7 JSON with the reference's two-space layout and final newline; preserves an existing file's permissions and skips identical contents. |
| `metadata(store, locked)` | Returns original/resolved/locked references, description, source metadata, source path, lock graph and the supported metadata fingerprint as JSON. It does not evaluate outputs. |
| `show(store, co, locked, options)` | Returns `ShowResult { json, warnings }` for conventional output namespaces. Options select the local system, all systems and legacy packages. Unknown outputs are reported without forcing their values. |
| `check(store, co, locked, options)` | Validates conventional outputs and returns derivation paths, local check build targets, omitted systems and warnings. With `build = true`, realizes local-system checks through the selected store owner. With `build = false`, only evaluates. |
| `archive(store, locked)` | Returns the recursive source-path/input JSON. Copies fetched sources when the selected evaluator store is writable. A read-only evaluator computes source paths without registering them. Follows edges are omitted and relative inputs have no separate source path. |
| `prefetch(store, reference)` | Requires a writable store, fetches and registers the source, and returns `storePath`, `hash`, `original` and `locked` JSON. It does not require `flake.nix`. |
| `LockedFlake::evaluate(store, co)` | Calls the pinned `call-flake.nix` helper and returns the lazy flake result, including `outputs`, `inputs`, `sourceInfo` and self attributes. |

`LockOptions::update_inputs` contains input paths as vectors of names, such as `["tool", "nixpkgs"]`. `override_inputs` maps those paths to replacement reference strings. Replacements resolve against the fetch configuration's working directory, can override registry resolution, and keep the declared original reference in the resulting lock. Overrides remain sticky when the lock is written. `recreate` discards old lock choices. `allow_unlocked` controls whether new unlocked input entries can be computed; when absent, it follows the evaluator's pure-mode setting. `builtins.getFlake` also rejects an unlocked root in pure mode.

Configure fetching with `FetchConfig` before starting evaluation. It accepts an explicit cache directory, `offline`, registry overrides, fetch settings and `Rc<dyn http::Client>`. HTTP clients receive method, URL, headers and body and return status, headers, effective URL and body. An injected client controls forge APIs, archives and LFS requests. Git transport uses Git's transport implementation and persistent `gitv3` cache. All default tests use temporary local data or injected responses.

For writable operations, use `EvaluatorStore::with_store` with the caller's local build backend or daemon owner and its diverted store directory. `EvaluatorStore::writable` registers paths but has no build engine. It can prefetch and archive; fresh check builds need an owner implementing `Store::build_paths`. The tests use `LocalBackend` in isolated temporary stores and verify the check output bytes. No operation selects or writes the host's system store on the caller's behalf.

The library returns `ErrorKind`; the command owner renders it and chooses exit status and trace policy. Show/check warnings are returned as strings. Fetcher warnings continue through the existing fetcher warning handler. The command integration below supplies a bounded subset. Command text output, progress activities, destination-store archive copying, repair/keep-going handling, evaluation-cache behavior and the remaining command flags still require integration. IFD policy must be configured on the evaluator store by the caller; the complete per-output CppNix policy has not been qualified here.

The current differential tests cover path and pinned Git metadata/prefetch JSON, repeated registry metadata, initial/selective/full locks, archive JSON with relative/follows/non-flake inputs, show JSON with system omission and conventional output types, a realized check derivation, and selected schema error messages. Path, clean revision and dirty Git worktree fingerprints match the differential fixtures. A dirty worktree fingerprint hashes changed tracked files as NARs and records deleted paths. CppNix omits the fingerprint for dirty worktrees with submodules. Every legacy/Hydra/overlay edge case, contextual-string rejection, source positions, malformed JSON types and the full upstream flake suite remain open. See [verification](verification.md) and the [compatibility matrix](compatibility-matrix.md); this API does not close the overall flake compatibility gate.

## Import from derivation in flake output inspection

`nix flake show` defaults to disabling import from derivation. When a package, check, development shell, Hydra job or legacy package needs a disabled import, inspection reports the omission and continues with sibling outputs. JSON records that output as `{}`. An explicit `--allow-import-from-derivation` lets the evaluation build the import.

## Root flake configuration

Modern flake commands read `nixConfig` from the root flake before resolving its inputs. Settings such as `flake-registry` and the lock commit summary apply by default. Other settings require `--accept-flake-config`, a saved trust decision, or approval at an interactive prompt. In noninteractive use, an untrusted setting emits a warning. Path-valued settings are copied individually to the store. This gives an accepted `post-build-hook` a stable path for local builds even when unrelated files in the flake change.

## Modern command integration, 2026-11-09

`noxi-commands` now calls this library for `nix flake lock`, `update`, JSON `metadata`, JSON `archive`, JSON `prefetch`, JSON `show`, and `check`. `update` accepts input names and `--flake`; selected overrides and updates use the same graph resolver. Local path and `git+file` roots have atomic lock-file writes, `--no-write-lock-file` suppresses them, and `--no-update-lock-file` refuses required changes. An input-free flake does not acquire an empty lock file. The CLI explicitly permits unlocked root resolution, while the default pure `builtins.getFlake` policy remains unchanged. Dirty fingerprints, complete lock-change diagnostics, remote-root lock effects, alternate lock-file paths, registry rewrites from CLI flags, clone/init/new/prefetch-inputs and text-format metadata/archive/show remain incomplete.

Modern eval/build/shell/run/develop/print-dev-env installables select conventional packages, legacyPackages, apps and devShells for the configured system, then explicit root attributes. Pure command source access uses the fetched-tree set, including sources registered in writable stores; it does not enable general host filesystem reads. This bounded pure-source support still rejects pure `builtins.path`, `filterSource` and storePath, and does not qualify complete IFD/source-path policy. Deprecated default output aliases, mixed store/flake installables, output specifications such as `^dev`, complete missing-attribute diagnostics and the full upstream command suite remain open.

Modern `nix` accepts `#! nix` directives in scripts, including scripts outside a flake. The directives can span comments and use double-backtick quoting for inline expressions. Relative flake references, `--expr` source paths and `--file` resolve from the script directory. The child command receives the script path and its original arguments.

Development commands can retain their environment output with `--profile`. With flakes enabled, `develop` looks up `bashInteractive` from the selected flake's locked `nixpkgs` input. If the installable has no flake input named `nixpkgs`, it uses `flake:nixpkgs` through the registries. It falls back to `bash` if the selected flake cannot provide an executable. Fallback diagnostics are not yet reference-identical. `--redirect`, full interactive shell/signal behavior and complete profile lifecycle qualification remain open. The existing `nix profile` command family is separate and remains unsupported.

`reference_flake_cli` compares metadata/archive/show JSON values, inputful lock bytes, forbidden updates, no-write overrides, input-free update/check behavior and pure explicit/default output selection with CppNix 2.35.2. `reference_develop` compares environment-profile links and environment JSON, and compares status/stdout for flake package builds, shell/run, print-dev-env and develop with an offline shell fallback. A separate local-registry fixture verifies that the interactive shell is built in the selected diverted store. Execution comparisons accept the matching namespace refusal when the host cannot execute inside a diverted store; those outcomes are not successful command execution evidence. Full command qualification and system/VM qualification remain open.

## Command inventory follow-up, 2026-11-09

The pinned inventory is `tests/reference-inventory/cli.json`, generated from CppNix 2.35.2 at `2c73b59`. The corresponding implementation oracle is `src/nix/flake.cc`, `src/nix/flake-prefetch-inputs.cc`, `src/libcmd/installables.cc`, `src/libflake/flake.cc`, `src/nix/nix-channel/nix-channel.cc`, and `src/nix/prefetch.cc` in the pinned official source checkout. The following records implementation and measured cases separately. It does not close the MVP gate.

| Command | Implemented and compared in this follow-up | Remaining work |
|---|---|---|
| `flake show` | Text tree with exact ANSI bytes, JSON, evaluation activity order, omission warnings, `--legacy`, `--all-systems`, configured system selection, lazy unknown output values and package descriptions in text mode | Partial text emitted before evaluation errors, IFD omission rendering, all legacy/Hydra recursion and schema diagnostics |
| `flake metadata`, alias `info` | Existing JSON/text and deprecated `info` alias plus input timestamp rendering; command-local `--override-flake` and `--inputs-from`, including retained final input attributes | Every metadata tree variant, inherited evaluation flags and source-position errors |
| `flake lock`, `update` | Compare semantic old/new lock graphs rather than checkout file existence, exact creation/no-write/refusal diagnostics, lock bytes, pinned source-cache behavior after writes, input path validation, duplicate/missing input warnings, update TTL zero, successful selective Git-input updates, Git intent-to-add and `--commit-lock-file` with matching commit hash/message | Full unlocked/dirty-lock policy, flake `nixConfig` acceptance, all graph and error cases |
| `flake archive` | Existing source graph JSON/text; native `--to` local destination import with validated NAR bytes; `--dry-run` destination remains absent; `--no-check-sigs` reaches the copy operation | Full daemon/cache/remote destination matrix and dry-run source side effects |
| `flake prefetch` | Existing JSON/text, explicit `--out-link` permanent root | All transports, link failure output ordering and non-local-store errors |
| `flake prefetch-inputs` | Native locked-input fetches and progress; successful offline local-input comparison | Parallel failure ordering, relative nodes and complete multi-input failure diagnostics |
| `flake clone`, `init`, `new` | Implemented on 2026-11-12; see [scaffolding and lookup paths](#flake-scaffolding-installables-and-lookup-paths-2026-11-12) | Terminal Markdown rendering and remote clone transports |
| `nix-channel` | Add/list/remove, archive updates, generation changes and rollback; comments and URL-only subscription lines, stable/unstable default names, identifier validation and usage diagnostics; loopback redirects, successful selective update, TTL cache reuse and refresh | Packaged guest qualification, conditional revalidation/error fallback matrix, transfer setting parity and full download diagnostics |
| `nix-prefetch-url` | Fixed-output paths/hashes, unpack/executable modes, expected-hash reuse, loopback redirects, exact HTTP 404 body diagnostic | `--attr`/`-A` expression sources and mirror URLs; complete transfer setting/retry/TLS/proxy/error matrix and legacy help/flag diagnostics |

Common command flags now admitted include `--reference-lock-file`, `--output-lock-file`, `--no-write-lock-file`, `--no-update-lock-file`, `--override-input`, `--update-input`, `--recreate-lock-file`, `--override-flake`, `--inputs-from`, `--commit-lock-file`, deprecated `--no-registries`, `--json`, `--pretty`, and `--no-pretty`, where the reference command declares them. `--refresh` sets fetch TTL to zero. Deprecated flag warnings are emitted when parsed. `--override-input` implies no-write for metadata, show, archive and output selection; lock/update retain their explicit write policy. The parser rejects flags absent from the pinned command declaration. Inherited argument/include/eval-store/debugger/repair handling, and check's `--out-link`/`--print-out-paths` remain explicit failures rather than ignored flags. Pretty/no-pretty output has an exact show comparison; several other admitted flag combinations still need dedicated differential qualification.

The local backend now implements the existing `Store::add_multiple_to_store` interface by spooling each NAR to a temporary file and calling `LocalStore::add_to_store` with the requested repair/signature policy. This was necessary for archive destination copies. It uses the existing hash, size and content-address validation; no CppNix execution path was added.

The loopback selective channel test requires actual success. It copies only the oracle executable closure into a private diverted store, mounts that store in a private user/mount namespace, downloads two channels, verifies no requests during a fresh cache hit, changes the archive, expires the TTL and updates one channel. Both engines must produce `demo/default.nix = 43`, `other/default.nix = 42`, identical profile output paths and identical profile NAR bytes. A namespace refusal fails the test. The fixture disables supplementary-group dropping only in its isolated reference configuration because the user namespace does not permit `setgroups`.

For Opus's packaged guest qualification, reproduce this same two-channel scenario using the installed candidate executables and a separate reference home/state/cache/store. Run as a normal guest user, retain loopback request logs, compare the two installed channel contents and profile NARs, then exercise rollback and removal. Also run archive to a second private local store and verify the copied source bytes, prefetch with an explicit output link and verify its permanent root, then check a flake with a native `builtin:unpack-channel` derivation and verify the realized output. These are required successful package execution scenarios; the host comparisons do not establish their guest results. Flake `nixConfig` trust/acceptance and transfer settings must use the settings/security owner's policy before that integration is qualified.

## Native noxi flake update

For conventional flakes, `noxi flake update --flake PATH` and `noxi flake lock --flake PATH` use the report interface in `noxi-system`. It runs the shared lock implementation in-process and compares the lock file before and after. The default modern interface uses the same resolver. In a standalone project, the implicit commands update `devenv.lock`.

```text
noxi flake update [INPUT...] --flake PATH [--commit-lock-file] [--override-input NAME REF]... [--json]
noxi flake lock --flake PATH [--override-input NAME REF]... [--json]
```

`update` re-resolves the named inputs, or every input when none are named. Input names are input paths such as `nixpkgs` or `home-manager/nixpkgs`. `lock` creates or completes the lock without changing existing entries and takes no input names. `PATH` defaults to the current directory. It must be a local directory that contains `flake.nix`, and it is canonicalized before use. A directory inside a Git work tree resolves as a `git+file` flake, as it does for `nix`. `--commit-lock-file` (update only) and `--override-input` are passed through to the shared implementation unchanged. The command enables the `nix-command` and `flakes` experimental features itself, so `--extra-experimental-features` is not needed. It enables them ahead of `NIX_CONFIG`, so flake settings given there, such as `flake-registry`, take effect.

### Report

When the lock file bytes are unchanged, the command prints `no changes`, and the shared implementation does not rewrite the file. Otherwise it prints `created LOCKPATH` or `updated LOCKPATH`, then one line per input that was added, removed or changed, then one line listing the unchanged inputs:

```text
updated /home/me/config/flake.lock
changed  dep  rev 1a2b3c4 -> 5d6e7f8, last modified 2001-01-01 -> 2002-02-02
changed  a    narHash sha256-old... -> sha256-new..., last modified 2026-11-12
added    b    narHash sha256-..., last modified 2026-11-12
unchanged: 1 input (c)
```

An entry is identified by its short revision (7 characters), or by its NAR hash when it has no revision. `lastModified` is shown as a UTC date. A change to an input's `original` reference is shown as `source OLD -> NEW`.

Inputs are compared by their path from the root node, not by node name, because node names such as `nixpkgs_2` can be renumbered between locks. The graph is walked breadth-first from `root`, and `follows` edges are resolved to their target node. A node reachable by several paths is reported once, under its first path in that order. An entry counts as changed when its `locked` or `original` attributes, or its `flake` flag, differ. Added and changed inputs are listed in the new lock's order, followed by removed inputs in the old lock's order.

With `--json`, stdout carries one JSON object instead:

```json
{
	"flake": "/home/me/config",
	"lock": "/home/me/config/flake.lock",
	"changes": [
		{
			"input": "dep",
			"kind": "changed",
			"old": { "url": "git+file:///src/dep?rev=...", "original": "git+file:///src/dep", "rev": "...", "narHash": "sha256-...", "lastModified": 978307200 },
			"new": { "url": "...", "original": "...", "rev": "...", "narHash": "sha256-...", "lastModified": 1012608000 }
		}
	],
	"unchanged": 1
}
```

`kind` is `added`, `removed` or `changed`. `old` is `null` for an added input, and `new` is `null` for a removed input. `rev`, `narHash` and `lastModified` appear only when the lock entry has them.

### Exit status and errors

Success exits 0. A failure exits 1 with one line `error: PHASE: CAUSE` on stderr. The phases are:

- `resolve`: the flake directory is missing, is not a directory, has no `flake.nix`, the existing lock file cannot be read or parsed, or settings cannot be loaded.
- `lock`: the shared implementation failed. This covers fetching inputs, writing the lock file and committing it, because all of these happen inside that call.
- `write`: the lock file written by the lock phase cannot be read back or parsed.

A usage error, including an unknown flag, a missing flag value, an unknown subcommand, or input names given to `lock`, exits 2 with `error: MESSAGE` followed by the usage text.

### Library entry points

`noxi_system::flake::update(UpdateOptions) -> Result<UpdateReport, UpdateError>` runs the same operation for other callers, such as a future `noxi system switch --update`. `UpdateOptions` can carry preloaded `Settings`. `UpdateReport` holds the canonical flake directory, the lock path, whether the lock existed before and was rewritten, and the `LockDiff`. `diff_locks(old, new) -> LockDiff` compares any two version-7 lock documents and has no side effects. `run(args, out, err)` is the command with injectable output streams, and `main(args)` wraps it with stdout and stderr. Calls into the shared implementation are serialized within one process.

### Tests and open work

`crates/noxi-system/tests/flake.rs` runs offline in temporary directories. The store, configuration, fetcher cache and Git configuration are diverted to a private directory under the Cargo target directory. The tests cover:

- an initial lock with two `path:` inputs
- a selective update that changes one `path:` input and leaves the other unchanged
- a full update of both inputs, then a repeat that prints `no changes` and leaves the lock bytes and mtime untouched
- a local Git input moving between two commits, with short revisions and dates
- the JSON shape
- `resolve`, `lock` and usage failures
- `follows` and renamed-node handling in `diff_locks`

These limits remain:

- The shared implementation still writes its own diagnostics directly to the process's stderr, so they are not captured into the native error line. These include its `warning: updating lock file` change list and, on failure, its `error:` line. A `lock` failure therefore says that the cause is reported above.
- A write or commit failure inside the shared call is reported as `lock`, not `write`.
- Only local flake directories are accepted. Remote flake references, `--inputs-from`, `--recreate-lock-file`, `--no-write-lock-file`, `--output-lock-file`, `--reference-lock-file` and a `--store` flag are not offered.
- `--commit-lock-file` and `--override-input` are passed through but are not exercised by the native tests.
- Remote inputs (GitHub, tarball and others) are only as qualified as the shared implementation, and the native tests do not cover them.
- Flake settings in configuration files that do not themselves enable `flakes` are still ignored, as for `nix`.
- The report is plain text. It does not yet use the structured event stream described in [logging](logging.md).

## Flake scaffolding, installables and lookup paths, 2026-11-12

`nix flake init` copies a template into the current directory and `nix flake new DIR` into `DIR`. `-t REF#NAME` selects `templates.NAME`, then `NAME`; without a fragment the candidates are `templates.default` and `defaultTemplate`, and `#.PATH` selects exactly `PATH`. The default template reference is the registry name `templates`. The template's lock file is never written. Regular files are written with mode 0666 less the umask, so executable bits are not kept; symlinks are recreated. An identical existing file is skipped, a different one is a conflict that is reported, left alone and counted in the final error. New paths are added to an existing Git checkout with `git add --intent-to-add --force`. A `welcomeText` is printed after copying, rendered as CppNix's lowdown renderer does off a terminal for headings, filled paragraphs, flat lists, fenced code, quotes and inline markup; other Markdown, and rendering on a terminal, fail explicitly. `_NIX_TEST_RAW_MARKDOWN=1` prints it unchanged.

`nix flake clone REF --dest DIR` resolves `REF` through the registries. Git inputs are cloned with `git clone`, with `--branch` for a `ref`; a `rev` is refused as in CppNix. GitHub, GitLab and SourceHut inputs clone their HTTPS Git repository. Other inputs are fetched and copied into `DIR`, which must not exist, keeping only executable bits as a NAR restore does.

Flake installables of `eval`, `build`, `shell`, `run`, `develop`, `print-dev-env`, `edit`, `search`, `profile add`, `fmt` and `formatter` use the reference's candidate attribute paths. Without a fragment they are `packages.SYSTEM.default` and `defaultPackage.SYSTEM`, preceded by `apps.SYSTEM.default` and `defaultApp.SYSTEM` for `run`, and by `devShells.SYSTEM.default` and `devShell.SYSTEM` for the development commands. A fragment is tried under the prefixes `packages.SYSTEM.` and `legacyPackages.SYSTEM.` (and `apps.SYSTEM.` or `devShells.SYSTEM.`), then as given; `#.PATH` is exact. `search` uses `packages.SYSTEM` and `legacyPackages.SYSTEM`, the formatter commands only `formatter.SYSTEM`. When no candidate exists, the error is `flake 'REF' does not provide attribute 'A', 'B' or 'C'`.

`nix eval --inputs-from REF OTHER#ATTR` can resolve `OTHER` from `REF`'s lock graph, including inputs whose flake is in a subdirectory.

`nix flake metadata --eval-store` selects the store used to evaluate the flake. A dummy evaluation store serves fetched trees for the duration of metadata evaluation without registering them in the primary store.

Flake output selectors accept literal spaces and percent escapes, so `REF#name%20with%20spaces` selects the same output as `REF#name with spaces`. Encode a literal percent as `%25`.

`nix eval --json` renders path values using their logical paths, including the store directory returned by `dirOf` on a flake root. `builtins.toJSON` still copies path values into the store.

A lookup-path entry `NAME=flake:REF`, as flake-built NixOS sets `nixpkgs=flake:nixpkgs` in `NIX_PATH`, is resolved through the flag, user, system and global registries, fetched into the selected store and used as the entry's directory. This applies to evaluation (`-I`, `NIX_PATH`, `nix-path`), `builtins.findFile`, `nix-instantiate --find-file` and the default shell of `nix-shell`. As in CppNix, `REF` has no base directory, so a relative path is an error, and the whole source tree is the entry's directory even with a `dir`. An entry that cannot be resolved, or a `flake:` entry without the `flakes` experimental feature, is an error that `builtins.tryEval` does not catch.

A pseudo-URL entry (`channel:NAME`, or an `http`, `https`, `file`, `channel`, `git`, `s3` or `ssh` URL) is downloaded and unpacked as a tarball whatever its name, with the tarball cache and `tarball-ttl`. `channel:NAME` is `https://channels.nixos.org/NAME/nixexprs.tar.xz`. A failed download prints `cannot be downloaded, ignoring`, and the entry is then tried as a path, which prints `does not exist, ignoring`. `NIX_PATH` ends a URL at the colon before a port, so such a URL has to come from `-I` or `nix-path`.

Under `restrict-eval` every entry is resolved before evaluation starts. The tree of a `flake:` entry may be accessed, but a downloaded one may not, so looking it up is an access error, as in CppNix. `pure-eval` has no lookup path; `builtins.findFile` with explicit entries follows the same access rules. Failed lookups show the `while calling the 'findFile' builtin` frame. `reference_lookup_path` and `reference_flake_commands` compare these cases with CppNix 2.35.2; [verification](verification.md#fetched-lookup-path-entries-2026-11-24) lists them and the remaining differences.

The installable comparisons cover `eval`, `build --dry-run` and `edit`: the `defaultPackage` fallback, the `packages` and `legacyPackages` prefixes, `#.PATH` and missing attributes. The `run` and development-command candidate lists follow the same code but are not compared separately, because those comparisons build derivations and depend on the build engine.

## Lock computation and lock policy, 2026-11-21

Flake reference parsing warns about nonempty URI query fields without an equals sign and ignores them. The fragment remains a single installable attribute path. A rejected fetch with the wrong NAR hash carries exit status 102 through the evaluator and the command.

`nix flake check` reports the actual value type for a non-function overlay. It forces the outer value of each NixOS module and propagates failures from that force. With `--all-systems --keep-going`, schema validation can report multiple invalid package derivations in a single invocation.

`nix flake check` evaluates in pure mode unless `--impure` is given. On a local store, missing checks build in one worker run and can run in parallel up to `max-jobs`. A failure without `--keep-going` cancels the remaining checks. Each failed check is reported as `failed to build attribute 'ATTR', build of 'DRV^*' failed: ...`. A noxi daemon currently runs the requests in sequence. [Verification](verification.md#flake-check-builds-and-cancelled-goals-2026-12-02) records the comparison with the reference.

`nix flake lock --commit-lock-file` uses the subject supplied by `--commit-lock-file-summary` or its configuration alias `commit-lockfile-summary`. The lock diff remains in the commit body.

An override of an implicit input records the input's indirect reference in `original`, so a later invocation can reuse the lock without another override. This also applies to dirty Git overrides written with `--allow-dirty-locks`. A root-level `--override-input` can name the checkout itself. The input's nested dependencies still resolve from their own declarations, and circular imports below that edge are checked.

`builtins.getFlake` can take a path value pointing to an evaluator-visible directory inside a store object, including a subdirectory. It uses that object as the source and still checks access to its `flake.nix`. For Git sources, `revCount` is lazy. Selecting it on a shallow checkout fails when the fetch expects full history. A fetch explicitly marked `shallow = true` omits the attribute.

Verbose commands report a refetch when `inputs.self.submodules` or `inputs.self.lfs` changes a fetched input. Subsequent invocations can use the flag from the lock file. Relative Git URLs for submodule inputs keep their relative path in that file.

The lock resolver in `crates/noxi-glue/src/fetch/flake.rs` and the lock-writing step of `nix flake lock|update|metadata` in `crates/noxi-commands/src/nix/flakes.rs` follow `computeLocks` and `lockFlake` in the pinned `src/libflake/flake.cc`:

- An input kept from the old lock is not fetched. Its edges are rebuilt from the old lock as the reference's "fake inputs", so new overrides still apply. A follows edge whose override has disappeared refetches the input, except below an input kept this way. Changing a locked `path:` input's contents therefore no longer fails with a NAR hash mismatch while the input carries a declared follows override, and removing such an override relocks the followed input.
- The warning `input 'X' has an override for a non-existent input 'Y'` covers declared and `--override-input` overrides. `'--override-input'` and `update` input paths count as used only when the resolver reached them. `nix flake update a/c` on a follows edge therefore reports `'a/c' does not match any input of this flake`.
- When a command-line override replaces an ancestor's declared override, the lock node's `original` field names the child flake's input declaration.
- Relative flake inputs may traverse their containing source tree. If an input escapes the tree to an inaccessible path, pure evaluation reports the access refusal. With `--impure`, a missing path reports that it does not exist.
- Git flake diagnostics display checkout paths for worktrees and `«git+URL»` paths for pinned revisions. Missing paths and untracked worktree paths have distinct errors. Path literals and `__curPos.file` still use the logical store location.
- Errors carry the reference's trace frames: `while updating the lock file of flake '<locked>'` around the whole lock step, including the write refusals, and `while updating the flake input '<path>'` around each input. A missing `flake.nix` is reported before evaluation, in the accessor's wording: the store path for `path:` inputs, `Path 'D/flake.nix' does not exist in Git repository "R".` for Git inputs, and `path '«URL»/flake.nix' does not exist` for tarball and file inputs.
- A missing `--reference-lock-file` reads as an empty lock. With `allow-dirty = false`, a reference lock file is rejected.
- After the decision to write the lock, the order is: `--no-write-lock-file` warns; a non-local root without `--output-lock-file` is refused; a lock graph with an unlocked input (`LockFile::is_unlocked`) is refused by `nix flake lock` with `Not writing lock file ... Use '--allow-dirty-locks' to allow this anyway.`, and other commands leave it unwritten; `--no-update-lock-file` is refused; and `--commit-lock-file` with `--output-lock-file` is refused. A rewrite with an empty diff prints `updating lock file "PATH"` without a colon.
- The re-resolution after a write suppresses lock warnings, through `noxi_flakeref::SuppressWarnings`, so each warning appears once.
- Relative inputs are resolved lexically (`path:../a` from `./sub` is the parent source's `a`).
- Tar and ZIP archives preserve symlinks and executable bits. They keep the archive root unless it holds exactly one directory, as `dereferenceSingletonDirectory` does. An archive time of zero adds no `lastModified`. Downloading a tarball prints `unpacking 'URL' into the Git cache...`. `flake prefetch` of a tarball or file reports the NAR hash in `locked`.
- Git commands that read a work tree run with `GIT_OPTIONAL_LOCKS=0`, so locking a `git+file` input no longer rewrites the repository's `.git/index`. libgit2 also leaves the index alone. The rewritten index changed the NAR hash of any enclosing `path:` input.

`not writing lock file of flake '...' because it has an unlocked input ('...')` is printed only when `warn-dirty` is enabled, as in the reference. This warning says the lock file was left unwritten. It is not a dirty Git tree warning, so the policy at the top of this page does not suppress it.

`reference_flake_lock` compares 32 cases with CppNix 2.35.2: exit status, stdout, stderr and the bytes of every lock file. Each fixture is built once and copied, with mtimes and Git index bytes, to the same path for both engines. A pre-existing lock is created once by the reference. The cases cover nested, missing, self and mutual follows; declared and command-line overrides of missing inputs; circular imports through a nested override; updates of unknown and follows inputs; removed follows overrides; lazy reuse of a changed input; changed, removed and added inputs; reference and output lock files; unlocked inputs; version 5 and 6 lock files; tarball layouts and non-flake inputs; tarball prefetch; missing `flake.nix` for path, Git and tarball inputs; relative inputs above their parent; global-registry inputs with refs, pinned revisions and `dir`; registry resolution; disabled registries; missing registry entries; and full, selective and `--update-input` Git updates.

An exploratory sweep matched `builtins.parseFlakeRef` and `flakeRefToString` with the reference for 70 references across every scheme, including query parameters, `dir`, `rev`, `ref`, `narHash`, `lastModified`, repeated parameters and invalid forms. The existing `reference_flakeref` test keeps a subset of them.

Still open: the JSON parser's wording for malformed lock files (nlohmann `parse_error`/`type_error` text), libgit2 wording for Git object errors, source positions in flake input attribute errors (`unexpected flake input attribute 'foo', at FILE:L:C`), the `unpacking ... into the Git cache` line for forge archives, `«…»` display paths for other accessors, and the dirty-tree warning, which stays suppressed by design.

## SSH commit verification

With `verified-fetches` enabled, Git inputs accept `verifyCommit`, `publicKey` with optional `keytype`, and `publicKeys` lists. Providing keys enables verification by default. Verification uses Git and `ssh-keygen` and checks the selected commit against the supplied keys and exports the verified commit directly. Unpinned local worktrees must be clean. A cached NAR does not satisfy signature verification. In a local offline test, noxi refused the wrong signer even with that NAR already in the store, while CppNix 2.35.2 reused it.

The upstream `fetchGitVerification.sh` passes under CppNix 2.35.2 and noxi. It exercises Ed25519 and RSA signatures, incorrect keys, dirty worktrees, key lists, and flake inputs. An unsigned commit with explicit verification enabled was also refused by both engines.

## Duplicated inputs

`noxi inputs duplicates` lists the sources that `flake.lock` holds at several revisions, which inputs require each, the size of each source if the store has it, and which nested inputs could follow another one. Sources are the same project if they come from the same address; Nixpkgs is also recognised in the tarballs of its channels and of FlakeHub, and candidates from different places are marked.

Whether an input can be shared is only known by trying it, so without a test each candidate is `not tested`. With `--test`, or with outputs such as `packages.x86_64-linux.default` or `nixosConfigurations.host`, every candidate is tested. The `follows` line is added to a temporary copy of the flake, which is locked, and the graph in its lock file has to be the one that the flake gets if the input is overridden with the shared revision. The outputs are evaluated in that copy, and their derivations are compared with those of the flake as it is.

An output that has the source of the flake in it, by `${self}` or `self.rev` for example, changes with every edit of the flake, also with this one. NixOS configurations often do. Such outputs are found by evaluating each output in a copy in which only a comment of `flake.nix` differs. They are named as such, and for them the test compares the flake as it is with and without the overridden input, so it says whether the input changes them apart from the edit. If an output does not evaluate in the copy with the comment, for example because it needs a clean Git tree, it is not known what an edit does to it.

| Result | Meaning |
| --- | --- |
| `not tested` | No test was asked for, or it could not be done; the reason follows |
| `does not evaluate` | An output that evaluates now fails with the shared revision |
| `evaluates, derivations unchanged` | The tested outputs have the same derivations |
| `evaluates, derivations change only with the source of the flake` | The input changes none, but those in `changedByAnyEdit` change with this edit as with any other |
| `evaluates, not all derivations could be compared` | The same, and what an edit does to those in `notComparable` is not known |
| `evaluates, derivations change` | They evaluate, and the named ones have other derivations, which were not built |

`--test` alone tests the packages, dev shells, checks, apps and formatter of the current system, up to 50 derivations that are directly in `legacyPackages`, and the NixOS, Home Manager and nix-darwin configurations. `--all-systems` adds the outputs of the other systems, which only have to be evaluated. All other outputs, such as overlays, modules and `lib`, are listed as not tested with the reason, in JSON as `tested.notTested`; name one that leads to a derivation or a plain value to test it.

Several candidates that pass alone are also tested together. `--apply` writes the edits after which no derivation changes, except those that any edit changes, and `--apply-changed` also those that change derivations or whose effect is not known. An edit reaches every output, so both also test what `--test` alone tests, whatever outputs are named, and write nothing that stops one of them from evaluating. Both write `flake.nix` and the lock file that was tried, and neither if a file changed in the meantime. An edit made in the moment of writing is noticed and stays, if the file system can exchange two files. Without that, a new file is renamed over the old one, and an edit made between the last comparison and the rename is lost. Ctrl-C and other signals wait until both files are written.

A half-written edit can stay in two cases: the process is killed (SIGKILL) or the machine stops between the two files, or someone else changes both files in that moment, so that the edit can be neither finished nor undone. The command then says so, and a directory `.noxi-edit-*` stays beside `flake.nix` with the text that each file did not get or had before. The next command that reads the flake to test edits removes the directory if the two files agree. Otherwise it says which file has the edit, also if someone changed the file since then, and how to finish or undo the edit, as far as that is possible without losing the changes of someone else. A program that had one of the files open before it was replaced can still write to the replaced one. noxi looks at it once more before it is removed, keeps it with a warning while a program has it open for writing, and takes back the edit if its text changed. Only on file systems without leases, such as some network file systems, can a text written after that look be lost.

What `--apply` leaves behind for others: the files keep their mode, but they are new files, so extended attributes, access control lists and hard links of the old ones are lost. The directory of an edit that was started with `sudo` is only explained to the same user. The edit keeps the formatting and the comments of `flake.nix`. If the inputs are computed, inherited or otherwise not written out as attributes, the edit is refused and nothing is claimed.

Trial runs of this command and of `noxi inputs releases --migrate` write only to their copy, which is in a directory that only the user can enter and is removed at the end, also if the command is interrupted. If the command was killed, the directory is removed by the next command that needs a temporary directory, once it is a minute old. A trial can use the network even if the sources are in the store, because an overridden input is fetched by its address. If `flake.lock` is a link, the copy has a file in its place. If `flake.nix` is a link to a file that is not one of the files of the flake, nothing is tested. Credentials in URLs are left out of what both commands print, and a message is left out as a whole if the flake has such a URL. Messages of impure evaluations are left out too, since they can quote anything on the machine. Messages of pure evaluations are shown, and these can quote the files of the flake and of its locked inputs. What `--apply` writes still has them.

## Releases of Nixpkgs and Home Manager

`noxi inputs releases` shows the release of each locked Nixpkgs and Home Manager. It reads `lib.trivial.release` and `release.json` in the sources, because a branch name does not have to be right. An input is only looked at if its name or address mentions one of the two, since that can fetch it; the others are listed as not inspected. With configurations, such as `nixosConfigurations.host` or `homeConfigurations.user`, it evaluates them and compares the release of Home Manager with that of the `lib` and that of the `pkgs` that the modules of each user get, as Home Manager itself does; the two can differ from each other and from those of the system. They are read by a small module that is added for the evaluation with `extendModules`, which NixOS, Home Manager and nix-darwin configurations have. Without it, the answer is unknown. A warning about mismatched versions from Home Manager itself also counts as a mismatch. Without a configuration it is not known which of the locked sources are used together. The exit status is 0 if every named configuration was evaluated and none has a mismatch, 1 for a mismatch, and 2 if it is not known. In JSON, `mismatch` is then `null`.

`noxi inputs releases --migrate CONFIGURATION...` looks for a version of the Home Manager input with the release of the Nixpkgs in use, or of another input with `--change`. It tries the URL with the release number replaced, the usual release branch and the development branch, or the one given with `--url`. Each is locked in a temporary copy, its release is read from its source, and the configurations are evaluated with it. The configurations that were not named are evaluated before and after too: a version with which one of them no longer evaluates or no longer matches is not taken. Those that did not evaluate before, and the outputs that are not configurations, are listed as not tested. The first version that passes all of this is shown and, with `--apply`, written. This step can use the network. Nothing is built or activated.

`stateVersion` is shown with a note that it does not have to match. It says which defaults the stored state was made with and is never changed or suggested to be.

## Outputs described by schemas

`noxi outputs show` and `noxi outputs check` use the `schemas` output of the flake itself, in the format of [flake-schemas](https://github.com/DeterminateSystems/flake-schemas), version 1. `noxi flake show` and `noxi flake check` do not look at it, and their output stays that of CppNix.

```nix
schemas.images = {
	version = 1;
	doc = "Disk images of this project.";
	inventory = output: {
		children = builtins.mapAttrs (name: image: {
			what = "disk image";
			forSystems = [ image.system ];
			derivationAttrPath = [ ];
			isFlakeCheck = true;
			evalChecks.hasName = image ? name;
		}) output;
	};
};
```

An inventory node can have `children`, `what`, `shortDescription`, `forSystems`, `isLegacy`, `isFlakeCheck`, `derivationAttrPath` (relative to the attribute of the node) and `evalChecks`. `allowIFD = false` forbids import from derivation in the schema. The `derivation` attribute of earlier drafts is reported and not used. Schemas are not taken from inputs or built in, so a flake that wants those of flake-schemas has to include them in its own `schemas`.

`noxi outputs check` passes if every schema is well formed, every entry of `evalChecks` is `true`, every `derivationAttrPath` leads to a derivation that evaluates, and the derivations of nodes with `isFlakeCheck` build. `--no-build` lists the last ones instead. Nodes for other systems and legacy nodes are left out and counted, unless `--all-systems` or `--legacy` is given. A node without `forSystems` is for the systems of the closest node above it that has one. Derivations of nodes for other systems, and those whose own `system` this machine does not build, are evaluated and listed as not built with the reason. A node with `isFlakeCheck` and no `derivationAttrPath` is a failure, because nothing says what to build. A failed build is reported with the end of its log. Outputs without a schema are listed as not checked, and a run that checked nothing has exit status 1.

A schema can throw, abort, recurse without end or return the wrong type. Each output is evaluated in a process of its own. If that fails, its nodes and their parts are evaluated one by one, so that the report names the failing part and the rest is still shown. After 200 such evaluations for one output, the remainder of it is reported as not inspected, and so is what is nested more than 32 deep.

An evaluation that takes longer than 120 seconds is ended and counts as failed, so a check that never ends is named and the others still have results. `--time-limit SECONDS` changes the limit, and 0 removes it. After eight such evaluations for one output, the remainder of it is reported as not inspected. Builds are not limited by this but by the setting `timeout`.
