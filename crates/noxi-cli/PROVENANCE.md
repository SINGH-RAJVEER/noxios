# noxi provenance

The `noxi` command is project-owned source at https://github.com/SINGH-RAJVEER/nix-rs under `crates/noxi-cli/`, prepared for preview release `0.1.1`. Its own command parsing, file loading, and evaluation/output driver are GPL-3.0-or-later, with text in [LICENSE](LICENSE). This package bundles no imported Snix module tree or copied Nix fixture suite.

The command links `noxi-eval`, derived from `snix/eval/` in [Snix](https://git.snix.dev/snix/snix), revision `22ca63bdb71c221001526304eca934385fb47c26` dated 2026-09-24. That dependency keeps its original contributors' authorship. Its packaged provenance records borrowed modules, older LGPL Nix language fixtures, and local adaptations. Project ownership of the CLI does not claim authorship of the evaluator.

CppNix 2.35.2 at https://github.com/NixOS/nix, revision `2c73b59da29606068c0c98db015dd3a66955525d`, is the project's behavior reference. `noxi` has no direct CppNix command counterpart. The preview performs strict pure evaluation only, without read-only glue, store operations, builds, fetching, or flakes. No full language, Nixpkgs/NixOS, or drop-in compatibility qualification is claimed.

## nix-init and nurl

`src/package/init.rs` follows the source layout detection and builder choice of [nix-init](https://github.com/nix-community/nix-init) and the mapping from URLs to fetchers of [nurl](https://github.com/nix-community/nurl) (revision `d14e81525b1f74b15e2f5dc5a8faf1ff884bd1b8`; nix-init at `1fa1d550f4b983da53aea12e6adb5104af63363c`), both MPL-2.0, read on 2026-12-23. The code was written again for noxi's prefetch and command line rather than copied, and the file is kept under MPL-2.0; [LICENSE.mpl](LICENSE.mpl) holds the text. Upstream's interactive prompts, dependency resolution from package indexes, license file matching and the remaining fetchers are not included.
