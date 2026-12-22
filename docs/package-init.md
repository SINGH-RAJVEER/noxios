# Starting a package

```
noxi package init [--rev REV] [--builder NAME] [--output FILE] DIRECTORY|URL
```

`noxi package init` writes a first `package.nix` for a source tree and prints what it could not work out. It is a starting point to build and correct, not a finished package. CppNix has no such command.

For a directory the expression uses `src = ./.` and is written inside it. For a URL, `--rev` names the revision or tag; GitHub, GitLab and Sourcehut get their forge fetchers, other Git URLs `fetchgit`, and the hash comes from fetching the source. An existing file is never overwritten.

The builder follows the files at the top of the source: `Cargo.toml`, `go.mod`, `pyproject.toml` or `setup.py`, `package.json`, `meson.build`, `CMakeLists.txt`, `configure.ac` and `Makefile`, in that order. `--builder` chooses among `rust`, `go`, `npm`, `python`, `meson`, `cmake`, `autotools`, `make` and `plain`.

For Rust, native libraries are recognised from `-sys` crates in `Cargo.lock`. For Meson, CMake and Autotools the dependencies the build files ask for are listed in the notes, not translated into packages. Hashes of vendored dependencies are `lib.fakeHash`; the first build prints the value.

The approach follows [nix-init](https://github.com/nix-community/nix-init) and [nurl](https://github.com/nix-community/nurl), which do considerably more: interactive prompts, many more fetchers, dependencies looked up from package indexes and licenses read from license files.

## Limits

Only the top of the tree is read. Nothing is checked against Nixpkgs, so a package name in `buildInputs` is a suggestion. Fetching a URL uses noxi's flake fetchers; submodules and Git LFS are not handled, and a repository with `export-ignore` attributes can give a hash that `fetchFromGitHub` does not match.
