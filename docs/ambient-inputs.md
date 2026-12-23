# Ambient inputs of an evaluation

`noxi inputs ambient -- COMMAND` runs a `noxi` command and reports what its evaluation took from the machine instead of from its sources. `noxi inputs compare A B` names what differs between two such reports, made on two machines or at two times.

```
noxi inputs ambient -- eval --file default.nix hello
noxi inputs ambient --json --key-file ~/shared-key -- build --file default.nix > here.json
noxi inputs compare here.json there.json
```

COMMAND is one of `eval`, `build`, `env show`, `flake show`, `flake check` and `flake metadata`. `build` runs with `--dry-run`, `flake check` with `--no-build`, and lock files are not written. The evaluation cache is off, because a cached result would hide what it was made from. `env show` evaluates the environment of a standalone project and takes no flags. The output of the command is not shown. If the command fails, the report covers what it evaluated until then and the exit status is 1.

## What is reported

The evaluator reports each use as it happens, so an input that is only mentioned in code that was not evaluated is not in the report.

- Lookup path results (`<nixpkgs>`, `builtins.findFile`): the entry that had the file, the entries that were tried, the path, and for Nixpkgs the release and revision that the tree contains. The files read below it are counted.
- Registry lookups of indirect flake references: what the reference became and which registry had the entry.
- Environment variables read by `builtins.getEnv`, and `NIX_PATH` if one of its entries was searched or `builtins.nixPath` was used.
- `builtins.currentSystem` and `builtins.currentTime`.
- Fetches that name no revision or hash, including flakes given on the command line, with the locked reference they led to.
- Files outside the project and the store. The project is the closest directory with `.git` or `.jj`, or the current directory; `--project DIR` names another. A link in the project that leads out of it is reported by its target.

Variables that pure evaluation hides are listed apart: `builtins.getEnv` gives an empty string for them on every machine. The settings that shape an evaluation (`system`, `nix-path`, `pure-eval`, `allow-import-from-derivation` and others) are listed if they were set, by a file or a flag, whether or not they had an influence. The system is always listed, because it selects the outputs of a flake. Settings that can hold secrets, such as `access-tokens`, are left out. Each entry says how to pin the input.

Not traced: what builders and import-from-derivation builds read, and settings that are read outside the evaluator.

## Values of variables

Values are not shown or recorded unless `--show-values` is given. If the value of a variable that was read is in an error message, a path or a URL of the report, `<value of $NAME>` takes its place; values shorter than three bytes are not looked for. User names and passwords in URLs are left out. A value that the evaluation changed first, for example by encoding it, is not recognised, so read a report of a failed command before passing it on.

To compare values without showing them, give the same `--key-file` on both machines, for example one made with `head -c 32 /dev/urandom`. The report then has an HMAC-SHA-256 of each value and of each outside file that was read. A plain hash, or one with a salt in the report, would let anyone with the report try likely values until one fits, and many variables have few likely values. The key is not in the report, only an identifier derived from it, so it has to be passed on by another way than the report and kept secret for as long as the values are.

## Comparing

`noxi inputs compare` distinguishes three results. An input differs if both reports say what it was and that is not the same. It is in only one report if the other evaluation did not use it. It is not comparable if a report does not say enough: a variable without a key, reports with different keys, a lookup path directory outside the store, or `builtins.currentTime`. The exit status is 0 if everything was compared and is the same, 1 if something differs or is in only one report, and 2 if nothing is known to differ but something is not comparable, or if a command failed, which leaves its report incomplete.

Paths below the home directory are written with `~`, so that reports of two users can agree. Nixpkgs trees in the store compare by the revision they contain. Elsewhere that file need not describe the tree, so such trees are not comparable.
