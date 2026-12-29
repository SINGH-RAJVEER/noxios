# Telemetry

noxi and noxios Settings have two separate things under this name. Usage counts go to the project. Diagnostics go to an OpenTelemetry endpoint of your own and never to the project. Both are implemented in `crates/noxi-telemetry` and share one set of switches.

## Switches

| Key | What it covers | Default |
|---|---|---|
| `basic` | That noxi or a Settings app started, with its release, OS, CPU architecture and which of them it was | On |
| `commands` | Which noxi commands and system operations ran, their outcome, a coarse duration, and noxi's own error codes | Off |
| `activations` | Rebuilds and profile updates made in Settings, with target, outcome and coarse duration | Off |
| `diagnostics` | Traces, metrics and events of your own commands, sent to your endpoint | Off |
| `diagnostics-names` | Derivation and unit names in those diagnostics | Off |

The basic count is the only thing that is opt-out. It carries no ID, name, path, argument or configuration value.

Change a switch in any of these places; they all write `$XDG_CONFIG_HOME/noxi/telemetry.json`:

- Settings desktop app: Settings, Privacy.
- Settings terminal UI: Settings, Telemetry.
- `noxios-settings telemetry enable|disable KEY`, or `noxios-settings config set telemetry-KEY true|false`.
- `noxi telemetry enable|disable KEY`.

## Usage counts

A build sends usage counts only if it was built with `NOXI_TELEMETRY_RECIPIENT` set to the base URL of a receiver. No build from this repository sets it, so nothing is counted or sent today. There is no runtime override, so `OTEL_*` variables never affect usage counts.

Nothing is counted before a notice naming the recipient has been shown: on a terminal for native `noxi` commands and the Settings CLI, and on the first start of the Settings apps. The program that shows it counts nothing itself, and nothing is sent until a day later, so there is time to turn the count off. Changing another switch does not stand for the notice. Compatibility commands such as `nix-build` never print it.

Counts are also off when `NOXI_NO_TELEMETRY`, `NOXIOS_SETTINGS_NO_TELEMETRY` or `DO_NOT_TRACK` is set to anything but `0`, `false` or nothing, in CI, in debug builds, in Settings VM builds, and when the telemetry file is malformed or belongs to another user. An opt-out made in an earlier Settings release still turns the basic count off.

A command appends one line to `$XDG_STATE_HOME/noxi/usage.log`. At most once a day a detached copy of the program adds the lines up per day and posts them as OTLP/HTTP JSON delta sums to `/v1/metrics`. A failed send is dropped. Turning a category off deletes its unsent lines.

`noxi telemetry show`, `noxios-settings telemetry show`, or the pending-report view in the Settings apps print exactly what the next send would carry. `noxi telemetry status` prints each switch and why it is or is not in effect.

Each new disclosure version drops the `commands` and `activations` opt-ins until you turn them on again. An opt-out of the basic count is kept.

## Diagnostics

Turn them on with the `diagnostics` switch or with `NOXI_OTEL=1`; `NOXI_OTEL=0` or `OTEL_SDK_DISABLED=true` turns them off for one command. `noxi telemetry endpoint URL` saves an endpoint; the default is `http://localhost:4318`.

These standard variables are read: `OTEL_EXPORTER_OTLP_ENDPOINT`, `_HEADERS`, `_PROTOCOL` (`http/protobuf` by default, or `http/json`), `_TIMEOUT` and their per-signal forms, `OTEL_TRACES_EXPORTER`, `OTEL_METRICS_EXPORTER`, `OTEL_LOGS_EXPORTER` (`otlp`, `console` or `none`), `OTEL_RESOURCE_ATTRIBUTES`, `OTEL_SERVICE_NAME` and `TRACEPARENT`. `console` writes to the file named by `NOXI_OTEL_CONSOLE_FILE`. gRPC, compression and custom certificates are not supported.

The export happens once, when the command ends, and is given 250 ms (`NOXI_OTEL_FLUSH_TIMEOUT_MS`). Export errors are never printed and never change an exit status; `noxi telemetry status` shows the last result.

Attribute values come from fixed sets, so paths, URLs and arguments cannot be recorded. Derivation and unit names appear only with `diagnostics-names` or `NOXI_OTEL_INCLUDE_NAMES=1`.

An administrator can write `/etc/noxi/telemetry.json`, for example with `{"diagnostics": true, "all_users": true, "endpoint": "http://localhost:4318"}`. It applies to root, including the daemon, and with `all_users` to other users. It only affects diagnostics, never usage counts. With `all_users`, diagnostics are on also for a user who has them off; `NOXI_OTEL=0` still stops them. `DO_NOT_TRACK` is about usage counts and does not affect diagnostics. On NixOS, declare it with `environment.etc."noxi/telemetry.json".text`.

| Span or metric | Covers |
|---|---|
| `noxi` | One command |
| `noxi.eval`, `noxi.fetch`, `noxi.flake.lock`, `noxi.download`, `noxi.substitute` | Evaluation, inputs and caches |
| `noxi.realise`, `noxi.build`, wait timers | Building and waiting for locks, slots and memory |
| `noxi.store.*` | Garbage collection, optimisation and verification |
| `noxi.daemon.connection`, `noxi.daemon.<operation>`, `noxi.daemon.call` | The daemon, from both sides |
| `noxi.ssh.connect`, `noxi.remote.*` | Remote builders |
| `noxi.system.operation`, `noxi.system.phase.<phase>`, `noxi.diagnostic` | Rebuilds and their failures |
| `noxios.settings.activation` | An apply started in Settings |

A rebuild started by Settings is a separate trace from the Settings span. Trace context does not cross the daemon protocol, `ssh-ng` or the build hook.

## Receiver

`telemetry-server/` is the receiver for usage counts: a bun service that accepts OTLP JSON metrics on loopback, refuses every metric and attribute not named in `allowlist.json`, and keeps daily totals in SQLite for 90 days. It writes no request and no address. Command names, releases and error codes are checked by their form and not against a list. `crates/noxi-telemetry/fixtures/usage.json` is checked by both the Rust client's tests and the server's, so the two cannot drift.

```sh
cd telemetry-server
bun test
NOXI_TELEMETRY_DB=counts.sqlite bun run start
NOXI_TELEMETRY_DB=counts.sqlite bun run report --days 30 --csv
```

To deploy it, import `nixosModules.telemetry-server` from the flake and set `services.noxi-telemetry-server.enable` and `.domain`. The module runs it behind Caddy with access logs off, and answers errors itself so that Caddy does not log the address of a client while the receiver is down. Then build noxi and Settings with `telemetryRecipient = "https://that.domain"`. Before doing so, publish a privacy text that names who runs the server.

There is no authentication on ingest, because an open-source client cannot keep a secret. Counts can be forged, so treat them as indicative.
