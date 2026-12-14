# noxi-commands provenance

The command driver is project-owned source at https://github.com/SINGH-RAJVEER/nix-rs under `crates/noxi-commands/`. Initial release `0.1.0` contains the `nix-instantiate` binary and `instantiate` library module. Project ownership does not imply authorship of the linked evaluator and glue, whose original contributors and source scopes are recorded in their packaged provenance files.

The behavior reference is [CppNix 2.35.2](https://github.com/NixOS/nix/tree/2c73b59da29606068c0c98db015dd3a66955525d), revision `2c73b59da29606068c0c98db015dd3a66955525d`. Argument processing, attribute selection, automatic function calls, output, and read-only evaluation follow `src/nix-instantiate/nix-instantiate.cc` and `src/libexpr/attr-path.cc` as implemented so far. That reference source is LGPL-2.1-or-later, with its license at https://github.com/NixOS/nix/blob/2c73b59da29606068c0c98db015dd3a66955525d/COPYING.

This package bundles no imported Snix module tree or copied Nix fixture suite. It depends on the GPL-3.0-only Snix-derived evaluator and adapted glue, rooted in Snix revision `22ca63bdb71c221001526304eca934385fb47c26` at https://git.snix.dev/snix/snix. Glue separately bundles LGPL Nix expressions. [LICENSE](LICENSE) supplies GPLv3 for this command package; dependent source notices remain applicable to distributed binaries.

This preview only implements part of `nix-instantiate --eval`. It does not instantiate into a writable store, build, fetch, substitute, or provide full CppNix command behavior. Its binary name can shadow CppNix; the README documents isolated installation. No complete reference-release or system-rebuild qualification is claimed.

Release `0.1.1` corrects relative-path handling for callers that supply an evaluation directory and requires evaluator `0.2.1` and glue `0.1.1`. It adds no copied source or new license scope.

## Bundled CppNix files

The following material comes from CppNix 2.35.2, revision `2c73b59da29606068c0c98db015dd3a66955525d`. They keep LGPL-2.1-or-later and the Nix authors' authorship; [COPYING](COPYING) reproduces the LGPL 2.1 text from that revision.

- `src/nix/get-env.sh` is a byte-for-byte copy of `src/nix/get-env.sh`. It carries no notice of its own because `nix develop` adds its exact text to the store, and any change would change the resulting store paths.
- `src/nix/help-pages.json.zst` contains the generated modern command and store help pages as redirected terminal text and raw Markdown. Regenerate from the pinned binary with `python3 scripts/nix-help-pages.py target/nix-reference/bin/nix`.
- The setting metadata that `nix config show` prints is in `noxi-build` (`src/config-settings.json`); see its `PROVENANCE.md`.

## Devenv bootstrap

`src/nix/devenv.nix` adapts the module bootstrap from [cachix/devenv](https://github.com/cachix/devenv/blob/50b339bab7c7cfefd7786c2ee9f31b2afd6d486c/devenv-nix-backend/bootstrap/bootstrapLib.nix) at revision `50b339bab7c7cfefd7786c2ee9f31b2afd6d486c`, under Apache-2.0. Noxi supplies configuration and resolved inputs from Rust and invokes the upstream module definitions directly. The Apache-2.0 text is included in the repository's third-party notices.
