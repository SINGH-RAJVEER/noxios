# Store-path linking

The initial Rust implementation emits Linux x86-64 call stubs. Given already resolved function offsets, it assigns one load-bias slot per exact library file. Two shared objects in the same store output can be mapped at different addresses and need separate slots.

The Linux x86-64 tests check slot reuse and use the C compiler in devenv to assemble, link, and execute a variadic call through a generated stub. Run them with `devenv shell -- cargo test --offline -p noxi-store-link`.

The crate resolves ordinary unversioned function exports from explicitly selected x86-64 ELF shared objects. The execution test obtains the actual library load bias from the system loader, then uses the generated stub to call the export. A complete toolchain also needs provider selection, runtime metadata, a native loader, and a derivation that selects and pins this toolchain and its dependencies. The first end-to-end fixture should exercise two shared objects and multiple imports from one object. Validate the executable's interpreter, execution, and store references through noxi before enabling the toolchain for packages.

Use matching conventional and store-path-linked builds for startup measurements. Check program output first, then measure repeated process launches, private memory and call throughput on the same machine. Include a real short-lived CLI alongside a scaling fixture. Report the workload, toolchain, sample count and variation. The stub generator alone cannot measure startup gains.
