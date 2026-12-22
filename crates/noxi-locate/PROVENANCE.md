# noxi-locate provenance

## Sources

`src/database.rs`, `src/files.rs`, `src/frcode.rs` and `src/package.rs` were copied on 2026-12-23 from [nix-index](https://github.com/nix-community/nix-index), revision `51eb1326291787e6adb60853ea84838a2f5d7986`, licensed BSD-3-Clause, copyright 2017 Benno Fünfstück and the nix-index contributors. [LICENSE.nix-index](LICENSE.nix-index) holds its copyright notice and terms.

Changes since the copy: the `clap` value parser of `FileType` and the debugging dump of the database reader are removed, the `grep` facade is replaced by its `grep-matcher` and `grep-regex` crates, the writer's thread count comes from the standard library, and the files are formatted with this repository's rustfmt settings.

`src/lib.rs`, `src/query.rs` and `src/build.rs` were written for noxi. `build.rs` reads the narinfo and `.ls` files of a binary cache in the way upstream's `hydra.rs` does; no code is copied from it.

## License

The package is GPL-3.0-or-later; [LICENSE](LICENSE) holds the text. The copied files keep the BSD-3-Clause notice.
