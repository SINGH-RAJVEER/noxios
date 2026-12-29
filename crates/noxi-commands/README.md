# noxi-commands

The CppNix command line for the noxi engine, as a library and as programs with the names of the commands they replace: `nix`, `nix-build`, `nix-channel`, `nix-collect-garbage`, `nix-copy-closure`, `nix-env`, `nix-hash`, `nix-instantiate`, `nix-prefetch-url`, `nix-shell` and `nix-store`. They target the behavior of CppNix 2.35.2. This is a preview; the measured coverage and the open differences are in the [compatibility matrix](https://github.com/SINGH-RAJVEER/noxios/blob/main/docs/compatibility-matrix.md).

Most people want the [`noxi`](https://crates.io/crates/noxi) command, which has the same modern commands under one name and shadows nothing.

## Isolated installation

`cargo install noxi-commands` installs all of the programs above. In a Cargo bin directory early in `PATH` they take the place of the system's Nix. Install them into a prefix of their own and call them by their absolute path:

```sh
cargo install noxi-commands --root "$HOME/.local/noxi-commands-preview"
"$HOME/.local/noxi-commands-preview/bin/nix-instantiate" --eval --strict --expr '1 + 2'
```

They evaluate, build in a sandbox, substitute from binary caches, change profiles and collect garbage in the store they are given, so try them on a store of their own first, for example with `--store "$HOME/noxi-store"`.

GPL-3.0-or-later. See [LICENSE](LICENSE) and [PROVENANCE.md](PROVENANCE.md).
