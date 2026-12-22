# noxi-eval provenance

## Source

The compiler, bytecode VM, builtins, value types, evaluation I/O abstractions, diagnostics and evaluator tests come from `snix/eval/` in [Snix](https://git.snix.dev/snix/snix), revision `22ca63bdb71c221001526304eca934385fb47c26` (2026-09-24), imported on 2026-09-25. The upstream package was `snix-eval`. Parsing uses the separately distributed `rnix` crate; its source is not vendored. The import history for all Snix-derived crates is in [../PROVENANCE.md](../PROVENANCE.md).

Snix and earlier upstream contributors keep their authorship, recorded in upstream history. The README keeps the upstream dedication to rnix-parser author jD91mZM2.

Other copied material:

- `src/tests/nix_tests/` holds Nix language cases from https://github.com/NixOS/nix/tree/2.3.16/tests/lang, imported through Snix, plus cases from later Nix releases. Nix authors keep their authorship.
- `src/compiler/imported-drv-to-derivation.nix` adapts `src/libexpr/imported-drv-to-derivation.nix` from [CppNix 2.35.2](https://github.com/NixOS/nix/tree/2c73b59da29606068c0c98db015dd3a66955525d). Only layout and the source notice changed.
- `src/tests/noxi_tests/` holds upstream evaluator cases and local additions. The local name does not claim authorship of the imported cases.

## License

The package, including the copied Nix files, is distributed under GPL-3.0-or-later; [LICENSE](LICENSE) holds the text. Snix's code is GPL-3.0 upstream, and the Nix files are LGPL-2.1-or-later upstream.

## Local changes

Local history is at https://github.com/SINGH-RAJVEER/nix-rs under `crates/noxi/eval/`. Changes include the package, import and test-path renames, hard-tab formatting, checked integer arithmetic, negation and division by zero following CppNix 2.35.2's `src/libexpr/primops.cc`, explicit-directory evaluation for fileless expressions, and search-path inspection. Later behavior changes are recorded in [CHANGELOG.md](../../../CHANGELOG.md).
