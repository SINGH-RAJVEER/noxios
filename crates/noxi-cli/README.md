# noxi-cli

The `noxi` native command for the noxi engine. Builds from this checkout expose the supported modern commands with flake support enabled by default. APIs and command behavior may change.

```sh
cargo install noxi-cli --version 0.0.1 --root "$HOME/.local/noxi-preview"
"$HOME/.local/noxi-preview/bin/noxi" eval --expr '1 + 2'
"$HOME/.local/noxi-preview/bin/noxi" eval --file ./example.nix
"$HOME/.local/noxi-preview/bin/noxi" --version
```

Run `noxi flake init` to create a standalone `devenv.nix` project, `noxi env lock` to pin the inputs, and `noxi develop` to enter the shell. Standard flakes work with ordinary references such as `noxi build .#package`. Install the preview alongside system Nix while reference compatibility is being qualified.

The CLI is licensed GPL-3.0-only, in [LICENSE](LICENSE), like the evaluator and the other crates it links. Binary distribution must meet the GPL terms and preserve dependency notices. See [PROVENANCE.md](PROVENANCE.md).
