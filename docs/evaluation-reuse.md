# Evaluation reuse

With `NOXI_EVAL_REUSE=on`, some commands keep the result of an evaluation together with a record of everything the evaluation asked the machine. The next run of the same command asks the same questions again and, if every answer is the same, uses the kept result without evaluating. If any answer differs, or anything about the record is in doubt, the command evaluates as usual and records again.

It is experimental and off by default.

| Command | What is reused |
| --- | --- |
| `nix build FLAKE#ATTR` | the evaluation after the inputs of the flake are resolved and locked |
| `nix build -f FILE`, `nix build --expr`, `nix-build`, `nix-instantiate` | the whole evaluation |
| `noxi system`, `nixos-rebuild` | the same, for the system that they build |
| `nix-instantiate --eval --strict --json` with a `dummy://` store | the printed output |

```
NOXI_EVAL_REUSE=on nix build .#default
NOXI_EVAL_REUSE=on nix-build ./default.nix
NOXI_EVAL_REUSE=on NIX_REMOTE=dummy:// nix-instantiate --eval --strict --json ./default.nix
```

A command that builds keeps which derivations and outputs were selected, not what it printed or built. Everything after the evaluation happens as always: missing outputs are built or substituted, links and roots are made, and messages are printed. An output that was deleted is therefore made again without evaluating.

| Variable | Meaning |
| --- | --- |
| `NOXI_EVAL_REUSE` | `on` reuses and records. `observe` always evaluates, records, and writes a summary of what was read beside the record. `check` and `check-store` work only with `--eval`: they only check a record and fail if there is none that fits, to measure what a check costs. `check-store` also trusts store objects by their owner and modes, which is not proof that they are unchanged. |
| `NOXI_EVAL_REUSE_DIR` | Where the records are. The default is `noxi/evaluations` in the cache directory. |
| `NOXI_EVAL_REUSE_THREADS` | How many threads check the files, from 1 to 16. The default is 1. |
| `NOXI_EVAL_REUSE_LOG` | A file that gets one line of JSON for each step: a hit, a miss with its reason, a stored record, or why nothing was stored or tried. |

## When a result is reused

The request must be the same: all options and settings, the lookup path, the working directory, the store, the user, the architecture and the build of Noxi. Then every answer must be the same: the contents of each file that was read, the names and types in each directory that was listed, where each link leads, which files were missing, whether a file is executable where that matters, and the value of each environment variable that was read. File contents are compared by digest and never by time or size alone, also below `/nix/store`.

The inputs of a flake are resolved, fetched and locked by each run, with the usual messages and lock file changes. What the outputs get from that, such as the locked inputs, their paths and revisions, is part of the request. A commit, a file that changed in a dirty tree or an updated input is therefore another request.

A command that builds also needs the store to have what the evaluation left there. The selected derivations, and each path that the evaluation asked for or added, get a temporary root and must then be valid. If one was collected, the command evaluates again and makes it. A local store keeps the closure of each valid path, so what a selected derivation refers to is not looked up again. With a daemon each of these paths is looked up, in one request.

Nothing is stored for an evaluation that fails, prints a warning or a trace, fetches, builds during evaluation, uses `builtins.currentTime`, reads something other than a regular file such as a pipe, meets an unexpected read error, or gets two different answers to one question. A warning while the inputs of a flake are locked, such as the one for a new lock file, is no obstacle, because each run prints it. A failure that `builtins.tryEval` catches does not prevent reuse.

These run as if the variable were not set: restricted evaluation, an impure flake evaluation, more than one flake output in one command, overridden registries and `--inputs-from`, standard input as the expression, `nix-instantiate --dry-run`, `--repair`, a separate evaluation store, more verbose output than usual, and any store that is neither local nor behind a daemon, such as an overlay, a binary cache or one that is read-only.

A new way for the evaluator to read from the machine or from the store, or to print, must report itself through `noxi_eval::ambient` (`probed` for files, `stored` for store paths, `effect` for the rest). One that does not is invisible to the record, and an outdated result could be reused.

## Records

A record belongs to one user: the directory has mode 0700 and the files 0600, and a record that others could have written, that has an older format, or that was damaged, is ignored. Values of environment variables are kept only as keyed digests. The result is kept as it is, so an evaluation that prints a secret leaves it in its record. An output of more than 8 MiB or a record of more than 32 MiB is not kept, and the oldest records are removed once all of them take more than 256 MiB. Removing the directory is always safe.

## Cost

Medians on 2026-12-31 in a build without profile-guided optimization, with warm file caches. The system is a NixOS configuration with Home Manager, 4,852 derivations.

| | Without reuse | First run, which records | Reuse |
| --- | ---: | ---: | ---: |
| `nix build` of a system flake, `--dry-run` | 7.72 s | 7.94 s | 336 ms |
| `nix-build` of the same system, `--dry-run` | 7.23 s | 7.44 s | 340 ms |
| `nix-instantiate` of the same system | 7.30 s | 7.34 s | 83 ms |
| `nix build` of a small flake that is built | 29 ms | 31 ms | 26 ms |
| `nix-build` of a small file that is built | 16 ms | 17 ms | 10 ms |

Through a daemon, `nix-instantiate` of the system takes 6.3 s without reuse and 105 ms with it.

About 60 ms of each reuse of the system is the check of the 5,956 files that it read. Most of the rest of the dry runs is the question which derivations have to be built, which reuse does not change.

The `--eval` command, median of 20 runs on the same day. The workloads are the package and system evaluations of [the performance notes](performance.md).

| | Packages | System |
| --- | ---: | ---: |
| Reuse, one thread | 22.9 ms | 60.8 ms |
| Reuse, eight threads | 9.4 ms | 27.6 ms |
| Reuse with the read files dropped from memory, one thread | 124 ms | 749 ms |
| Extra instructions of the first run, which records | 2.1% | 0.8% |

These times are for an evaluation whose inputs did not change. The first run, and every run after a change, takes the full time of an evaluation.
