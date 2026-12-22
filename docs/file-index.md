# Finding the package that holds a file

`noxi locate` answers which nixpkgs attribute and output hold a file, such as `bin/dig`, `include/zlib.h` or `lib/libssl.so`. For executables alone, `noxi settings provides` needs no index of its own ([Settings](settings.md)). `locate` searches every file, at the cost of building the index first. None of this exists in CppNix.

```
noxi locate --build [--flake DIR] [--input NAME] [--system SYSTEM] [--nixpkgs DIR] [--cache URL]... [--scope ATTR]... [--jobs N]
noxi locate [--regex] [--whole-name] [--at-root] [--type r|x|d|s]... [--json] PATTERN
```

## Building the index

`--build` takes the nixpkgs that the `nixpkgs` input of the nearest `flake.lock` pins, or the directory named by `--nixpkgs`. It lists every package and output with noxi's `nix-env -qaP --out-path`, also inside `haskellPackages`, `rPackages` and `texlive.pkgs` (`--scope` replaces that list), then reads the narinfo and file listing of every store path in their closures from `https://cache.nixos.org`, or from each `--cache` in the order given (`http`, `https` or `file` URLs). Nothing is built or substituted.

The index is written to `$XDG_CACHE_HOME/noxi/locate/HASH-SYSTEM` (`~/.cache/noxi/locate` by default), where `HASH` is the NAR hash of the nixpkgs source. A new index replaces an old one only once it is complete.

Listing all of nixpkgs evaluates all of nixpkgs, which needs several GiB of memory, and reading the listings makes one request or two for every store path.

## Searching

The pattern is a literal part of the path, or a regular expression with `--regex`. `--whole-name` makes it match whole path components at the end, `--at-root` at the start of the store path, and `--type` keeps files, executables, directories or symlinks.

The answer comes only from the index of the source that is locked now, for the platform asked about. Without one the command says so and exits with 2; `--any-revision` searches the newest index for the platform instead and names what it was built from. `--db FILE` searches a [nix-index](https://github.com/nix-community/nix-index) database, such as one from [nix-index-database](https://github.com/nix-community/nix-index-database), whose revision noxi cannot know.

An attribute in parentheses does not provide the file itself: it depends on the store path that does. The command exits with 0 when something matched and 1 when nothing did.

## Limits

- Only what a cache has a listing for is searched. Unfree, broken and locally overlaid packages are absent, and `--build` reports how many store paths had no listing.
- The index applies no `config` or overlays of yours.
- Listings are not signed. An index is as trustworthy as the caches it was read from; it is used to find a package, never to install one.
