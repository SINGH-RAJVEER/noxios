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

- Lookup path results (`<nixpkgs>`, `builtins.findFile`): the entry that had the file, the entries that were tried, the path, whether it is built into noxi, in the store or outside of it, and what tells its contents apart. For Nixpkgs, the release and revision that the tree states are shown as a label. The files read below the entry are counted. If the entry is a file, only that file belongs to it, and other files beside it are listed on their own. A name that was looked up with several results has an entry for each.
- Registry lookups of indirect flake references: what the reference became and which registry had the entry.
- Environment variables read by `builtins.getEnv`, and `NIX_PATH` if one of its entries was searched or `builtins.nixPath` was used.
- `builtins.currentSystem` and `builtins.currentTime`.
- Fetches that name no revision or hash, including flakes given on the command line, with the locked reference they led to.
- Files outside the project and the store, with what the evaluation did with each (read it, listed it, copied it with `builtins.path`, `builtins.filterSource` or a path in a string, asked for its type or whether it exists) and what it saw. The project is the closest directory above that is a Git or Jujutsu work tree, or the current directory; `--project DIR` names another. A work tree that holds more than the project, such as one of the whole home directory, makes all of its Nix code count as the project's own, so name the project then. A link in the project that leads out of it is reported by its target, which is shown if the link is one that the sources name. A copy that the code pins with `sha256` is not listed.

Variables that pure evaluation hides are listed apart: `builtins.getEnv` gives an empty string for them on every machine. The settings that shape an evaluation (`system`, `nix-path`, `pure-eval`, `allow-import-from-derivation` and others) are listed if they were set, by a file or a flag, whether or not they had an influence. The system is always listed, because it selects the outputs of a flake. Each entry says how to pin the input.

Not traced: what builders and import-from-derivation builds read, settings that are not listed, what fetchers use besides the sources, such as the configuration and credentials of Git, and files whose contents the command line passes on, as with `--arg-from-file`. The report lists these too, in JSON as `notTraced`.

## What is left out

A text is in a report only if it is known where it comes from and that nothing from there is a secret. Everything else is left out as a whole. No text is searched for a value to blank, because the evaluation can have cut, encoded or hashed it first. In text form `<left out>` takes its place. In JSON it is an object with what can be shown (`shown`), the reason (`withheld`) and, with a key, a digest (`digest`).

What the evaluation names, such as a path, a variable, a lookup or the address of a fetch, is shown in two cases:

- The evaluation had got nothing from outside when it asked for it, so the name is made of the sources alone. The sources are the `.nix` files of the project that were imported. Whether a file exists, its type, and that a variable is not set do not count as something from outside. Everything else does: a variable that is set, any file outside the project, a file of the project that is not Nix code, a copy into the store, a fetch (also a locked one), and files of the store and of the lookup path.
- Afterwards, the name is written as a whole in the code: any literal in the project's own code, or two that make a path. In the code of others and on the command line only what names something counts: a path, a `<name>`, the argument of `getEnv`; for the command line also the address of a fetch. Names that Nixpkgs always asks for, such as `NIXPKGS_ALLOW_UNFREE` or `~/.config/nixpkgs/config.nix`, are known. A name that is also a piece of a value or of a small file that was read is left out nevertheless. Of a path, the longest directory above it that is known is shown.

The rest follows from this:

- Values of environment variables and contents of files are never shown.
- A message, such as an error, is shown only if nothing at all came from outside, no fetch of something else and no build was started, and there is no code or withheld argument on the command line. This holds for errors of the project's own code, for example. In most evaluations that use Nixpkgs the message is left out if they fail. Run the command itself to see it.
- URLs and flake references are put together again from the parts that are known to be harmless. User names, passwords, parameters whose meaning is not known (all but `ref`, `rev`, `dir`, `narHash` and the like) and odd fragments are left out. A reference that cannot be taken apart with certainty is left out completely. `NIX_PATH` is split at colons, also at those of a URL, so an entry that can be a piece of a URL is left out, up to the last one with an `@` or, after unknown parameters, to the end.
- What a fetch led to is shown only if its address is, with the revision, date and count that the fetcher added. If there is no revision, the NAR hash is left out, since something small can be guessed from its hash. The same holds for the store path of a fetch. Nixpkgs trees are public, so theirs are shown.
- Of the command, the subcommand, known flags, paths, references, attribute paths and the settings listed above are shown. Values of `--argstr`, `--arg` and of any other flag or setting, code given with `--expr` or `--apply`, and everything after an unknown flag are left out.
- A value that is the path of a file that exists is shown as `<value of $NAME>` with the rest of the path, if that is known. The name of a variable may look like the value of that variable, but not like other values.

This leaves out more than the secrets. The entries of `NIX_PATH`, the tree and revision of `<nixpkgs>`, the variables that Nixpkgs reads and the files that the project names are shown in ordinary use. Left out are names that code computes from what it read, for example the files of a directory that was listed. With `--key-file` these have digests, so they can be compared.

Two things are not covered. The literals of the project's own code are shown, so a secret that is written there can be. And code can be written to give a secret away by which of its literals it uses.

With `--show-values`, everything is shown but the credentials of URLs, so do not pass such a report on.

The record of an evaluation, which has the raw texts, is in a directory that only the user can enter and in a file that only the user can read. It is removed at the end, also if the command is interrupted. If the process is killed (SIGKILL), the next one removes it, once it is a minute old.

To compare values without showing them, give the same `--key-file` on both machines, for example one made with `head -c 32 /dev/urandom`. The report then has an HMAC-SHA-256 of each value, of each outside file that was read and of each text that was left out. A plain hash, or one with a salt in the report, would let anyone with the report try likely values until one fits, and many variables have few likely values. The key is not in the report, only an identifier derived from it, so it has to be passed on by another way than the report and kept secret for as long as the values are.

## Comparing

`noxi inputs compare` distinguishes these results. An input is the same if both reports have something of it that settles that. It differs if both reports say what it was and that is not the same. It is in only one report if the other evaluation did not use it. It is not comparable if a report does not say enough: a value, an outside file or a text that was left out without a common key, a fetch without a revision or hash, or `builtins.currentTime`. If the command of one report failed, what only the other one has is not comparable either.

| Input | The same if |
| --- | --- |
| Lookup in the store | The NAR hash of the store path and the path below it are the same |
| `<nix/...>` | The built-in file is the same |
| Lookup outside the store | Everything that the evaluation did below the entry, also in the project, had the same result: contents, listings, copies, types, missing files, and fetches with a revision or hash. If one of these has no digest, or could not be read, the lookup is not comparable |
| Variable | Both are unset, or the digests or shown values are the same |
| Fetch, registry entry | The locked reference, with its revision or hash, is the same |
| Outside file | The same was done with it, with the same type, contents, listing or copy |
| Command, version of noxi, store directory, settings | The texts or their digests are the same |

The revision that a Nixpkgs tree states does not count, because a changed tree keeps it. If a name was looked up with several results, all of them have to be there on the other side. The exit status is 0 if everything was compared and is the same, 1 if something differs or is in only one report, and 2 if nothing is known to differ but something is not comparable, or if a command failed, which leaves its report incomplete.

The report names what was the same and by what that is known. With `--json`, `same` has these, `findings` everything else, and `notCompared` what no report covers: besides what is not traced, the files of the project itself, which are left to version control, and paths as such. `complete` says whether everything in the reports was compared. A report that lacks a field, has a value of the wrong type or names an input twice is refused, and so is one of another format version: make both with the same noxi.

Paths below the home directory are written with `~`, also in the digests of paths and of `NIX_PATH`, so that reports of two users can agree. `HOME` itself differs between them, and evaluating Nixpkgs reads it: `differs env HOME` is then expected and does not hide other differences.
