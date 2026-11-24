# noxi

The `noxi` native command for the noxi engine. Release `0.0.5` is an incomplete preview that evaluates pure Nix expressions. APIs and command behavior may change.

```sh
cargo install noxi --version 0.0.5 --root "$HOME/.local/noxi-preview"
"$HOME/.local/noxi-preview/bin/noxi" eval --expr '1 + 2'
"$HOME/.local/noxi-preview/bin/noxi" eval --file ./example.nix
"$HOME/.local/noxi-preview/bin/noxi" --version
```

Evaluation is strict and prints an evaluator value. The command supports only the forms above. Reading `--file` loads the expression text; it does not enable impure evaluation or read-only glue. There are no builds, store operations, source fetchers, or flake commands yet. Complete Nixpkgs/NixOS evaluation and reference compatibility remain unqualified. Install alongside system Nix; this preview cannot replace it.

The CLI is licensed GPL-3.0-only, in [LICENSE](LICENSE), like the evaluator and the other crates it links. Binary distribution must meet the GPL terms and preserve dependency notices. See [PROVENANCE.md](PROVENANCE.md).
