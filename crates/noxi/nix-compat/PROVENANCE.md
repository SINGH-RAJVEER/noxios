# noxi-compat provenance

## Source

This package adapts `snix/nix-compat/` from [Snix](https://git.snix.dev/snix/snix), revision `22ca63bdb71c221001526304eca934385fb47c26` (2026-09-24), imported on 2026-09-25. Borrowed scopes include store paths, ATerm derivations, NAR and narinfo formats, path info, realisations, configuration parsing, Git formats, fetcher declarations, wire codecs, daemon protocol types, and the upstream tests and data. The import history for all Snix-derived crates is in [../PROVENANCE.md](../PROVENANCE.md).

Snix and earlier upstream contributors keep their authorship, recorded in upstream history. The package rename makes no claim of original authorship.

## License

The package is distributed under GPL-3.0-or-later; [LICENSE](LICENSE) holds the text. Snix's code is GPL-3.0 upstream.

## Local changes

Local history is at https://github.com/SINGH-RAJVEER/nix-rs under `crates/noxi/nix-compat/`. The package is named `noxi-compat` and keeps the Rust library name `nix_compat`. Changes include formatting, dependency aliases, hash and flake reference modules extracted to `noxi-hash` and `noxi-flakeref` with reexports, store-path ordering, byte-preserving derivation fields, derivation parsing and hashing following CppNix 2.35.2, worker-protocol fixes, the downstream content-addressed placeholder helper, and the new `cppnix_json` and `cppnix_serve` modules.

The behavior reference is [CppNix 2.35.2](https://github.com/NixOS/nix/tree/2c73b59da29606068c0c98db015dd3a66955525d), especially `src/libstore/derivations.cc`, the store-path and JSON implementations, `worker-protocol.cc` and `serve-protocol.cc`. No CppNix source is copied into this package.
