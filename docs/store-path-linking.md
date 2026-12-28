# Store-path linking

This experiment was not merged. Its measurements, kept here, bound the gain at about 0.1 ms per launch. The `noxi-store-link` crate, its tests and the separate packed package described below are not in the repository; their last revision was `f5995029`.

The initial Rust implementation emits Linux x86-64 call stubs. Given already resolved function offsets, it assigns one load-bias slot per exact library file. Two shared objects in the same store output can be mapped at different addresses and need separate slots.

The Linux x86-64 tests check slot reuse and use the C compiler in devenv to assemble, link, and execute a variadic call through a generated stub. Run them with `devenv shell -- cargo test --offline -p noxi-store-link`.

The crate resolves function exports from explicitly selected x86-64 ELF shared objects. A plain `name` selects what a static link would bind: the unversioned definition or the default `name@@VERSION`. `name@VERSION` selects that exact version, including a non-default one. Global and weak bindings with default or protected visibility are accepted. The crate rejects PIE executables by their `DF_1_PIE` flag. It does not reject a library for having an interpreter, because glibc's `libc.so.6` has one.

GNU indirect functions choose their implementation at startup. glibc exports many common string and memory functions this way, including `strlen` and `memcpy`. The resolver marks such imports as indirect and records the offset of their resolver. Each indirect import gets a target slot, and its stub jumps through that slot. Once every library is loaded, the runtime calls each resolver without arguments, as glibc's x86-64 loader does, and stores the result.

The generated assembly carries its own runtime metadata. It defines a zeroed load-bias slot per library, the library count, and a table of library paths. It also defines a target slot per indirect import and a table that pairs each resolver offset with its library slot. The path table holds 32-bit offsets relative to itself, so it needs no dynamic relocations. `GLIBC_RUNTIME` is startup C code that fills the slots. Its constructor runs at priority 101, before constructors without a priority. It opens each path with glibc's `dlopen`, then confirms through `realpath` that the loader mapped that exact file and not an already loaded object with the same name. It exits with status 127 and names the library when either step fails.

This runtime still asks the conventional loader to map and relocate every library, so it does not yet remove any startup work. It fixes the metadata format a native loader will read.

The execution tests link the generated assembly with that runtime and call the exports through the stubs. The first fixture also removes its library and checks the 127 exit. The second fixture loads two libraries and glibc. It calls several imports from the versioned library, including both versions of one name and a weak export. It also calls an unversioned export, glibc's `puts`, an indirect function defined by the fixture, and glibc's indirect `strlen`. The fixture checks that the runtime chose the same `strlen` implementation that `dlsym` returns.

A complete toolchain also needs provider selection, a native loader that replaces `GLIBC_RUNTIME`, and a derivation that selects and pins this toolchain and its dependencies. Validate the executable's interpreter, execution, and store references through noxi before enabling the toolchain for packages.

Use matching conventional and store-path-linked builds for startup measurements. Check program output first, then measure repeated process launches, private memory and call throughput on the same machine. Include a real short-lived CLI alongside a scaling fixture. Report the workload, toolchain, sample count and variation. The stub generator alone cannot measure startup gains.

## Regular noxi baseline

On 2026-12-05, the installed noxi 0.0.5 preview on an AMD Ryzen AI 9 HX 370 used glibc's dynamic loader. Its executable SHA-256 was `d1815b5c8fdff99a6a29b81ff244b63c2ed77a2b270e027b523aa2cd24e86f75`. A Python subprocess harness timed launch through exit with captured output and verified the result every time. It used 10 warmup and 100 timed runs per command, with command order shuffled in each round using seed 0. Times include process creation and output capture.

| Command | Median | p95 |
| --- | ---: | ---: |
| `noxi --version` | 2.947 ms | 3.366 ms |
| `noxi eval --expr "6 * 7"` | 3.156 ms | 3.593 ms |
| `noxi eval --expr "builtins.foldl' (a: b: a + b) 0 (builtins.genList (x: x) 10000)"` | 10.467 ms | 11.985 ms |

The matched comparison needs conventional and store-path-linked binaries built from the same revision and run in the same session. The installed preview provides an initial baseline only.

## Packed relative relocations experiment

The experimental `noxi-relr` flake package uses the conventional glibc loader with `-z pack-relative-relocs`. This packs the executable's relative relocation table. The loader still applies the relocations. Compare it with `noxi` from the same revision to isolate the linker change.

```sh
devenv shell -- bash -e -c '
	mkdir -p target
	regular=$(nix build --no-link --no-write-lock-file --print-out-paths .#noxi)/bin/noxi
	packed=$(nix build --no-link --no-write-lock-file --print-out-paths .#noxi-relr)/bin/noxi
	readelf -d "$regular" | rg "RELA|RELR"
	readelf -d "$packed" | rg "RELA|RELR"
	uv run --no-project --no-config --no-managed-python --python python3 python benchmarks/noxi-startup.py "$regular" "$packed" > target/noxi-relr-startup.json
'
```

The runner checks stdout and stderr on each invocation. It measures elapsed time from spawn through exit, randomizes the order within each pair, and retains raw samples, binary hashes, medians, p95, and the paired geometric speedup with a bootstrap interval. It reports launch and small-evaluator timing on the active host. Run with the machine idle, and use the NixOS evaluation benchmark separately when assessing evaluator performance.

### Matched result on 2026-12-05

Both flake packages built on the AMD Ryzen AI 9 HX 370 with the same glibc interpreter, dynamic library names, and eager binding. Each build passed 14 package tests. The packed executable contained `DT_RELR`. Its `DT_RELA` and `DT_RELR` tables totaled 13,752 bytes, compared with 506,640 bytes in the regular executable's `DT_RELA` table. The executable shrank from 23,968,008 to 23,476,632 bytes, a reduction of 491,376 bytes (2.05%).

Both timing rounds used 20 warmup pairs and 300 measured pairs per command. All outputs matched. Speedup is regular divided by packed, computed from the paired geometric mean. Each 95% bootstrap interval included parity.

| Command | Seed | Regular median | Packed median | Paired speedup and 95% interval |
| --- | ---: | ---: | ---: | ---: |
| `--version` | 0 | 2.331 ms | 2.329 ms | 0.999× [0.984, 1.017] |
| `--version` | 1 | 2.352 ms | 2.340 ms | 1.015× [0.996, 1.036] |
| `eval` with `6 * 7` | 0 | 2.651 ms | 2.634 ms | 1.002× [0.985, 1.020] |
| `eval` with `6 * 7` | 1 | 2.674 ms | 2.689 ms | 0.992× [0.971, 1.014] |
| Sum 10,000 integers | 0 | 10.943 ms | 11.031 ms | 0.999× [0.982, 1.018] |
| Sum 10,000 integers | 1 | 11.234 ms | 11.211 ms | 1.013× [0.998, 1.030] |

The measurements establish a smaller executable. Startup performance remains inconclusive, so the packed build is available as a separate package.

## Loader cost in noxi startup

On 2026-12-15, the installed noxi 0.0.5 preview was measured on the same AMD Ryzen AI 9 HX 370 to bound the possible gain before building a native loader. The TSC ran at 1996.25 MHz. noxi loads 16 shared objects, including glibc, OpenSSL's libcrypto, libxml2, libarchive and SQLite.

glibc's `LD_DEBUG=statistics` was read over 300 launches of each command after 20 warmups. Each launch was paired with an unprofiled launch for wall time.

| Command | Wall median | Whole loader | Relocation | Loading objects |
| --- | ---: | ---: | ---: | ---: |
| `noxi --version` | 2.720 ms | 0.170 ms | 0.104 ms | 0.051 ms |
| `noxi eval --expr "6 * 7"` | 3.194 ms | 0.180 ms | 0.109 ms | 0.053 ms |

Relocation covers 3,296 symbol lookups, 125 of them served from the loader's cache, and 48,220 relative relocations. `readelf` attributes 336 symbolic relocations to the noxi executable. The rest belong to its libraries: libxml2 has 961, libarchive 600, SQLite 575, zstd 294, and libcrypto 165.

A `perf record -e cycles:u` profile of 1,000 `noxi --version` launches attributed 0.376 ms of user time to each launch. The symbol lookup functions `do_lookup_x`, `strcmp`, `_dl_lookup_symbol_x` and `check_match` account for about 0.12 ms of that, and `_dl_relocate_object` for 0.04 ms. Sampling inflates these figures slightly relative to the loader's own count. glibc's tunables parsing alone took 0.033 ms. The remaining wall time, about 2.3 ms, is spent outside user code, in process creation, `execve`, mapping, and page faults.

These measurements bound the possible gain:

- Store-path linking only the noxi executable removes about a tenth of the lookups, roughly 0.01 ms or 0.4% of `--version`. This is well below launch-to-launch variation.
- Store-path linking every library except glibc removes at most about 0.1 ms, or 3 to 4%. That gain requires rebuilding each library with the toolchain and a native loader whose own startup cost is near zero.
- The current `GLIBC_RUNTIME` still pays for a `dlopen` per library, so it cannot be faster than conventional linking.

Process creation and mapping cost far more than symbol lookup does. Reducing the number of mapped objects, for example by statically linking the small compression libraries, should be measured before further loader work.
