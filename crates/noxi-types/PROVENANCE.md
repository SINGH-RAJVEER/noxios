# noxi-types provenance

The four crates below this directory are copied from [tix](https://github.com/JRMurr/tix), revision `dc1325b13600a978c5bd357ba7e512716dcfbda4`, under the MIT license kept as `LICENSE.tix` in each crate. noxi distributes the result as GPL-3.0-or-later.

| Crate | tix source |
|---|---|
| `noxi-types-ty` | `crates/lang_ty` |
| `noxi-types-comment` | `crates/comment_parser` |
| `noxi-types-ast` | `crates/lang_ast` |
| `noxi-types-check` | `crates/lang_check`, with the nixpkgs, NixOS and Home Manager stubs from `stubs/` |

The library names (`lang_ty`, `comment_parser`, `lang_ast`, `lang_check`) are kept, so the sources need no renaming. Changes: relative paths to the moved stubs and sources, rustfmt with this repository's settings, and removal of the property-based tests, the test files of `lang_ast` and `lang_check`, the benchmarks, and the inline tests of those two crates. The `check` driver in `crates/noxi-cli/src/types.rs` follows `run_check` and `load_stubs` in tix's `crates/cli` and `crates/project`.

Not copied: `tix.toml` project configuration, stub generation and verification, the language server, and the editor extensions.

The crates use their own rnix 0.11 and rowan 0.15 parser, separate from the evaluator's parser. A file that noxi evaluates can therefore be rejected here, and the reverse.
