# noxi-compat-derive provenance

## Source

The derive macros, attribute parsing and code generation come from `snix/nix-compat-derive/` in [Snix](https://git.snix.dev/snix/snix), revision `22ca63bdb71c221001526304eca934385fb47c26` (2026-09-24), imported on 2026-09-25. The import history for all Snix-derived crates is in [../PROVENANCE.md](../PROVENANCE.md).

Snix and earlier upstream contributors keep their authorship, recorded in upstream history.

## License

The package is distributed under GPL-3.0-or-later; [LICENSE](LICENSE) holds the text. Snix's code is GPL-3.0 upstream.

## Local changes

Local history is at https://github.com/SINGH-RAJVEER/nix-rs under `crates/noxi/nix-compat-derive/`. The package is named `noxi-compat-derive`, keeps the Rust library name `nix_compat_derive`, and still generates `nix_compat` paths. Other changes are formatting and dependency wiring. Compiler diagnostic tests live in the unpublished `nix-compat-derive-tests` package.
