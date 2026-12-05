# Store-path linking

The initial Rust implementation emits Linux x86-64 call stubs. Given already resolved function offsets, it assigns one load-bias slot per exact library file. Two shared objects in the same store output can be mapped at different addresses and need separate slots.

The Linux x86-64 tests check slot reuse and use the C compiler in devenv to assemble, link, and execute a variadic call through a generated stub. Run them with `devenv shell -- cargo test --offline -p noxi-store-link`.

The crate resolves ordinary unversioned function exports from explicitly selected x86-64 ELF shared objects. The execution test obtains the actual library load bias from the system loader, then uses the generated stub to call the export. A complete toolchain also needs provider selection, runtime metadata, a native loader, and a derivation that selects and pins this toolchain and its dependencies. The first end-to-end fixture should exercise two shared objects and multiple imports from one object. Validate the executable's interpreter, execution, and store references through noxi before enabling the toolchain for packages.

Use matching conventional and store-path-linked builds for startup measurements. Check program output first, then measure repeated process launches, private memory and call throughput on the same machine. Include a real short-lived CLI alongside a scaling fixture. Report the workload, toolchain, sample count and variation. The stub generator alone cannot measure startup gains.

## Regular noxi baseline

On 2026-12-05, the installed noxi 0.0.5 preview on an AMD Ryzen AI 9 HX 370 used glibc's dynamic loader. Its executable SHA-256 was `d1815b5c8fdff99a6a29b81ff244b63c2ed77a2b270e027b523aa2cd24e86f75`. A Python subprocess harness timed launch through exit with captured output and verified the result every time. It used 10 warmup and 100 timed runs per command, with command order shuffled in each round using seed 0. Times include process creation and output capture.

| Command | Median | p95 |
| --- | ---: | ---: |
| `noxi --version` | 2.947 ms | 3.366 ms |
| `noxi eval --expr "6 * 7"` | 3.156 ms | 3.593 ms |
| `noxi eval --expr "builtins.foldl' (a: b: a + b) 0 (builtins.genList (x: x) 10000)"` | 10.467 ms | 11.985 ms |

The matched comparison needs conventional and store-path-linked binaries built from the same revision and run in the same session. The installed preview provides an initial baseline only.
