# Licensing

noxi is licensed under the GNU General Public License, version 3 or (at your option) any later version: `GPL-3.0-or-later`. The full text is in the root [LICENSE](../LICENSE). Every workspace crate declares `license = "GPL-3.0-or-later"` and carries a copy of the same text in its own `LICENSE`, so a packaged crate is self-contained. The noxios Settings crates in `crates/settings/` are not published and share `crates/settings/LICENSE`, which their packages install.

There is no second license anywhere in the shipped tree. The per-crate LGPL `COPYING` files, the root `NOTICE`, the generated `THIRD_PARTY.md` and its cargo-about configuration were removed on 2026-12-22.

Versions already published on crates.io keep the license metadata they were published with (`GPL-3.0-only`, and `Apache-2.0` for early `noxi-cli` releases). The change applies from each crate's next published version.

## Code from other projects

Code copied or adapted from other projects is distributed as part of noxi under `GPL-3.0-or-later`. Its authors keep their authorship, and each crate's `PROVENANCE.md` records where the code came from and at which revision.

| Upstream | Revision | Upstream license | Where it is used |
|---|---|---|---|
| Snix, https://git.snix.dev/snix/snix | `22ca63bdb71c221001526304eca934385fb47c26` (2026-09-24) | GPL-3.0 | `noxi-eval`, `noxi-eval-builtin-macros`, `noxi-compat`, `noxi-compat-derive`, `noxi-hash`, `noxi-flakeref`, parts of `noxi-glue` |
| CppNix 2.35.2, https://github.com/NixOS/nix | `2c73b59da29606068c0c98db015dd3a66955525d` | LGPL-2.1-or-later | `imported-drv-to-derivation.nix` in `noxi-eval`; `derivation.nix`, `fetchurl.nix` and `call-flake.nix` in `noxi-glue`; `schema.sql` and `ca-specific-schema.sql` in `noxi-store`; `get-env.sh` in `noxi-commands`; the setting descriptions in `config-settings.json` in `noxi-build` |
| Nix 2.3.16 | `8c5b39875edb3b88f5825cc76d1cae91b3afd130` | LGPL-2.1-or-later | Most language test cases in `crates/noxi/eval/src/tests/nix_tests`, through Snix |
| devenv, https://github.com/cachix/devenv | `50b339bab7c7cfefd7786c2ee9f31b2afd6d486c` | Apache-2.0 | The module bootstrap in `crates/noxi-commands/src/nix/devenv.nix` |
| tix, https://github.com/JRMurr/tix | `dc1325b13600a978c5bd357ba7e512716dcfbda4` | MIT | The `noxi-types-*` crates in `crates/noxi-types`, and `noxi types check` |
| NixBox | nightly `nightly-20261213T200302Z.168` | GPL-3.0-or-later (from 0.5.4) | The noxios Settings crates in `crates/settings/` |
| nix-init and nurl, https://github.com/nix-community | see `crates/noxi-cli/PROVENANCE.md` | MPL-2.0 | The approach of `noxi package init` in `crates/noxi-cli/src/package/init.rs`, which is MPL-2.0 (`crates/noxi-cli/LICENSE.mpl`) |
| deploy-rs, https://github.com/serokell/deploy-rs | `0dda8bf218e333833cb7490fab343f86c5e26237` | MPL-2.0 | The confirm-or-roll-back protocol in `crates/noxi-system/src/confirm.rs`, which stays MPL-2.0 (`crates/noxi-system/LICENSE.deploy-rs`) |
| nix-index, https://github.com/nix-community/nix-index | `51eb1326291787e6adb60853ea84838a2f5d7986` | BSD-3-Clause | The database format and search in `noxi-locate`, whose notice is in `crates/noxi-locate/LICENSE.nix-index` |
| angrr, https://github.com/linyinfeng/angrr | `c5a1616fe1928e54186ecfd0e3fdf1a917267fa5` | MIT | The retention rules of `noxi store expire` and `touch`, whose notice is in `crates/noxi-commands/LICENSE.angrr` |

LGPL-2.1 section 3 lets the CppNix and Nix files be distributed under the GPL, and Apache-2.0 code can be included in a GPLv3 work. `get-env.sh` has no added notice, because `nix develop` adds its exact text to the store.

## Copied tests

The CppNix test snapshot in `tests/nix/` is a verbatim copy of upstream test data at tag `2.35.2`, recorded in [tests/nix-snapshot.lock](../tests/nix-snapshot.lock). It is not compiled into any executable and keeps upstream's own `tests/nix/COPYING`, so `just nix-snapshot-verify` can compare it object by object.

## Dependencies

`just licenses` runs `cargo deny check licenses` against [deny.toml](../deny.toml) over the non-dev graph on `x86_64-unknown-linux-gnu`. The accepted set contains only licenses compatible with distributing noxi under `GPL-3.0-or-later`: the permissive Apache, MIT, BSD, ISC, Zlib and similar terms, plus `GPL-3.0-or-later` for the workspace crates. Private crates are ignored. The recipe excludes the noxios Settings crates, so it covers what noxi ships. The Settings graph also has `option-ext` (MPL-2.0, through `directories`), which the accepted set does not list.

## Packaged files

The flake package installs the root `LICENSE` and every crate's `LICENSE` and `PROVENANCE.md` under `share/doc/noxi`, keeping their relative paths. Its `meta.license` is `lib.licenses.gpl3Plus`.
