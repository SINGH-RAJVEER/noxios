# Telemetry plan

Status: implemented, not deployed. The behaviour as built is described in [telemetry.md](telemetry.md), which wins where the two differ. The differences:

- The basic start count is on by default once its notice has been shown. Everything else is opt-in, and every switch is in Settings. This replaces "Off, including on fresh installs" below and decision 1.
- noxi and Settings share one consent file, one spool and one sender, instead of separate consents.
- Instrumentation uses explicit spans. The logger observer of stage 4 was not used, because a logger sink replaces rendering.
- Trace context is read from `TRACEPARENT` but is not passed to the build hook, to Settings children, or across the daemon protocol and `ssh-ng` (stage 9).
- Some finer spans and attributes in section 4 are not there; telemetry.md lists what is.
- The allow list takes `noxi.command`, `noxi.release` and `error.type` by pattern, not by enumeration.
- Stage 8, going live, is not done. No build names a recipient.

The rest is the proposal as written. Surveyed on local `main` at `23d28882`. The cited functions in `local.rs`, `hook.rs`, `adaptive.rs`, `build_remote.rs`, `ssh.rs` and `candidate.rs` also exist on `pain-points-next`. Code is referred to by file and function so it survives line drift.

## 1. Summary

There are two separate systems with no shared switch, types or data.

| | Local diagnostics | Usage data |
|---|---|---|
| Purpose | A user or administrator sees where time and failures go on their own machines | The project learns which releases and features are used and which failures are common |
| Recipient | The user's own OTLP endpoint | The project's server, `telemetry-server/` |
| Signals | Traces, metrics, event logs | Metrics only (delta counters) |
| Default | Off | Off, including on fresh installs |
| Turned on by | `NOXI_OTEL=1` or a noxi telemetry file | An explicit command or settings control that shows the disclosure first |
| Identifiers | Random per process | None |
| Detail | Durations, sizes, counts, enumerated outcomes; store names only with a second opt-in | Fixed enums and coarse buckets only |

The project's server never accepts traces or logs, so local diagnostics cannot reach it by misconfiguration.

## 2. What exists

### 2.1 Settings usage data

| Piece | Where | What it does |
|---|---|---|
| Consent | `settings/crates/noxios-settings-config/src/telemetry.rs`, `TelemetrySettings` | `enabled`, per-category flags `app_starts` and `activation_outcomes`, `consent_version` (4), local `revision` |
| Persistence | `settings/crates/noxios-settings-config/src/settings.rs`, `parse`, `save`, `update_telemetry` | Locked writes; an ordinary preference save keeps the saved consent |
| Overrides | `TelemetrySettings::status` | `NOXIOS_SETTINGS_NO_TELEMETRY=1`, `DO_NOT_TRACK=1`, debug build, `CI` set, `NOXIOS_SETTINGS_VM_BUILD` set |
| Sender | `settings/crates/noxios-settings-core/src/telemetry.rs`, `Telemetry` | Bounded channel of 64, at most one report a minute, consent rechecked while sending, no redirects, no retries, 100 ms shutdown |
| Report | `telemetry/schema.rs`, `Report` | `deny_unknown_fields`, closed enums, at most 32 groups and 8 KiB |
| Recipient | `telemetry::RECIPIENT` | `None`, so nothing is sent today; there is no runtime override |
| Receiver | `telemetry/receiver.rs` and `examples/telemetry-receiver.rs` | Axum and SQLite daily totals, 90 days, 8 KiB body, 32 concurrent, 600 requests a minute, 4096 groups a day |
| Surfaces | CLI `commands/telemetry.rs` (`status`, `preview`), `commands/config.rs`, the TUI settings popup, the GUI settings page | Status, disclosure, toggles and a synthetic preview |

Findings that need action regardless of the rest of this plan:

1. **A fresh install is opt-out in waiting.** `TelemetrySettings::fresh_install` returns `enabled: true` with the current consent version, and `app_starts` defaults to true. Only `RECIPIENT = None` stops sending. `settings.rs::save` on a machine with no settings file takes the telemetry value from `parse`, which is `fresh_install`, so changing a theme writes consent nobody gave. I found no first-run disclosure in any surface. Raising `TELEMETRY_CONSENT_VERSION` alone does not help a machine with no file, because `fresh_install` stamps the new constant.
2. **The CLI sender would lose most reports.** `Telemetry::shutdown` waits 100 ms, but the CLI only sends at shutdown, with a new TLS connection and a 1 s connect timeout.
3. **`DO_NOT_TRACK` only matches the exact value `1`.**
4. **The preview is synthetic.** It does not show what would really be sent.
5. **`docs/settings.md` does not document usage data** beyond "Usage reporting has no configured destination". `docs/logging.md` is about diagnostics rendering and a local event stream, not telemetry.

### 2.2 The rest of the codebase

- The `opentelemetry*`, `tracing-opentelemetry`, `axum-tracing-opentelemetry`, `tonic-tracing-opentelemetry` and `reqwest-tracing` entries in the root `Cargo.toml` are unused. They came with the imported workspace (its comment says Cargo ignores entries no member uses), no member references them, and neither `Cargo.lock` nor `settings/Cargo.lock` contains an `opentelemetry` package.
- Several crates call `tracing::` macros, but no crate under `crates/` installs a subscriber, so those events go nowhere.
- There are three existing event streams: CppNix-style activities (`crates/noxi/nix-compat/src/log/logger.rs`), native operation events (`crates/noxi-events`, rendered by `noxi_system`'s `Console`), and the request recorder for `noxi offline check` (`crates/noxi-store/src/trace.rs`). All three carry store paths, URLs or names. The first two are good places to observe timing; the third is a local file format and is not a telemetry source.

### 2.3 Keep, change, replace

| Item | Decision |
|---|---|
| Consent model (versioned disclosure, categories, revision, recheck before send, no runtime endpoint override) | Keep, and reuse it for the CLI |
| Environment overrides | Keep; broaden `DO_NOT_TRACK` (section 5) |
| `fresh_install` enabling usage data | Change: off, and no save may write `enabled: true` without a user action |
| `TELEMETRY_CONSENT_VERSION` | Raise to 5: the format, recipient and delivery change |
| `Report` JSON format | Replace with OTLP metrics built from the same closed enums |
| In-process sender with a one-minute cadence | Replace with a local daily aggregate and a detached sender (section 7.3) |
| `preview` | Change: print the real pending payload, or say that nothing is pending |
| Rust receiver, its example and the `telemetry-receiver` feature | Replace with the TypeScript server; remove once shared fixtures pass |
| Unused OpenTelemetry entries in the root `Cargo.toml` | Remove |
| `noxi-events` and the logger activities | Keep unchanged in behaviour; add a read-only observer |

## 3. Standards

Checked on 2026-12-28.

| Topic | What it says that matters here | Stability | Source |
|---|---|---|---|
| OTLP 1.12.0 | gRPC and HTTP; HTTP carries binary or JSON protobuf; port 4318, paths `/v1/traces`, `/v1/metrics`, `/v1/logs`; servers support `none` and `gzip`; retry only 408, 429, 502, 503, 504; no retry on partial success | Stable for traces, metrics, logs | https://opentelemetry.io/docs/specs/otlp/ |
| OTLP exporter variables | `OTEL_EXPORTER_OTLP_{ENDPOINT,PROTOCOL,HEADERS,TIMEOUT,COMPRESSION,CERTIFICATE,...}` with per-signal forms; default protocol `http/protobuf` | Stable | https://opentelemetry.io/docs/specs/otel/protocol/exporter/ |
| SDK variables | `OTEL_SDK_DISABLED`, `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES`, `OTEL_{TRACES,METRICS,LOGS}_EXPORTER`, batch queue 2048 | Stable unless noted | https://opentelemetry.io/docs/specs/otel/configuration/sdk-environment-variables/ |
| `service.name`, `service.instance.id`, `service.namespace` (Required), `service.version` (Recommended) | Resource identity | Stable | https://opentelemetry.io/docs/specs/semconv/resource/service/ |
| `os.type`, `host.arch` | `linux`, `darwin`; `amd64`, `arm64` | Development | https://opentelemetry.io/docs/specs/semconv/resource/os/ and https://opentelemetry.io/docs/specs/semconv/resource/host/ |
| `process.pid`, `process.command_args` | Command arguments should not be collected by default without sanitising | Release Candidate | https://opentelemetry.io/docs/specs/semconv/resource/process/ |
| CLI program spans | Span name is `process.executable.name`, kind INTERNAL, error when `process.exit.code` is not 0 | Development (attributes RC; `error.type` Stable) | https://opentelemetry.io/docs/specs/semconv/cli/cli-spans/ |
| HTTP client spans | `server.address` and `url.full` are Required | Stable | https://opentelemetry.io/docs/specs/semconv/http/http-spans/ |
| Log records as events | A non-empty `EventName` makes a record an event | Stable data model; event conventions in Development | https://opentelemetry.io/docs/specs/otel/logs/data-model/ |
| Naming | Lowercase dotted namespaces; application names prefixed with the application; `otel.*` reserved | Stable | https://opentelemetry.io/docs/specs/semconv/general/naming/ |
| Context through environment variables | `traceparent` is carried as `TRACEPARENT`; read at process start; not for sensitive data | Stable | https://opentelemetry.io/docs/specs/otel/context/env-carriers/ |
| Trace context | `00-<32 hex>-<16 hex>-<2 hex>`; all-zero ids are invalid | W3C Recommendation | https://www.w3.org/TR/trace-context/ |
| Semantic conventions release | 1.46.0 | Mixed | https://opentelemetry.io/docs/specs/semconv/ |
| Rust SDK | Traces Beta; metrics and logs Stable; the default batch span processor runs its own thread | As stated | https://github.com/open-telemetry/opentelemetry-rust and `opentelemetry-sdk/src/trace/span_processor.rs` in it |
| Rust crate versions | `opentelemetry-proto` 0.33.1 is the latest; `opentelemetry`, `_sdk` and `-otlp` appear to be too (their index files were only partly read). The workspace lists 0.31.0 | | https://index.crates.io/op/en/opentelemetry-proto |

Deliberate deviations, each for privacy or compatibility:

- Fetch and cache requests do **not** follow the HTTP client span convention, because its required attributes are the URL and server address. They are `noxi.*` INTERNAL spans that borrow only `http.response.status_code` and `error.type`.
- Usage data omits `service.instance.id`, which the convention marks Required, because it is an identifier.
- Only OTLP over HTTP is supported, not gRPC.

All names this project defines start with `noxi.` or `noxios.settings.`.

## 4. Where telemetry belongs

Attribute values are closed sets unless marked. "Card." is the number of series or distinct span names. "D" is local diagnostics, "U" is usage data. Cost "once" means a few times per command; "per item" means per derivation, path or request.

### 4.1 Shared attributes

| Attribute | Values |
|---|---|
| `noxi.command` | The fixed command path from the command table (`build`, `flake lock`, `store gc`, `system switch`), a legacy program name (`nix-build`, `nix-store`, ...), or `other`. Never taken from `argv` text |
| `noxi.outcome` | `success`, `failure`, `usage_error`, `interrupted` (also a cancelled Settings apply), `handed_off` (the process is about to `exec` another program, so its result is unknown) |
| `error.type` | A diagnostic code from `noxi_events::codes`, an error variant name, or `_OTHER`. Never a message |
| `noxi.store.kind` | `local`, `daemon`, `ssh`, `ssh_ng`, `binary_cache`, `other` |
| `noxi.cache.kind` | `http`, `s3`, `file`, `ssh`, `other` |
| `noxi.cache.public` | `true` only for `cache.nixos.org` |

Resource for diagnostics: `service.name` (`noxi`, `noxi-daemon`, `noxios-settings`, overridable by `OTEL_SERVICE_NAME`), `service.namespace=noxios`, `service.version`, `service.instance.id` (random per process), `os.type`, `host.arch`, `process.pid`, plus the user's `OTEL_RESOURCE_ATTRIBUTES`. noxi does not detect or add `host.name`, user names or `process.command_args`.

### 4.2 Commands and process

| Place | Kind | Name | Attributes | Question | Card. | Cost | Use |
|---|---|---|---|---|---|---|---|
| `crates/noxi-commands/src/cli.rs` `main_with_mode`; `crates/noxi-cli/src/main.rs` `run` (branches that bypass it: `system`, `snapshot`, `install`, `explain`, `locate`, `package`, `types`, `lint`, `names`, `fix`, `lsp`); `crates/noxi-daemon/src/nix_daemon.rs` `main` (`--stdio` only; the listening daemon gets no root span) | span | `noxi` or the executable name | `process.executable.name`, `process.exit.code`, `noxi.command`, `noxi.outcome`, `error.type` | How long do commands take and how do they fail? | ~15 names | once | D |
| Same | metric histogram | `noxi.command.duration` (s) | `noxi.command`, `noxi.outcome` | Latency by command | ~400 | once | D |
| Same | counter | `noxi.cli.commands` | `noxi.command`, `noxi.outcome`, `noxi.duration_bucket` (`lt_1s`, `lt_10s`, `lt_1m`, `lt_10m`, `ge_10m`) | Which commands are used and how often do they fail? | ~2000 | one local append | U |
| `crates/noxi-commands/src/nix/repl.rs` `run`, `crates/noxi-analysis/src/lsp.rs` `main`, `nix/devenv/supervisor.rs` `run` | span for the whole session only | as above | as above | Are these used? | 3 | once | D, U (count) |

### 4.3 Evaluator

| Place | Kind | Name | Attributes | Question | Card. | Cost | Use |
|---|---|---|---|---|---|---|---|
| `crates/noxi-commands/src/instantiate.rs` `evaluate_with_builtins`, the one point that `nix eval`, `nix build`, `nix-instantiate` and `noxi-system/src/engine.rs` `evaluate` all reach through `instantiate::evaluate` | span | `noxi.eval` | `noxi.eval.kind` (`flake`, `file`, `expr`), `noxi.eval.pure` (bool), `error.type` | How much of a command is evaluation? | 1 | once | D |
| Same, at the end | span attributes | | `noxi.eval.imports` (int), `noxi.process.max_rss` (bytes, from `getrusage`) | Is memory or file count the cause? | n/a | counter per import, one syscall | D |
| Same, only in `eval-diagnostics` builds, from `noxi/eval/src/perf_counters.rs` | span attributes | | thunk and force totals (int) | Developer profiling | n/a | feature-gated | D |

### 4.4 Fetchers, inputs and locking

| Place | Kind | Name | Attributes | Question | Card. | Cost | Use |
|---|---|---|---|---|---|---|---|
| `crates/noxi-glue/src/fetch/mod.rs` `get_accessor` | span | `noxi.fetch` | `noxi.fetch.scheme` (`path`, `git`, `tarball`, `file`, `github`, `gitlab`, `sourcehut`, `mercurial`, `indirect`, `other`), `noxi.fetch.cache` (`store_hit`, `cache_hit`, `miss`), `noxi.fetch.local` (bool), `error.type` | Which fetchers are slow or failing, and are caches working? | 1 name | per input | D |
| `crates/noxi-store/src/download.rs` `download`; `noxi-glue/src/fetch/tarball.rs` `download_file` | span | `noxi.download` | `http.response.status_code`, `noxi.retries` (int), `noxi.bytes` (int), `error.type` | Network time, retries, errors | 1 | per request | D |
| `crates/noxi-glue/src/fetch/flake.rs` `lock_flake`, `lock_project`; `noxi-system/src/flake.rs` `update` | span | `noxi.flake.lock` | `noxi.flake.inputs` (int), `noxi.flake.lock_changed` (bool) | Does locking dominate? | 1 | once | D |
| `crates/noxi-locate/src/build.rs` `build`; `crates/noxi-cli/src/locate.rs` `main` | span | `noxi.locate.index` | `noxi.bytes`, `noxi.outcome` | Indexing cost | 1 | once | D |

### 4.5 Builds and scheduling

Emitted only by the process that runs the build (section 4.9).

| Place | Kind | Name | Attributes | Question | Card. | Cost | Use |
|---|---|---|---|---|---|---|---|
| `crates/noxi-build/src/backend.rs` `build_paths_reporting` | span | `noxi.realise` | `noxi.build.mode` (`normal`, `repair`, `check`), `noxi.plan.builds`, `noxi.plan.substitutions` (int) | Size of the work and total time | 1 | once | D |
| `crates/noxi-build/src/local.rs` `LocalBuilder::build` | span | `noxi.build` | `noxi.build.outcome` (`success`, `failure`, `timeout`, `hash_mismatch`, `cancelled`, `output_missing`), `noxi.build.where` (`local`, `remote`), `noxi.build.sandboxed`, `noxi.build.fixed_output` (bool), `noxi.build.max_rss` (bytes); with `include_names` only: `noxi.derivation.name` | Which builds are slow or fail | 1 | per derivation | D |
| Same | histogram | `noxi.build.duration` (s) | `noxi.build.outcome`, `noxi.build.where` | Build time distribution | 12 | per derivation | D |
| `local.rs` `build_locally`, `register_outputs`, `run_post_build_hook` | child spans | `noxi.build.run`, `noxi.build.register`, `noxi.build.post_hook` | `error.type` | Is time in the builder, in scanning and registration, or in the hook? | 3 | per derivation | D |
| `local.rs` `wait_for_a_while`; `adaptive.rs` `wait`; `hook.rs` `wait_for_slot`; `noxi-store/src/lock.rs` `lock_cancellable` | histogram | `noxi.build.wait.duration` (s) | `noxi.wait.reason` (`jobs`, `memory`, `output_lock`, `build_user`, `builder_slot`) | Why are builds not running? | 5 | only when a wait happens | D |
| `local.rs` `substitute_unknown_outputs`, `try_substitute_realisation` | counter | `noxi.ca.realisations` | `noxi.outcome` | Do CA lookups hit? | 4 | per lookup | D |
| `local.rs` `build` | counter | `noxi.builds` | `noxi.build.outcome`, `noxi.build.where` | Build failure rate | 12 | per derivation | D |

`noxi.build.where=remote` is the scheduling machine's view. The remote daemon reports the same build as `local`, so adding both machines' data counts it twice.

### 4.6 Store, garbage collection, substitution and caches

| Place | Kind | Name | Attributes | Question | Card. | Cost | Use |
|---|---|---|---|---|---|---|---|
| `crates/noxi-store/src/binary_cache.rs` `substitute_with` | span | `noxi.substitute` | `noxi.cache.kind`, `noxi.cache.public`, `noxi.bytes.download`, `noxi.bytes.nar`, `noxi.compression` (`xz`, `zstd`, `none`, `other`), `noxi.outcome` | Download and unpack time | 1 | per path | D |
| `binary_cache.rs` `query_path_info` | counter and histogram | `noxi.cache.queries`, `noxi.cache.query.duration` | `noxi.cache.kind`, `noxi.cache.result` (`hit`, `miss`, `disk_hit`, `disk_miss`, `error`) | Hit rate and lookup latency | ~30 | per query, so metrics only, no spans | D |
| `binary_cache.rs` `upload_closure` | span | `noxi.cache.upload` | `noxi.paths`, `noxi.bytes`, `noxi.cache.kind`, `noxi.outcome` | Publish cost | 1 | once | D |
| `crates/noxi-store/src/gc.rs` `collect_garbage` | span | `noxi.gc` | `noxi.gc.action`, `noxi.gc.deleted_paths`, `noxi.gc.freed_bytes`, `noxi.gc.lock_wait` (s) | How long does collection take and what does it free? | 1 | once | D |
| `crates/noxi-store/src/auto_gc.rs` `auto_gc`, when it collects | event log and span | `noxi.gc.auto` | `noxi.gc.freed_bytes` | Why did a build stall? | 1 | rare | D |
| `optimise.rs` `optimise`; `local.rs` `verify_store` | span | `noxi.store.optimise`, `noxi.store.verify` | path and byte counts, `noxi.outcome` | Maintenance cost | 2 | once | D |
| `local.rs` `register_valid_paths` | histogram | `noxi.store.db.write.duration` | none | Is SQLite contention the cause? | 1 | per transaction | D |

### 4.7 Daemon and remote builders

| Place | Kind | Name | Attributes | Question | Card. | Cost | Use |
|---|---|---|---|---|---|---|---|
| `crates/noxi-daemon/src/server.rs` `serve_listeners`, child branch only | span (SERVER) | `noxi.daemon.connection` | `noxi.client.trusted` (bool), `noxi.protocol.version` (string of a fixed set) | Connection lifetime and load | 1 | per connection | D |
| `connection.rs` `perform_op` | span | `noxi.daemon.<operation>` from the fixed `op` constants | `noxi.outcome`, `error.type` | Which operations are slow | ~45 | per operation; skip spans under 10 ms except failures, always count | D |
| `crates/noxi-daemon/src/client.rs` `handshake` and `with_conn` (callers pass the operation) | span (CLIENT) | `noxi.daemon.call` | `noxi.daemon.operation`, `noxi.outcome` | Client time spent waiting on the daemon | ~45 | per operation, same 10 ms rule | D |
| `ssh.rs` `start_command` | span | `noxi.ssh.connect` | `noxi.ssh.master_reused` (bool), `noxi.outcome` | Is SSH setup slow? No host | 1 | per connection | D |
| `crates/noxi-commands/src/build_remote.rs` `main` | spans (CLIENT) | `noxi.remote.select`, `noxi.remote.copy_in`, `noxi.remote.build`, `noxi.remote.copy_out` | `noxi.builder.protocol` (`ssh`, `ssh_ng`), `noxi.builder.index` (position in the builder list), `noxi.bytes`, `noxi.outcome` | Is offloading worth it? | 4 | per remote build | D |
| `build_remote.rs` `main`, around the loop that waits for a builder | histogram | `noxi.remote.wait.duration` | `noxi.wait.reason` | Waiting for capacity | 4 | on wait | D |

Connections refused by `serve_listeners` are not instrumented: they happen in the parent, which must not export.

### 4.8 `noxi system`, install and snapshots

| Place | Kind | Name | Attributes | Question | Card. | Cost | Use |
|---|---|---|---|---|---|---|---|
| `crates/noxi-system/src/rebuild.rs` `perform`, `rollback` | span | `noxi.system.operation` | `noxi.system.action` (`build`, `test`, `boot`, `switch`, `dry_activate`, `rollback`), `noxi.outcome`, `noxi.system.state_changed` (bool), `error.type` | Rebuild success and duration | 1 | once | D |
| `progress.rs` `Console`, observing `PhaseStarted`, `PhaseFinished` and failures | child spans | `noxi.system.phase.<phase>` from `snapshot::Phase` | `error.type` (diagnostic code) | Which phase is slow or failing? | 7 | per phase | D |
| Same, on `Kind::Diagnostic` | event log | `noxi.diagnostic` | `error.type`, `noxi.system.phase`, severity | Which failures happen? No title or notes | ~40 | per failure | D |
| Same, on activation `Units` | span attributes | | `noxi.units.started`, `.restarted`, `.stopped`, `.failed` (counts) | Size of an activation | n/a | once | D |
| `rebuild.rs` `perform`, `rollback` | counter | `noxi.system.operations` | `noxi.system.action`, `noxi.outcome`, `noxi.system.phase` (failures), `error.type` (diagnostic code), `noxi.duration_bucket` | How often do rebuilds fail, and where? | ~1500 | one local append | U |
| `recovery.rs` `main`, `snapshot.rs` `run`, `deploy.rs` `main`, `install.rs` `main`, `boot_space.rs` `main`, `candidate.rs` `run_command` | root span and counter from 4.2 only | | `noxi.command` | Are they used and do they fail? | n/a | once | D, U |

### 4.9 Ownership between client and daemon

Build, substitution, GC and store signals are emitted by the process that does the work. When the store is a daemon or remote, the client emits only `noxi.daemon.call` for that work. This prevents double counting.

The observer must therefore see only locally created activities. It hooks `Activity::new`, `Activity::result` and `Activity`'s `Drop` in `logger.rs`, not the free functions `start_activity`, `result` and `stop_activity`, which `client.rs` `process_stderr` calls directly to replay the daemon's activities.

### 4.10 Settings CLI, TUI and desktop app

| Place | Kind | Name | Attributes | Question | Card. | Cost | Use |
|---|---|---|---|---|---|---|---|
| `noxios-settings-cmd/src/cli.rs` `Cli::run`; `noxios-settings-tui/src/app.rs` `run`; `noxios-settings-gui/src/native.rs` `run` | counter | `noxios.settings.app_starts` | `noxios.settings.interface` (`cli`, `tui`, `gui`) | Which interfaces are used? (exists today) | 3 | once, one local append | U |
| `noxios-settings-core/src/session.rs` `finish_build`; `noxios-settings-cmd/src/apply.rs` `run_activation` | counter | `noxios.settings.activations` | interface, `noxios.settings.target` (`nixos`, `home_manager`), `noxios.settings.activation` (`configuration`, `packages`, `update`), `noxi.outcome`, `noxi.duration_bucket` | Do changes made through Settings apply? (exists today, plus `update`) | ~270 | once per apply, one local append | U |
| Same places | span | `noxios.settings.activation` | same plus `error.type` | Where does an apply spend time? | 1 | once per apply | D |
| `noxios-settings-core/src/search.rs` `load_catalog`, `search_packages`; `options.rs` `load_options` | histogram | `noxios.settings.search.duration` | `noxios.settings.search.kind` (`catalog`, `packages`, `options`) | Is search responsive? No query text | 3 | per search, in memory | D |

The duration buckets are those of `noxi.duration_bucket` in 4.2, which replace the current `DurationBucket` boundaries.

Settings runs `noxi` as a child. It may pass `TRACEPARENT` to that child only when diagnostics are on, so one trace covers an apply and the rebuild it starts. This does not hold for activation through `sudo`, which normally strips `TRACEPARENT` and `NOXI_OTEL`; that rebuild is a separate trace, and only if root has diagnostics on.

### 4.11 Where telemetry must not go

| Place | Why |
|---|---|
| VM instructions, thunks, function calls, builtins in `noxi/eval` | Hot loops; names reveal source; the existing developer profiler covers this |
| Per file, per NAR entry, per reference scanned, per chunk downloaded | Cost and unbounded volume |
| Inside the sandbox child between `fork` and `execve` (`sandbox.rs`, `hook.rs` `spawn`) | Only async-signal-safe calls are allowed there |
| Builder environment and builder output | Would change build results; output contains arbitrary text and secrets |
| Environment of `run`, `shell`, `develop`, `env` and `fmt` children | Behaviour must match CppNix; noxi adds nothing |
| Secrets handling: `netrc.rs`, `keys.rs`, askpass, signing, access tokens | No signal is worth the risk of a leak |
| Free-text logger messages, activity text and fields, `tracing::` messages, error messages | They contain paths, URLs and names; `Redactor` only removes known secrets, so it is not a privacy filter |
| `noxi-store/src/trace.rs` records | A local evidence file for `offline check`, full of names and paths |
| The daemon accept loop before `fork` | No threads or sockets may exist at fork time |
| `noxi hash`, `store path-from-hash-part` and similar pure helpers beyond the root span | Nothing to learn |

## 5. Privacy and consent

### 5.1 Never collected

In both systems by default, and in usage data with no option at all: source text and expressions; file contents; package, derivation, option, attribute, unit and input names; store paths and hashes; file paths; URLs, flake references and revisions; host names, user names, uids, IP addresses as attributes, SSH destinations; error messages, diagnostic titles and log lines; command arguments, environment values and search queries; secrets, keys and tokens.

The one exception is local diagnostics with `include_names = true` (or `NOXI_OTEL_INCLUDE_NAMES=1`), which adds derivation, input and unit names for the user's own collector. It never adds URLs, host names, arguments, error text or secrets.

This is enforced by types: instrumentation passes enums, numbers and a small `PublicName` wrapper that is only filled when the second opt-in is set. There is no API that accepts an arbitrary string.

### 5.2 Defaults and switches

Nothing leaves the machine from any noxi program without an explicit choice. Settings should change to match: `fresh_install` returns disabled, and the CLI, TUI and GUI may offer a one-time, unchecked choice that shows the disclosure.

| Control | Local diagnostics | Usage data |
|---|---|---|
| Turn on | `NOXI_OTEL=1`, or `diagnostics.enabled` in `$XDG_CONFIG_HOME/noxi/telemetry.json` or `/etc/noxi/telemetry.json` | `noxi telemetry usage on` (prints the disclosure and asks), or the Settings control |
| Turn off | `NOXI_OTEL=0`, the file, or `OTEL_SDK_DISABLED=true` | `noxi telemetry usage off`, or the control; also `NOXI_NO_TELEMETRY=1` and `NOXIOS_SETTINGS_NO_TELEMETRY=1` |
| `DO_NOT_TRACK` | Ignored: the user sends their own data to their own endpoint | Always suppresses; any value except empty, `0` or `false` counts |
| `CI` set, debug build, Settings VM build | Allowed: CI timing is a main use | Suppressed |
| See what is sent | `NOXI_OTEL=1 OTEL_TRACES_EXPORTER=console` writes to the file in `NOXI_OTEL_CONSOLE_FILE`, never to stderr | `noxi telemetry usage show` prints the exact pending payload and recipient; nothing else is in the request but standard HTTP headers |
| Status | `noxi telemetry status` (endpoint, signals, unsupported settings, last export result) | Same command |

The switch is not in `nix.conf`: CppNix would warn about an unknown setting and `noxi config show` would differ.

`OTEL_EXPORTER_OTLP_ENDPOINT` alone never enables anything. Developers and CI jobs often set it for their own applications.

`DO_NOT_TRACK` is a community convention, not an OpenTelemetry one. The site usually cited for it served unrelated content when checked, so the accepted values above are defined here.

The CLI's usage consent is separate from the Settings consent, with the same versioning rules. Settings disclosure text does not cover CLI commands.

### 5.3 Identifiers, root and shared machines

- Usage data has no installation ID, session ID, trace ID, `service.instance.id` or host name.
- Each user's consent applies only to that user's processes. `sudo noxi system switch` uses root's consent, which is off unless root turned it on, so usage data will contain few system rebuilds. The daemon never records or sends usage data.
- `sudo` may preserve `HOME` or `XDG_*`. Consent and state files are used only if owned by the effective user; otherwise usage data is off and nothing is written. A root process therefore never acts on a user's consent or leaves root-owned files in their directories.
- `/etc/noxi/telemetry.json` configures root processes, including the daemon. It enables other users' commands only if it sets `all_users: true`. For a user's process the order is environment, then the user file, then the system file. A client cannot set or redirect the daemon's export through `SetOptions` or any other request.
- Credentials for `OTEL_EXPORTER_OTLP_HEADERS` do not go in the telemetry file, which must stay readable when it applies to all users. The file may name a separate `headers_file`, which must be mode `0600`. noxi never copies these variables into builders.

### 5.4 Deletion and retention

With no identifier, the server cannot find one person's data, so it cannot delete it on request. The disclosure must say this. What it offers instead: `noxi telemetry usage off` deletes the unsent local aggregate; the server keeps only daily totals and deletes them after 90 days. The alternative, a resettable random ID that allows deletion, is decision 3.

### 5.5 Consent versions and draft disclosures

Stage 1 raises the version to 5 only to invalidate the version 4 consent that `fresh_install` wrote without asking. The texts below name the recipient and describe the new delivery, so they ship as version 6 in stage 7, and nobody's earlier answer carries over.

The CLI draft:

> Optional daily counts of which noxi commands ran and whether they succeeded, grouped by release, OS and CPU architecture, with coarse durations and noxi error codes. No IDs, names, paths, URLs, arguments, configuration or logs. Counts are kept on this machine and sent at most once a day to `<recipient>`, which sees your IP address while receiving them, does not store it, and keeps daily totals for 90 days. Nothing stored links counts to you, so sent counts cannot be deleted individually.

The Settings draft:

> Optional daily counts of app starts and completed rebuild or profile outcomes, grouped by release, interface, OS and CPU architecture, with target and coarse duration. No IDs, search text, package names, paths, configuration or logs. Counts are kept on this machine and sent at most once a day to `<recipient>`, which sees your IP address while receiving them, does not store it, and keeps daily totals for 90 days. Nothing stored links counts to you, so sent counts cannot be deleted individually.

## 6. Behaviour guarantees

- Telemetry never writes to stdout or stderr, never changes an exit status and never fails a command. Export errors are only visible in `noxi telemetry status`.
- Invalid or unsupported `OTEL_*` values disable the affected export silently.
- The logger's `set_sink` **replaces** rendering, so it must not be used. Add a separate read-only observer next to it, called from `start_activity`, `stop_activity`, `result` and `build_ended` before the renderer.
- Queues are bounded at 2048 spans and 512 log records; when full, drop and count the drop in `noxi.telemetry.dropped`. Metrics are aggregated in place with at most 2000 series.
- No retries in short commands. Long-running processes (daemon, LSP, repl, GUI) retry only the OTLP retryable codes, at most twice, with jitter.
- Exit flush is capped at 250 ms in total (`NOXI_OTEL_FLUSH_TIMEOUT_MS` overrides). `OTEL_EXPORTER_OTLP_TIMEOUT` caps single requests. A remote TLS endpoint may not finish within this, so short commands would lose data: point them at a local collector.
- No redirects. With `--offline`, only loopback endpoints are used.
- Offline use costs nothing: a refused loopback connection fails at once, and unreachable hosts are limited by the flush cap.

### 6.1 Process exits and forks

| Path | Handling |
|---|---|
| `cli.rs` `main_with_mode` normal return and the panic arm | Finish the root span and flush after the logger stops |
| `nix/execution.rs` `exec_store`, `cli.rs` `show_man_page`, `noxi-system/src/enter.rs`, `noxi-cli` `settings` | `exec` skips destructors: end the span and flush before it |
| `show_man_page_or_exit` | Flush before `process::exit` |
| `server.rs` child ending in `libc::_exit` | Create the exporter after `fork`, in the child; flush explicitly before `_exit`. A local client has normally disconnected by then |
| `nix-daemon --stdio` (including over SSH) | The peer may still be waiting for the process to exit, so the flush can add up to the cap |
| `server.rs` parent | Never starts a thread or opens an export socket |
| `nix/native/held.rs`, `nix/native/scratch.rs` `_exit` | Accept the loss and document it |
| Interrupts (`noxi_build::interrupt`) | Outcome `interrupted`, flush within the same cap |
| Builders | The builder environment is built from scratch and gets nothing from noxi's telemetry. With the sandbox off, a nested noxi could still read `/etc/noxi/telemetry.json`, so `all_users` is ignored when the process runs as a member of the build users group. A derivation can turn diagnostics on for itself; in the sandbox it then has no network unless it is fixed-output |

### 6.2 Trace context

- Read `TRACEPARENT` and `TRACESTATE` at start when diagnostics are on; ignore invalid values.
- Pass it only to noxi's own helpers: the built-in remote build hook (never a user-configured `build-hook`) and the `noxi` started by Settings. Never to builders, user hooks or `run`/`shell`/`develop` programs.
- Client to daemon, first version: nothing. The two traces are correlated by time.
- Client to daemon, later stage: a protocol feature `noxi-trace-context`, offered only when diagnostics are on. The worker protocol (1.38 and later) intersects feature lists, so a CppNix peer ignores it. Only if both sides negotiated it, the client sends the context in a new noxi-only operation. It must not travel in `SetOptions` overrides, because a CppNix daemon warns about unknown or restricted names. This changes handshake bytes when on, so it needs reference tests against CppNix in both directions.
- Remote builders: `ssh-ng` can use the same feature when the far daemon is noxi. The legacy `ssh` serve protocol has no feature list, and prefixing the remote command with an environment variable would break forced commands, so it gets a client-side span only.

### 6.3 Performance budget

These are targets to verify, not measurements.

| Case | Target |
|---|---|
| Both off | No measurable change on `noxi --version` and `nix eval --expr 1` (under 0.5% or 0.2 ms); no new thread or socket; no code in evaluator hot loops |
| Usage on | At most 0.3 ms per command: one `O_APPEND` write of a line smaller than `PIPE_BUF` |
| Diagnostics on, local collector | At most 1% on evaluation benchmarks, 5 ms on short commands, 2 MiB resident memory |
| Diagnostics on, endpoint unreachable | At most 250 ms added at exit, never more |
| Binary size | At most 500 KiB added to `noxi` |

Measurement: the existing runner in `benchmarks/` against a release build, plus `hyperfine` (add it to `devenv.nix`, which does not list it) for the two start-up commands in four configurations: baseline commit, off, on with a local sink, on with a black-holed address. A test under `strace` asserts that the off case opens no socket and starts no thread beyond the baseline. Run when the machine is otherwise idle.

## 7. Client design

### 7.1 Crate

A new `crates/noxi-telemetry` with no dependency on the store or evaluator: the enums, a recorder (spans, metrics, events), OTLP encoding, the exporter and the usage aggregate. When off, every call is a check of one `OnceLock`.

Recommendation: use the generated types from `opentelemetry-proto` with `prost` (`http/protobuf`) and their JSON form (`http/json`), and send with `ureq`, which the store already uses. Do not use the full OpenTelemetry SDK: its batch processors start threads, which conflicts with the forking daemon and the sandbox, its trace support is still Beta, and a short command needs only "collect, then send once". The cost is that noxi owns queueing, sampling-free export and variable parsing. `grpc` is reported as unsupported in `noxi telemetry status`.

Honoured variables: `OTEL_SDK_DISABLED`, `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES`, `OTEL_{TRACES,METRICS,LOGS}_EXPORTER` (`otlp`, `console`, `none`), and the OTLP endpoint, protocol, headers, timeout, compression and certificate variables with their per-signal forms. No sampler variables in the first version.

### 7.2 Recording points

Prefer observers over new calls: the logger observer (4.4 to 4.6), the `Console` phase events (4.8), and explicit spans only at the functions listed. The same instrumentation must produce identical stdout, stderr and exit status, which the existing `reference_*` tests check when run with diagnostics on.

### 7.3 Usage delivery

A command cannot afford a TLS request at exit, so:

1. At exit, or just before an `exec` in `run`, `shell`, `develop` and the like (outcome `handed_off`), it appends one line holding the day number and enum values to `$XDG_STATE_HOME/noxi/usage.log`, under a shared lock (file capped at 256 KiB; when full, new lines are dropped).
2. If the newest send stamp is older than 24 hours, it starts a sender and does not wait. The sender is the current executable run with a private `__telemetry-send` argument, so `nix`, `nix-build` and the other binaries do not need `noxi` installed. It is double-forked into a new session with standard input, output and error on `/dev/null` and every other descriptor closed; otherwise `$(nix eval ...)` could wait for it.
3. The sender takes an exclusive lock, renames the file, releases the lock, and then reads the renamed copy. It rechecks consent and every override, drops lines older than 30 days, turns the rest into delta sums (clamped to 1000 per point, at most 256 points, excess discarded), deletes the copy, and makes one request with a 5 s timeout. A failure loses that data; there is no retry and no backlog.

The resource is only `service.name`, `service.namespace`, `service.version`, `os.type` and `host.arch`. Timestamps are the day boundaries, not event times. The encoding is OTLP/HTTP JSON, so `usage show` prints what is sent. Settings uses the same aggregate and sender, with its own file and consent. The recipient is a compile-time constant and `OTEL_*` variables never affect usage data.

This contradicts the current "No retries or offline history" text, which is why the disclosure changes.

## 8. Collection server

### 8.1 Options

| Option | For | Against |
|---|---|---|
| A. Standalone bun service with SQLite | One process, stores only totals, easy to audit, smallest cost | Views are a report command, not dashboards |
| B. OpenTelemetry Collector in front of the bun service | Battle-tested receiver, TLS, batching | Second component and configuration; allow-list and aggregation still have to be written |
| C. Collector with Prometheus or ClickHouse and Grafana | Dashboards and queries | Much more to run and secure; tempts collecting more |
| D. Hosted observability vendor | No server to run | A third party becomes a recipient of every user's IP and data |

Recommendation: A. It is what the existing Rust receiver already does, in TypeScript and OTLP. A Collector can be added in front later without changing clients.

### 8.2 Design

- **Location:** `telemetry-server/` at the repository root, a bun project with `src/`, `test/`, `allowlist.json`, `package.json` and `bun.lock`. No runtime dependencies; `bun:sqlite` and `Bun.serve`. Add `pkgs.bun` to `devenv.nix`, which does not have it.
- **Transport:** `POST /v1/metrics`, `application/json` only, `Content-Encoding` none or gzip. `/v1/traces` and `/v1/logs` return 404; protobuf returns 415. The OTLP specification says servers SHOULD also accept protobuf; no noxi usage client sends it. `GET /health` returns 204.
- **Responses:** 200 with `partialSuccess.rejectedDataPoints` when some points fail the allow list, 400 when the request is malformed or nothing is acceptable, 413, 415, 429 with `Retry-After`, 503.
- **Allow list:** `allowlist.json` names the scope, metric names, resource keys, attribute keys and every allowed value; only delta monotonic sums with values from 1 to 1000; versions must match `x.y.z`; timestamps no older than 31 days and no more than 1 day ahead. Unknown keys reject the point. A Rust test in `noxi-telemetry` and a bun test read the same file and the same fixtures, so client and server cannot drift.
- **Limits:** 32 KiB compressed, 128 KiB decompressed (enforced while streaming), 256 points per request, 5 s per request, 32 concurrent, 600 requests a minute in total, 20 a minute per address, 20000 new groups a day.
- **Abuse:** an open-source client cannot keep a secret, so there is no authentication on ingest and counts can be forged. Limits, value caps and the allow list bound the damage; treat the numbers as indicative. Administrative access is SSH only; there is no web admin.
- **IP addresses:** never written. The service listens on loopback and takes the client address from the forwarded header set by that local proxy, never from a direct peer. The per-address limit is an in-memory table keyed by a hash with a random daily salt. The TLS proxy must have access logs off and must not log addresses in errors; the NixOS module sets this and a test reads the generated configuration.
- **Storage:** SQLite `daily_counts(day, metric, resource, attributes, total)`, `secure_delete=ON`, mode `0600`, no raw requests. Rows older than 90 days are deleted at start, on insert and hourly. Back up totals only, with the same 90-day expiry.
- **Viewing:** `bun run report --days 30` prints tables or CSV on the server. Anything published later hides groups under 10.
- **Tests:** `bun test` for decoding, every allow-list rule, size and gzip-bomb limits, rate limits, partial success, expiry, and that no address or body reaches disk or logs; one end-to-end test that sends the Rust client's fixture over loopback.
- **Packaging:** a `telemetry-server` package in `flake.nix` wrapping `bun` and the sources, a flake check running the tests, and `nix/telemetry-server-module.nix` with a hardened systemd unit (`DynamicUser`, `StateDirectory`, no capabilities, `ProtectSystem=strict`) and a Caddy virtual host.
- **Deployment and cost:** one small virtual server is far more than enough. Hetzner listed its smallest regular-performance type (CPX02, 1 vCPU, 1 GB, 20 GB) at EUR 5.49 to 6.49 a month excluding VAT, depending on location, and marked it unavailable when checked (https://www.hetzner.com/cloud/regular-performance). Budget roughly EUR 5 to 10 a month plus a domain; that range and the domain price are estimates.

## 9. Stages

Each stage can be reviewed and shipped alone. No usage data can leave a machine until stage 8.

| Stage | Work | Depends on | Tests | Done when |
|---|---|---|---|---|
| 1. Consent fix | `fresh_install` off; `save` never creates consent; broaden `DO_NOT_TRACK`; consent version 5; document usage data in `docs/settings.md` | none | Extend the unit tests in `telemetry.rs` and `settings.rs`, including a theme save with no file | A fresh install reports `Disabled` before and after any preference save |
| 2. Core crate | `noxi-telemetry`: configuration, enums, recorder, OTLP encoding, bounded exporter; remove unused root entries; `noxi telemetry status` | none | Encoding fixtures; variable precedence; refused and black-holed endpoints stay within the cap | A test program exports to a local Collector, and the off case makes no socket |
| 3. Command and system signals | 4.2, 4.3, 4.8, exit paths in 6.1, `TRACEPARENT` input | 2 | `reference_*` suites with diagnostics on; recording-sink assertions; a canary test with secret-looking paths and names that must not appear in any payload | Output and exit status unchanged; budget in 6.3 met; documented in `docs/telemetry.md` |
| 4. Build, store, fetch, cache signals | 4.4 to 4.6, logger observer | 3, and `pain-points-next` merged | Same canary and reference tests; cardinality test | A traced build shows fetch, substitute, wait and build time |
| 5. Daemon and remote builders | 4.7, fork-safe initialisation, `/etc/noxi/telemetry.json`, NixOS module option | 4 | Daemon tests with several connections; untrusted client cannot change the endpoint; no thread in the parent | Daemon export works under systemd socket activation and adds no client latency |
| 6. Server | Section 8, not deployed | allow list from 2 | `bun test`, flake check, module evaluation | It accepts the fixtures and rejects everything else |
| 7. Usage client | Aggregate, sender, `noxi telemetry usage`, Settings moved to it, consent version 6 and the 5.5 texts, real preview, Rust receiver removed; recipient still `None`, so consent cannot yet be given | 1, 2, 6 | Consent revocation between record and send; override matrix; loopback end to end | `usage show` equals the request bytes the server receives in a test |
| 8. Go live | Deploy the server, set the recipient, publish the privacy text | 7, all decisions | A staging run from one consenting machine | The report command shows that machine's counts and no address is on disk |
| 9. Later, optional | `noxi-trace-context` across the daemon and `ssh-ng`; 4.10 diagnostics spans | 5 | Reference protocol tests both ways | One trace spans client and daemon |

## 10. Decisions for Rajveer

| # | Decision | Recommendation |
|---|---|---|
| 1 | Should fresh Settings installs stop enabling usage data? | Yes, off by default, and ship stage 1 even if nothing else is approved |
| 2 | Should the noxi CLI send usage data at all, or only Settings? | Yes, opt-in, with a consent separate from Settings; count native and compatibility commands alike |
| 3 | No identifier (no individual deletion, no unique-user counts) or a resettable random ID? | No identifier |
| 4 | Is a local daily aggregate acceptable, replacing "no offline history"? | Yes; without it CLI data is mostly lost |
| 5 | Who runs the server, under which domain, and what does the privacy text name as controller? | One small EU server you control; settle this before stage 8. It may carry legal duties (for example under GDPR) that this plan does not assess |
| 6 | Hand-built exporter on `opentelemetry-proto`, or the official SDK? | Hand-built, for fork safety and start-up cost |
| 7 | Allow derivation and input names in local diagnostics behind a second switch? | Yes, off by default |
| 8 | Include diagnostic codes and build totals in usage data? | Codes yes; build totals later, only if a concrete question needs them |
| 9 | Under root's own consent, `sudo noxi system switch` is almost never counted. Accept that, or let root use the invoking user's consent? | Accept it; borrowing consent across users is harder to explain and to secure |
