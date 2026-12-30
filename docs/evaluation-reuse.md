# Evaluation reuse

With `NOXI_EVAL_REUSE=on`, `nix-instantiate --eval --strict --json` keeps the output of an evaluation together with a record of everything the evaluation asked the machine. The next run of the same command asks the same questions again and, if every answer is the same, writes the kept output without evaluating. If any answer differs, or anything about the record is in doubt, the command evaluates as usual and records again.

It is experimental and off by default. It covers only read-only evaluations with a `dummy://` store that are neither pure nor restricted. Every other command runs as if the variable were not set.

```
NOXI_EVAL_REUSE=on NIX_REMOTE=dummy:// nix-instantiate --eval --strict --json ./default.nix
```

| Variable | Meaning |
| --- | --- |
| `NOXI_EVAL_REUSE` | `on` reuses and records. `observe` always evaluates, records, and writes a summary of what was read beside the record. `check` and `check-store` only check a record and fail if there is none that fits, to measure what a check costs. `check-store` also trusts store objects by their owner and modes, which is not proof that they are unchanged. |
| `NOXI_EVAL_REUSE_DIR` | Where the records are. The default is `noxi/evaluations` in the cache directory. |
| `NOXI_EVAL_REUSE_THREADS` | How many threads check the files, from 1 to 16. The default is 1. |
| `NOXI_EVAL_REUSE_LOG` | A file that gets one line of JSON for each run: a hit, a miss with its reason, or why nothing was stored. |

## When an output is reused

The request must be the same: all options and settings, the lookup path, the working directory, the store, the user, the architecture and the build of Noxi. Then every answer must be the same: the contents of each file that was read, the names and types in each directory that was listed, where each link leads, which files were missing, whether a file is executable where that matters, and the value of each environment variable that was read. File contents are compared by digest and never by time or size alone, also below `/nix/store`.

Nothing is stored for an evaluation that fails, prints a warning or a trace, fetches, builds during evaluation, opens a store, uses `builtins.currentTime`, reads something other than a regular file such as a pipe, meets an unexpected read error, or gets two different answers to one question. A failure that `builtins.tryEval` catches does not prevent reuse.

A new way for the evaluator to read from the machine, or to print, must report itself through `noxi_eval::ambient` (`probed` for files, `effect` for the rest). One that does not is invisible to the record, and an outdated output could be reused.

## Records

A record belongs to one user: the directory has mode 0700 and the files 0600, and a record that others could have written, or that was damaged, is ignored. Values of environment variables are kept only as keyed digests. The output is kept as it is, so an evaluation that prints a secret leaves it in its record. An output of more than 8 MiB or a record of more than 32 MiB is not kept, and the oldest records are removed once all of them take more than 256 MiB. Removing the directory is always safe.

## Cost

Median of 20 runs with warm file caches on 2026-12-31, in a build without profile-guided optimization. The workloads are the package and system evaluations of [the performance notes](performance.md).

| | Packages | System |
| --- | ---: | ---: |
| Reuse, one thread | 22.9 ms | 60.8 ms |
| Reuse, eight threads | 9.4 ms | 27.6 ms |
| Reuse with the read files dropped from memory, one thread | 124 ms | 749 ms |
| Extra instructions of the first run, which records | 2.1% | 0.8% |

These times are for an evaluation whose inputs did not change. The first run, and every run after a change, takes the full time of an evaluation.
