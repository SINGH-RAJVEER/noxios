# What noxi still lacks

As of 21 December 2026 at `bfeffb23`, the [comparison](NIX-PAIN-POINTS.md) identifies **17 needs without a first-party remedy** and **37 with partial support**. IDs match the evidence tables. The items below describe what would address the complaint. Some work may be better handled by integrations or upstream maintainers. The [MVP tracker](TODO.md) remains the source for release commitments.

**Status on 29 December 2026:** 32 of these 54 rows now have a reviewed remedy, and the lists below keep the earlier state. Without one are L07 (options from pinned inputs), O22 (separate work) and the 20 rows that were put off. See [what there is now](NIX-PAIN-POINTS.md#status-on-29-december-2026).

## No first-party remedy found

### [Nix language](NIX-PAIN-POINTS.md#nix-language)

| ID | Missing capability | Concrete outcome |
|---|---|---|
| L03 | Optional static checking | Catch incompatible argument and attribute shapes before the failing branch runs. Distinguish unknown types from definite errors. |
| L05 | Name resolution explanations | Show which lexical binding or `with` supplied a name and which alternatives were shadowed. |
| L07 | Project-aware editor support | Navigate to definitions and complete options against the project’s pinned inputs. Integrating an existing server is one possible route. |
| L08 | Embedded-language diagnostics | Identify when a shell expansion in a Nix string will be consumed by the wrong interpreter and show the intended escaping. |

### [Package manager and Nixpkgs](NIX-PAIN-POINTS.md#nix-package-manager)

| ID | Missing capability | Concrete outcome |
|---|---|---|
| P04 | Built-in task and service lifecycle | Bring up a project's dependent services, wait for readiness, surface failures and shut down without leaving processes behind. [Runtime design](docs/development-environments.md#further-design) |
| P11 | Executable and file index | Search for an executable such as `dig` and return the supplying package and output at the selected revision and platform. |
| P20 | Guided package authoring | Identify the relevant Nixpkgs builder and explain missing dependencies, hooks and sandbox assumptions for a new package. |
| P26 | Supported Darwin installation lifecycle | Install, upgrade, recover and uninstall a compatible macOS daemon and store on supported hardware. [Platform scope](docs/distribution.md) |
| P27 | Upstream availability and maintenance | Missing, broken or abandoned packages need packaging, review and ongoing maintenance. noxi could expose status and alternatives. The shared collection and its maintainers control actual availability. |
| P30 | Extensible flake output checks | Let a project teach inspection tools how to display and validate its own output types. |

### [NixOS](NIX-PAIN-POINTS.md#nixos)

| ID | Missing capability | Concrete outcome |
|---|---|---|
| O05 | Generated-file provenance | Trace a setting in a generated service file back to the module, option and expression that produced it. |
| O06 | Writable application state | Help separate immutable configuration from data that plugin managers and applications expect to change. This needs application-specific support. |
| O09 | Secret delivery | Provide a supported integration that provisions, rotates and delivers runtime secrets without putting plaintext in store objects or logs. |
| O11 | Guided Secure Boot | Connect boot media, signing, enrollment, verification and recovery in a tested installer journey. [Design](docs/secure-boot.md) |
| O12 | Boot-space planning | Estimate additional boot files before a switch and identify what can be removed while preserving chosen fallback generations. |
| O20 | Data-aware rollback | Detect incompatible service migrations before reverting. Require an appropriate backup or recovery plan for affected data. |
| O22 | Remote activation with recovery | Confirm remote health after a switch, recover on lost connectivity and coordinate dependent hosts. [Fleet design](docs/distributed-computing.md) |

## Remaining work where there is already an implementation

These groups account for all 37 partial rows. The [comparison](NIX-PAIN-POINTS.md) gives the working subset and source for each.

| IDs | What remains |
|---|---|
| L01, P01, P29 | Provide a single path from learning Nix to completing real tasks, with version-specific command guidance. |
| L02, L04, L06, L09 | Trace forcing, cycles and string dependencies to the expression a user can change. Separate the cause from framework calls. |
| L10, L11, P09 | Explain evaluation-time builds, limit unnecessary input work and demonstrate lower time and peak memory with equivalent outputs on both real workloads. [Measurements](docs/performance.md) |
| P05, P07, O08 | Show the source of inputs and ambient dependencies, flag duplicate revisions and diagnose incompatible Nixpkgs and Home Manager combinations. |
| P10, P12, P13 | Make searches consistently match the lock, show every provider of an installed package and support deliberate selection of another version. |
| P14, P15, O15 | Preview package, cache, disk and service effects, explain surprising rebuilds, build a candidate and reject stale edits before saving it. |
| P16, P17 | Prove offline readiness and estimate the space actually recoverable by removing a project or generation without losing required roots. |
| P19, P21, P31 | Explain fixed-output reuse, compare non-reproducible artifacts and reproduce failed sandbox conditions interactively. |
| P22, P23 | Schedule using resource pressure, measured job costs and changes in remote capacity. |
| P24, P25, P28 | Explain effective daemon decisions and credential sources without disclosing secrets. Track relevant advisories across the closure. |
| O02, O03, O04 | Finish independent application scopes, preserve complex handwritten configuration and explain option merges down to overridden values. |
| O07, O10 | Diagnose foreign binary dependencies and qualify the complete storage, installation and boot flow across hardware. |
| O16, O19, O21 | Report build failures by phase, recover configuration source safely and detect partial activation beyond profile links. |

## Suggested priorities

1. **Make failures explainable.** Start with one failing rebuild and show the user's expression, the selected inputs and the reason for each unexpected local build. This connects the [survey’s leading concerns](https://nixos.org/surveys/community/2025/) to L06, P07, P14 and O16.
2. **Make applying and reversing changes predictable.** Compare the candidate with the running system before saving it. On rollback, report separately which source, lock, generation and application data can be restored. O15, O19, O20 and O21 cover different failure modes.
3. **Measure iteration cost.** Keep both time and peak memory in the evaluation gate. Report search, source preparation and actual builds separately so improvements in a parser do not stand in for faster rebuilds. See L11, P09 and P10.
