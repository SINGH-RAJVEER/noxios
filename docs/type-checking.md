# Type checking

`noxi types check FILE` infers the types of a Nix file and of the files it imports, and reports type errors without evaluating anything. It needs no annotations. The inference is copied from [tix](https://github.com/JRMurr/tix); see `crates/noxi-types/PROVENANCE.md`.

```console
$ cat bad.nix
{
  x = (1 + 2).foo;
}
$ noxi types check bad.nix
```

Errors and warnings go to standard error as `FILE:LINE:COLUMN: error[CODE]: message`. When there is no error, the type of each binding and of the file is printed. `--json` prints both as one JSON object. The exit status is 0 without errors, 1 with type errors, and 2 when the file cannot be checked.

| Option | Effect |
|---|---|
| `--context nixos` or `--context home-manager` | Types the module arguments, such as `config` and `pkgs`, of the file being checked. Imported files do not get them. |
| `--stubs PATH` | Loads type declarations from a `.tix` file or a directory of them. |
| `--no-default-stubs` | Starts without the built-in nixpkgs declarations. |

Comments can annotate types, and `# tix-ignore` and `# tix-nocheck` suppress diagnostics, as described in the tix documentation.

## Limits

This is an analysis tool and not part of evaluation: a reported error does not stop `noxi eval` or `noxi build`, and a clean report does not prove that evaluation succeeds. The built-in declarations are a small hand-maintained subset of nixpkgs. There is no `tix.toml` support, stub generation, or editor integration, and `noxi lsp` does not report these errors.
