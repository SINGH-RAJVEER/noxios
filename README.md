# noxi specifications

The [root plan](PLAN.md) states the sole product direction: qualify the drop-in package manager first, then build the OS on it. The [MVP todo](TODO.md) tracks the work and release evidence. The documents in [docs/](docs/) define what the replacement engine and later OS must do and how their claims are verified. They are design specifications, not statements that the current workspace already implements the behavior.

The [Nix user experience comparison](NIX-PAIN-POINTS.md) maps reported problems in the language, package manager and NixOS to noxi implementations. The [gap list](NIX-GAPS.md) separates missing capabilities from unfinished work.

## Try the preview

The `noxi` preview exposes the supported modern commands with flakes enabled by default. Create a standalone project with `noxi flake init` and define its development shell in [devenv.nix](docs/development-environments.md#standalone-projects). Existing `flake.nix` projects use the standard flake interface. See [distribution](docs/distribution.md) for packaging and qualification status.

```sh
cargo install noxi
noxi eval --expr '1 + 2'
```

From a checkout, `nix run . -- eval --expr '1 + 2'` builds and runs the same command through the flake, `just` lists the development recipes, `just ci` runs the full local check, and `just eval-compare-reference` compares the preview with the pinned CppNix 2.35.2 reference. [Development](docs/development.md) describes each one.

## Specifications

| Document | Subject |
|---|---|
| [Product and architecture](docs/product.md) | Package-manager MVP, later OS behavior, engine modules, and shared interface |
| [Compatibility contract](docs/compatibility.md) | Exact meaning of a drop-in replacement and its release matrix |
| [Compatibility matrix](docs/compatibility-matrix.md) | Initial reference target and visible qualification status |
| [Reference inventory](docs/reference-inventory.md) | Everything CppNix 2.35.2 exposes, and what the pinned NixOS and Home Manager call |
| [System lifecycle](docs/system.md) | Installation, activation, upgrades, recovery, and authority |
| [Distributed computing and fleets](docs/distributed-computing.md) | Homogeneous and heterogeneous fleets, kubeadm/K3s, service topologies, load balancing, scaling, and coordinated recovery |
| [Boot and Secure Boot](docs/secure-boot.md) | Installer choice between systemd-boot and Lanzaboote, signing, enrollment, and recovery |
| [Interface behavior](docs/interfaces.md) | CLI, TUI, GUI, configuration edits, and parity |
| [Type checking](docs/type-checking.md) | `noxi types check`: static type inference for Nix files |
| [Declarative configuration workflow](docs/configuration-workflow.md) | Source of truth, staged edits, rebuild, runtime actions, and rollback |
| [Scoped application builds](docs/scoped-application-builds.md) | Planned user, machine, and project application changes without a full system generation |
| [Native projects and development environments](docs/development-environments.md) | Compatible flake environments, a dedicated devenv equivalent, optional native projects, and built-in server supervision |
| [noxios Settings](docs/settings.md) | Typed package operations, direct engine use, and declarative persistence |
| [Rebuild diagnostics and logging](docs/logging.md) | Rebuild phases, event schema, error rendering, output modes, and log tests |
| [Evaluation explanations](docs/evaluation-explanations.md) | `noxi why`: failure chains, recursion cycles, and the origin of store dependencies |
| [Static analysis and editor support](docs/static-analysis.md) | `noxi lint`, `noxi names`, `noxi fix --with` and `noxi lsp`: shape errors before evaluation, name resolution, embedded shell, language server |
| [Performance architecture](docs/performance.md) | Optimization hypotheses, CppNix prior art, compatibility constraints, and implementation order |
| [Benchmarks against CppNix](docs/performance-benchmarks.md) | Paired measurement protocol and 153 catalog scenarios across 18 families |
| [Verification and release](docs/verification.md) | Test oracles, differential tests, and release gates |
| [Starting a package](docs/package-init.md) | `noxi package init` for a source tree or URL |
| [Finding the package that holds a file](docs/file-index.md) | `noxi locate` and its index of the locked nixpkgs |
| [Licensing](docs/licensing.md) | GPL-3.0-or-later, copied code and where it comes from, dependency license checks |
| [Development environment](docs/development.md) | Pinned Rust shell and local check commands |
| [Flake and crate distribution](docs/distribution.md) | Installable preview, replacement milestones, and NixOS and Home Manager gates |
| [Native system commands](docs/system-commands.md) | `noxi system` build, test, boot, switch, dry-activate and rollback on top of the compatibility engine |
| [Store and build inspection](docs/store-inspection.md) | Roots and reclaimable space, fixed-output reuse, build differences, sandbox replay, and offline readiness |
| [Build scheduling](docs/build-scheduling.md) | Adaptive local build scheduling under memory pressure, and a remote builder pool with draining, availability, memory limits and measured costs |
| [Ambient inputs](docs/ambient-inputs.md) | `noxi inputs ambient` and `noxi inputs compare`: what an evaluation took from the machine, and how two machines differ |
| [Evaluation reuse](docs/evaluation-reuse.md) | `NOXI_EVAL_REUSE`: repeat the kept result of an evaluation whose inputs did not change, also for builds in a real store |
| [System snapshots](docs/snapshots.md) | The per-rebuild journal of source, lock, closure and generation, and `noxi snapshot` rollback |

Use [CONTEXT.md](CONTEXT.md) for project vocabulary. The copied CppNix tests remain in [tests/nix/](tests/nix/) with provenance in [verification](docs/verification.md#test-snapshot). The imported Rust crates live in `crates/noxi/`, and their extracted hash and flake reference code lives in `crates/noxi-hash/` and `crates/noxi-flakeref/`, with the upstream revision in `crates/noxi/PROVENANCE.md`; their current presence is not a compatibility result. `crates/compat-tests/` contains initial fixture checks and records known gaps. [CHANGELOG.md](CHANGELOG.md) records each crate's changes by version.
