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

Not traced: what builders and import-from-derivation builds read, and what fetchers use besides the sources, such as the configuration and credentials of Git. What the evaluation reads of their results is traced. The report lists these too, in JSON as `notTraced`.

## What is left out

A text is in a report only if it is known where it comes from and that nothing from there is a secret. Everything else is left out as a whole. No text is searched for a value to blank, because the evaluation can have cut, encoded or hashed it first. In text form `<left out>` takes its place. In JSON it is an object with what can be shown (`shown`), the reason (`withheld`) and, with a key, a digest (`digest`).

What the evaluation names, such as a path, a variable, a lookup or the address of a fetch, is shown in two cases:

- The evaluation had got nothing from outside when it asked for it, so the name is made of the sources alone. The sources are the `.nix` files of the project that were imported. Whether a file exists, its type, and that a variable is not set do not count as something from outside. Everything else does: a variable that is set, any file outside the project, a file of the project that is not Nix code, a copy into the store, a fetch (also a locked one), and files of the store and of the lookup path.
- Afterwards, the name is written as a whole in the code: any literal in the project's own code, or two that make a path. In the code of others and on the command line only what names something counts: a path, a `<name>`, the argument of `getEnv`; for the command line also the address of a fetch. Names that Nixpkgs always asks for, such as `NIXPKGS_ALLOW_UNFREE` or `~/.config/nixpkgs/config.nix`, are known. A name that is also a piece of a value or of a small file that was read is left out nevertheless. Of a path, the longest directory above it that is known is shown.

The rest follows from this:

- Values of environment variables and contents of files are never shown.
- A message, such as an error, is shown only if nothing at all came from outside, no fetch of something else and no build was started, and there is no code or withheld argument on the command line. This holds for errors of the project's own code, for example. In most evaluations that use Nixpkgs the message is left out if they fail. Run the command itself to see it.
- URLs and flake references are put together again from the parts that are known to be harmless. User names, passwords, parameters whose meaning is not known (all but `ref`, `rev`, `dir`, `narHash` and the like) and odd fragments are left out. A reference that cannot be taken apart with certainty is left out completely. A message that names an address with such a parameter is left out, also if that is the address of a store, such as `local?root=/r`. `NIX_PATH` is split at colons, also at those of a URL, so an entry that can be a piece of a URL is left out, up to the last one with an `@` or, after unknown parameters, to the end.
- What a fetch led to is shown only if its address is, with the revision, date and count that the fetcher added. If there is no revision, the NAR hash is left out, since something small can be guessed from its hash. The same holds for the store path of a fetch. Nixpkgs trees are public, so theirs are shown.
- Of the command, the subcommand, known flags, paths, references, attribute paths and the settings listed above are shown. A path with a `:` or `?` counts as a reference, since noxi can take it as one. Values of `--argstr`, `--arg` and of any other flag or setting, code given with `--expr` or `--apply`, and everything after an unknown flag are left out.
- A value that is the path of a file that exists is shown as `<value of $NAME>` with the rest of the path, if that is known. The name of a variable may look like the value of that variable, but not like other values.

This leaves out more than the secrets. The entries of `NIX_PATH`, the tree and revision of `<nixpkgs>`, the variables that Nixpkgs reads and the files that the project names are shown in ordinary use. Left out are names that code computes from what it read, for example the files of a directory that was listed. With `--key-file` these have digests, so they can be compared.

Two things are not covered. The literals of the project's own code are shown, so a secret that is written there can be. And code can be written to give a secret away by which of its literals it uses.

With `--show-values`, all values, arguments and messages are shown as they are, also the passwords and tokens of URLs in them, so do not pass such a report on.

The record of an evaluation, which has the raw texts, is in a directory that only the user can enter and in a file that only the user can read. It is removed at the end, also if the command is interrupted. If the process is killed (SIGKILL), the next one removes it, once it is a minute old.

To compare values without showing them, give the same `--key-file` on both machines, for example one made with `head -c 32 /dev/urandom`. The report then has an HMAC-SHA-256 of each value, of each outside file that was read and of each text that was left out. A plain hash, or one with a salt in the report, would let anyone with the report try likely values until one fits, and many variables have few likely values. The key is not in the report, only an identifier derived from it, so it has to be passed on by another way than the report and kept secret for as long as the values are.

## Comparing

`noxi inputs compare` distinguishes these results. An input is the same if both reports have something of it that settles that. It differs if both reports say what it was and that is not the same. It is in only one report if the other evaluation did not use it. Everything else is not comparable: a value, a file or a text without a digest, a fetch whose contents are not known, a file that could not be read, or `builtins.currentTime`. If the command of one report failed, what only the other one has is not comparable either.

The exit status is 0 if everything was compared and is the same, 1 if something differs or is in only one report, and 2 if nothing is known to differ but something is not comparable, or if a command failed, which leaves its report incomplete. Exit status 0 means that nothing the two evaluations read can make their results differ. It needs the same `--key-file` for both reports, because only digests say that the files of the project are the same.

This is everything that an evaluation and its command line can read, what the report has of it, and what `compare` makes of that:

| What can be read | In the report | The same if |
| --- | --- | --- |
| Lookup path: `<name>`, `builtins.findFile`, `-I`, `NIX_PATH`, `nix-path` | The entry, the path, and what tells the contents apart | In the store: the NAR hash and the path below it are the same. `<nix/...>`: the built-in file is. Outside: everything that was done below the entry had the same result, and the project is the same, since the files there can lead to it |
| `builtins.nixPath` | The entries | They are the same |
| Files outside the project and the store, by any builtin | What was done with each, with a digest of the contents, listing or copy | The same was done with the same result |
| Files of the project and of copies of it, `flake.lock`, `devenv.yaml`, `devenv.lock`, and files that `--file`, `--arg-from-file`, `--reference-lock-file` or an operand names there | One digest of all that was done, by names relative to the project | The digests are the same |
| The project as a whole, which the evaluation can use as `self` | Digests of the hashes of its copies, and of its revision and times | They are the same. If only they differ, the project is not comparable and the reason says so |
| Links, at any step of a path | Where each one led, in the digest of what the link belongs to | They led to the same place |
| Files of store paths, whether a store path exists, results of import from derivation and of `fetchClosure` | One digest of all that was done, with the contents | The digests are the same |
| Registries: indirect references as an operand, in `getFlake`, `fetchTree`, a lookup path entry, `--override-flake` and `--inputs-from` | What the reference became, with its directory, and digests of what was fetched | The reference and the directory are, and what was fetched is, as below. The text alone settles nothing without a revision |
| Fetches without a revision or hash: `fetchTree`, `fetchGit`, `fetchMercurial`, `fetchTarball`, `fetchurl`, `getFlake`, flakes, `--override-input` | The address, what it led to, a digest of the contents and one of the revision, the times and the like | Both digests are the same. If only the second differs, for example after a file was written again with the same text, the fetch is not comparable and the reason says so. Without a key: the locked reference is the same and has a revision or hash |
| Fetches that the code or a lock file pins | In the digest of the store | The digests are the same |
| Variables: `builtins.getEnv`, `~/` in a path | Whether each is set, and a digest | Both are unset, or the digests or shown values are the same |
| `builtins.currentSystem` | The value | It is the same |
| `builtins.currentTime` | That it was used | Never |
| Arguments and code of the command line | The words, or digests of those that are left out | They are the same |
| Standard input: `--file -`, `--arg-from-stdin`, `--stdin` | Nothing | Always, since the command runs without any |
| Settings that shape an evaluation, listed above, and the settings that a flake brings if they were accepted (`trusted-settings.json` is a file like others) | The values | They are the same |
| Other settings that were set, by a file, a variable or a flag | Their names with a digest, in JSON | The digests are. If not, they are not comparable, since it is not known whether they had an influence. Settings that cannot have one, such as those for builders, substituters, credentials, logs and garbage collection, are not in the report |
| Version of noxi, store directory | The text | It is the same |
| Where the project, the home directory, the current directory and the results of lookups are, as an evaluation can put the name of a place in its result | Digests, for the project and the home directory only if something there was named | They are the same. If not, the place is not comparable |

Two users with the same files in their home directories, or two check-outs at different places, therefore get exit status 2 and only the places as findings, unless they evaluate a flake purely, which cannot name its place. Paths below the home directory are written with `~` elsewhere in the report, also in references such as `path:~/project` and in the digests of `NIX_PATH`, so they are not reported as other inputs. `HOME` itself differs between users, and evaluating Nixpkgs reads it: `differs env HOME` is then expected and does not hide other differences.

As a last check, each report has a digest of everything that was recorded. If the table finds no difference and these digests are not the same, the reports are not comparable. If a use cannot be recorded, for example because the disk is full, the command is ended, so its report counts as incomplete.

The revision that a Nixpkgs tree states does not count, because a changed tree keeps it. If a name was looked up with several results, all of them have to be there on the other side.

The report names what was the same and by what that is known. With `--json`, `same` has these, `findings` everything else, and `notCompared` what no report covers. `complete` says whether everything in the reports was compared. A report that lacks a field, has a value of the wrong type or names an input twice is refused, and so is one of another format version: make both with the same noxi.
