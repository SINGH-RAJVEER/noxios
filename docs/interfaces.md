# CLI, TUI, and GUI specification

The graphical client is the GPUI-based Settings GUI. GPUI is the Rust UI framework used by Zed; its upstream API is still evolving, so the GUI must pin and qualify the revision it builds against. [GPUI upstream](https://github.com/zed-industries/zed/blob/main/crates/gpui/README.md)

## Shared operation interface

The OS-native CLI, TUI, and GUI must call the Settings operation module for package and system management. Its interface includes the typed request, target scope, selected configuration revision, evaluated candidate plan, required authority, progress events, cancellation, result, and structured errors. Each client must present the same operation plan and apply the same validation. Frontends may differ in presentation; they cannot silently add different semantics for the same action. Legacy compatibility commands call the noxi engine under their reference command semantics. [noxios Settings](settings.md) defines the module's engine interaction.

The module must support at least: inspect current configuration and generations; search and select packages; inspect option metadata and effective values; propose a configuration change; evaluate and preview; build; activate with the selected NixOS action; inspect logs; roll back; and manage supported store operations. An operation must report whether it changed configuration, store state, the running system, or the boot default.

## Compatibility commands

Existing Nix and NixOS command names, options, exit codes, JSON fields, stdout, stderr, and environment effects belong to the [compatibility contract](compatibility.md). A friendly interactive interface does not alter those commands. New interface commands must be distinguishable and opt-in. Automated callers must be able to request stable machine-readable results without parsing TUI or GUI text.

## Configuration editing

NixOS options are defined and merged by modules; effective values can come from imports, functions, conditions, and override priorities. A GUI cannot assume that every effective value corresponds to one editable literal. The NixOS manual describes module definitions and merges. [NixOS modules](https://nixos.org/manual/nixos/stable/)

The initial structured editor owns a clearly identified imported module, written in Nix. It writes only that module, keeps unrelated handwritten files unchanged, and reevaluates the complete configuration before presenting a result. Where an option derives from user code or conflicts with another definition, show the source location and offer a source edit path rather than silently inserting a stronger override. Preserve comments and formatting in files the application does not own. The source and rebuild transaction is defined in [the declarative configuration workflow](configuration-workflow.md).

The UI must expose all operations offered by its shared operation module and all option metadata available from the selected configuration. It may render an option as a form control only when it can represent the value and write it back without changing unrelated semantics. Complex expressions remain accessible through source editing. A visible "unsupported structured edit" result is preferable to a misleading toggle.

## Preview and apply

Before a privileged change, display the exact file diff, selected inputs, build target, expected generation, and requested activation mode. Stage and build the candidate, then recheck the source revision before saving owned files and activating. Reevaluate the saved source and reject activation if it differs from the built candidate. Show evaluation failures, build failures, source conflicts, and activation failures as distinct outcomes. Retain a way to inspect the full Nix diagnostic and build log.

The Settings CLI, TUI and GUI do this through one operation, [staged changes](settings.md#staged-changes). They report the changes to inputs, packages, services and disk space between the build and the activation. They do not yet show the file diff before the build.

The TUI and GUI should provide generation comparison and rollback controls, but neither may imply that rolling back the system also restores mutable user data. Accessibility, keyboard navigation, and text alternatives are required interface acceptance criteria before a graphical release.

## Scoped application operations

The planned [scoped application feature](scoped-application-builds.md) adds user and machine application profile planning, build-only, apply, removal, update, and rollback; project application changes reuse environment operations. Show the selected scope, owner, declaration revision, locked inputs, dependency work, and actual application generation. Eligible changes do not create or activate a system generation. Explain any required system or Home Manager activation and present a separate plan instead of silently widening the operation. All clients must show duplicate providers and executable precedence across scopes.

## Project and environment operations

The planned [native project and environment interface](development-environments.md#native-commands-and-operation-interface) adds a dedicated devenv equivalent for environment planning and preparation, shell entry, tasks, and local server lifecycle. It works directly or with existing flake inputs, and flakes may export the same environment definitions. Optional native project operations add input/output inspection and explicit lock updates. These extension operations retain the selected source and lock revision in their results. Their planner uses the engine directly; their built-in supervisor runs under the owning user. No native manifest conversion is required, and compatibility flake and shell commands retain their full reference behavior.

The initial release may provide the headless CLI before graphical environment controls. Every shipped client uses the same typed operations and reports the selected environment, frozen plan, actual process readiness, state paths, endpoints, failed dependencies, and stale session revision. An environment definition, realized tool closure, and running session are separate facts. Starting a development server is a runtime action and does not enable a NixOS service, write a configuration change, or create a system generation.

## Fleet and topology operations

When the later [distributed-computing capability](distributed-computing.md) is offered, all three clients must support fleet inventory and relationship inspection, per-machine generation and drift views, fleet plan preview, safe apply, cancellation, resume, and qualified cluster/capacity/recovery actions. The CLI must support the full headless workflow with versioned machine-readable results. A GUI session cannot be required for fleet coordination or recovery.

Preview shows the fleet revision, resolved target count and identities, architecture-specific closures, membership and connection changes, load-balancing and capacity policy, disruption limits, dependency order, and requested authority. Large target sets require searchable or paginated detail, not a hidden wildcard behind an Apply button. The interface must distinguish a workload replica change from a worker-capacity change or an etcd membership change.

Execution shows completed, failed, blocked, unreachable, and not-started targets with service-specific health and correlated logs. Saved desired state, actual generations, boot defaults, runtime membership, and replication lag remain separate facts. Unknown remote state must not look healthy. Recovery must explain its service-specific data and availability effects; no control may imply an atomic fleet rollback or automatic repair of split brain.

## GPUI-based Settings GUI

The desktop application lives in `settings/crates/noxios-settings-gui` and shares the Settings engine with the CLI and TUI. The GUI runs as the desktop user and requests sudo for system activation. The planned operation interface adds a reviewed candidate plan and narrowly scoped system authorization. It must show the target host and scope before applying a change.

Provide package search tied to the selected lock revision, option inspection with provenance, safe structured edits, a source editor path for expressions that cannot be represented as controls, plan and file-diff preview, build and activation progress, concise diagnostics with full logs on demand, generation comparison, and rollback. Long builds must leave the window responsive and support cancellation where the engine can cancel safely. After reconnecting or restarting, the GUI must recover operation state rather than imply that a still-running build failed or stopped.

The GUI must display configuration revision, built generation, running generation, and boot default as separate facts. It must label a saved but unactivated change as pending. A desktop session is not required to rebuild or recover the OS: the CLI and TUI expose the same operations on headless systems and recovery media.

All three clients use the event and diagnostic objects specified in [rebuild diagnostics and CLI logging](logging.md). The OS-native CLI is the reference renderer for concise errors; the compatibility commands keep their declared output behavior.

## Modern compatibility commands added in November 2026

The compatibility CLI now dispatches native NAR inspection/packing, signing-key conversion, local-store signatures and content-address rewriting, downloads, search, editing, formatter commands, template creation/cloning, JSON derivation import and Nix profile upgrades. These commands call the Rust evaluator, downloader, store and legacy-profile modules. `upgrade-nix` executes the selected package's `nix-env --version` only to verify that downloaded package before installing it through the native profile implementation.

With the `fetch-closure` experimental feature enabled, `builtins.fetchClosure { fromStore = "https://cache.example.org"; inherit fromPath; }` imports the closure of a content-addressed path and returns a string carrying that store path as context. Set `inputAddressed = true` to import an input-addressed closure under the destination store's signature policy. Set `toPath` to a content-addressed destination to rewrite the closure, or set it to `""` to get the computed destination in an error. The builtin accepts HTTP and HTTPS cache URLs without query parameters. File cache URLs are available under the upstream test setting `_NIX_IN_TEST`.

This is a bounded command implementation. Several store commands require an explicit local store and explicit store paths. Derivation import rejects floating/impure outputs and dynamic input trees; formatter commands require a flake formatter; store repair restores from binary caches or rebuilds a valid deriver. The exact implemented behavior, tested comparisons and open modes are recorded in [the modern command inventory](reference-inventory.md#additional-modern-command-implementations-2026-11-12). Client applications must propagate these errors and must not describe unsupported paths as successful operations.

`nix build`, `nix eval`, `nix-build`, and `nix-instantiate` accept `--eval-store /path/to/eval-root` for separate local evaluation. The evaluator registers derivations and source paths in the evaluation store. The build store reads those derivations and copies the source closures it needs. Build results and their output links come from the build store. For import from derivation, the evaluator copies the output closure it needs back into the evaluation store under that store's signature policy. Resolved content-addressed derivations may also be registered in the build store.
# Modern operation additions, 2026-11-12

`nix why-depends` resolves two installables, builds the package when necessary, and prints a shortest dependency path or every reachable dependency edge with `--all`. It queries the selected store's recorded references. `--derivation` selects the derivation graph; `--precise` remains explicitly unsupported. The isolated reference comparisons cover chains, unrelated paths and identity queries, with both output modes.

`nix daemon` enters the existing native worker-protocol server through the modern parser. It accepts Unix socket selection, systemd socket activation, stdio connections and feature-gated trust overrides. `--process-ops` is accepted with the local backing store, which processes operations directly; remote backing-store forwarding remains unsupported. These additions do not qualify host migration or expand the existing daemon protocol guarantees.

Both `nix-daemon` and `nix daemon` accept a noxi extension, `NOXI_DAEMON_IDLE_TIMEOUT`, which sets a number of seconds. When the listening sockets come from socket activation, the daemon exits with status 0 once no connection has arrived for that long and no worker is still running. As a result, no daemon process stays resident between store operations. The service manager keeps the socket listening, and a client that connects after the exit waits in the backlog until the next activation. A self-bound daemon logs a warning and ignores the variable, because an exit would leave nobody to accept on its socket. Unset, empty and `0` disable the timeout, and any other non-numeric value is an error. The packaged units are unchanged. To enable the timeout, add a drop-in for `nix-daemon.service` that sets `Environment=NOXI_DAEMON_IDLE_TIMEOUT=300`. The packaged unit sets no `Restart=`, so the exit is final until the next activation. The service also stays `WantedBy=multi-user.target`, so the first instance starts at boot and exits after the first idle period. `crates/noxi-daemon/tests/startup.rs` checks that an open connection keeps the daemon alive, that the daemon exits after its last worker finishes, that a client queued during the gap is served by the next activation against the same store, that a self-bound daemon ignores the timeout, and that an invalid value is rejected.

`nix config check` inspects local-store installation paths, reports missing or multiple `nix-env` installations and profile links outside a `profiles` directory, and exits with status 2 when a check fails. Remote-store protocol and trust diagnostics remain unsupported.

`nix repl` supports expression evaluation, lazy lexical bindings, `:l`/`:load`, `:p`, `:q`, `:e`/`:edit`, `:doc` with RFC 145 doc comments and help, with recovery after evaluation errors. An unfinished string in a binding prompts for another line. Recursive printing uses `«repeated»` when the printer revisits a set or a nonempty list's value cell. As in CppNix, empty sets share one identity except those that `removeAttrs` or `intersectAttrs` leave empty. Terminal completion, debugger commands, flake installable loading and full CppNix transcript parity remain unqualified. The copied terminal-completion fixture remains a gap.

`nix bundle` applies the selected flake bundler to an application value, validates its derivation, builds its output and creates a permanent result root. The default bundler is `github:NixOS/bundlers`; `--bundler` selects a custom flake. Tests exercise rejection of non-derivation results and an isolated custom bundler. The command does not write lock files during bundler evaluation. Network bundlers and multi-output selection remain unqualified.

Legacy `nix-store --init` now opens and initializes the selected store database through the existing native store API. This removes the common initialization refusal in the upstream functional runner. It does not add support for a logical store directory other than `/nix/store`; `local?root=...` remains the supported way to move the physical store.


`nix --help`, `nix COMMAND --help`, `nix help [COMMAND]` and `nix help-stores` display the embedded CppNix 2.35.2 pages. They use the reference format for redirected output. The environment variable `_NIX_TEST_RAW_MARKDOWN=1` selects raw Markdown. Interactive wrapping, color and paging are open.

Available-package queries with `nix-env --query --description` read only the description field. JSON metadata queries report invalid entries and print them as `null`. Installs report invalid `meta.outputsToInstall` and `outputSpecified` selections after the component build.

The command store opener accepts `local://?root=ROOT` alongside `local?root=ROOT`. Modern dispatch creates a missing diverted root for either spelling. This does not qualify other URL parameters or remote backends.

On Linux the `auto` store falls back to a per-user chroot store, as CppNix 2.35.2's `resolveStoreConfig` does. This happens when all of the following hold:

- the state directory does not exist;
- there is no daemon socket;
- the URI has no parameters;
- the user is not root;
- neither `NIX_STORE_DIR` nor `NIX_STATE_DIR` is set.

The store then lives in `DATA_DIR/root`, where `DATA_DIR` is `NIX_DATA_HOME`, else `XDG_DATA_HOME/nix`, else `~/.local/share/nix`. Store paths keep their `/nix/store` names, so binary-cache substitutes still apply, and a user without root can use noxi on a host without `/nix`, with no daemon. The first use creates the root and prints CppNix's `"/nix/var/nix" does not exist, so Nix will use "..." as a chroot store` notice. Later uses print it only at debug verbosity. A root that cannot be created falls back to the system store.

`crates/noxi-commands/tests/reference_chroot_store.rs` hides `/nix/var` behind a tmpfs in an unprivileged user and mount namespace, then runs both engines as a non-root user through a nested user namespace. It compares:

- the notice on first and later use;
- evaluation and derivation instantiation into the chroot store;
- the files created, under `XDG_DATA_HOME` and `NIX_DATA_HOME` as well as the default location;
- the absence of the fallback when `NIX_STATE_DIR` is set;
- a sandboxed `nix-build` into the chroot store, and `nix shell` running its output. Here the build sandbox makes its own user namespace inside the outer one.

The reference's `nix-store --verify --check-contents` then accepts the store noxi wrote.

`nix shell`, `nix run`, `nix develop` and `nix fmt` run programs from a store whose physical and logical directories differ through a single-threaded helper. The helper makes a private user and mount namespace and mounts the physical store on the logical store directory. When the logical directory does not exist, as `/nix/store` does not on a host without `/nix`, the helper follows CppNix's `chrootHelper` instead:

1. It creates a temporary directory holding the physical store at the logical path.
2. It bind-mounts each top-level directory of `/` into it and copies the top-level symlinks.
3. It chroots there and returns to the working directory.

As in CppNix, the temporary directory stays in place afterwards. The same test file checks this with a logical store directory that no user can create, against a `local?root=` store. A sandboxed build and `nix shell` must give the reference's output and exit status, from the original working directory.

noxi does not set the derivation's process personality for `nix develop`, as CppNix does for a different `system`. Otherwise these tests found three differences from the reference, all outside the chroot store work:

- noxi prints `building '...'` before refusing a `uid-range` derivation for lack of `auto-allocate-uids`.
- It warns that it is disabling cache.nixos.org when the store directory is not `/nix/store`.
- It gives a different error for `nix run` on a bare store path.

File-cache uploads through `nix copy --to` accept explicit `compression=none`, `gzip`, `bzip2` and `zstd` with a signing key. Pinned-reference import and content verification cover each codec. The command still rejects unspecified or unsupported upload compression; backend defaults do not establish reference CLI parity.
