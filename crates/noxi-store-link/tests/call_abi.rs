#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::fs;
use std::path::Path;
use std::process::Command;

use noxi_store_link::{GLIBC_RUNTIME, resolve_functions, x86_64_call_stubs};

fn compile(directory: &Path, args: &[&str]) {
	let build = Command::new("cc")
		.current_dir(directory)
		.args(args)
		.output()
		.unwrap();
	assert!(
		build.status.success(),
		"{}",
		String::from_utf8_lossy(&build.stderr)
	);
}

#[test]
fn resolves_shared_library_export_and_preserves_variadic_arguments() {
	let directory = tempfile::tempdir().unwrap();
	fs::write(
		directory.path().join("library.c"),
		r#"
#include <stdarg.h>

int exported_data;

double target(int count, ...) {
	va_list args;
	va_start(args, count);
	double sum = 0;
	for (int i = 0; i < count; i++) {
		sum += va_arg(args, double);
	}
	va_end(args);
	return sum;
}
"#,
	)
	.unwrap();
	compile(
		directory.path(),
		&["-shared", "-fPIC", "library.c", "-o", "library.so"],
	);
	let library = directory.path().join("library.so");
	let output = x86_64_call_stubs(&resolve_functions(&library, &["target"]).unwrap());
	assert_eq!(output.libraries, std::slice::from_ref(&library));
	assert!(resolve_functions(&library, &["missing"]).is_err());
	assert!(resolve_functions(&library, &["exported_data"]).is_err());

	fs::write(directory.path().join("stub.s"), output.assembly).unwrap();
	fs::write(directory.path().join("runtime.c"), GLIBC_RUNTIME).unwrap();
	fs::write(
		directory.path().join("main.c"),
		r#"
extern double __noxi_store_link_call_0(int, ...);

int main(void) {
	return __noxi_store_link_call_0(2, 1.25, 2.5) == 3.75 ? 0 : 1;
}
"#,
	)
	.unwrap();
	compile(
		directory.path(),
		&[
			"-fPIE",
			"-pie",
			"main.c",
			"stub.s",
			"runtime.c",
			"-ldl",
			"-o",
			"call-abi",
		],
	);
	assert!(
		Command::new(directory.path().join("call-abi"))
			.current_dir(directory.path())
			.status()
			.unwrap()
			.success()
	);

	fs::remove_file(&library).unwrap();
	let missing = Command::new(directory.path().join("call-abi"))
		.output()
		.unwrap();
	assert_eq!(missing.status.code(), Some(127));
	let stderr = String::from_utf8_lossy(&missing.stderr);
	assert!(
		stderr.starts_with(&format!("noxi-store-link: {}: ", library.display())),
		"{stderr}"
	);
}

#[test]
fn calls_imports_from_several_libraries_through_shared_slots() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path();
	fs::write(
		root.join("versioned.c"),
		r#"
int add(int a, int b) { return a + b; }
int mul(int a, int b) { return a * b; }
int old_scale(int x) { return x * 10; }
int new_scale(int x) { return x * 100; }
__asm__(".symver old_scale, scale@VERSIONED_1");
__asm__(".symver new_scale, scale@@VERSIONED_2");
__attribute__((weak)) int negate(int x) { return -x; }
int internal(int x) { return x; }
static int picked(void) { return 77; }
static int (*pick_resolver(void))(void) { return picked; }
int pick(void) __attribute__((ifunc("pick_resolver")));
"#,
	)
	.unwrap();
	fs::write(
		root.join("versioned.map"),
		"VERSIONED_1 { global: add; scale; local: *; };\nVERSIONED_2 { global: mul; negate; scale; pick; } VERSIONED_1;\n",
	)
	.unwrap();
	fs::write(
		root.join("plain.c"),
		"int sub(int a, int b) { return a - b; }\n",
	)
	.unwrap();
	compile(
		root,
		&[
			"-shared",
			"-fPIC",
			"versioned.c",
			"-Wl,--version-script=versioned.map",
			"-o",
			"libversioned.so",
		],
	);
	compile(root, &["-shared", "-fPIC", "plain.c", "-o", "libplain.so"]);
	let libc = Command::new("cc")
		.arg("-print-file-name=libc.so.6")
		.output()
		.unwrap();
	let libc = fs::canonicalize(String::from_utf8(libc.stdout).unwrap().trim()).unwrap();
	let versioned = root.join("libversioned.so");
	let plain = root.join("libplain.so");

	let resolve =
		|library: &Path, name: &str| resolve_functions(library, &[name]).unwrap().remove(0);
	let imports = [
		resolve(&versioned, "add"),
		resolve(&plain, "sub"),
		resolve(&versioned, "mul"),
		resolve(&versioned, "scale"),
		resolve(&versioned, "scale@VERSIONED_1"),
		resolve(&versioned, "negate"),
		resolve(&libc, "puts"),
		resolve(&versioned, "pick"),
		resolve(&libc, "strlen"),
	];
	for missing in ["internal", "old_scale", "scale@VERSIONED_3"] {
		assert!(
			resolve_functions(&versioned, &[missing]).is_err(),
			"{missing}"
		);
	}
	assert_eq!(
		imports
			.iter()
			.map(|import| import.indirect)
			.collect::<Vec<_>>(),
		[false, false, false, false, false, false, false, true, true]
	);

	let output = x86_64_call_stubs(&imports);
	assert_eq!(output.libraries, [versioned, plain, libc]);
	fs::write(root.join("stub.s"), output.assembly).unwrap();
	fs::write(root.join("runtime.c"), GLIBC_RUNTIME).unwrap();
	fs::write(
		root.join("main.c"),
		r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stddef.h>
#include <stdint.h>

extern __attribute__((visibility("hidden"))) uintptr_t __noxi_store_link_targets[];
extern int __noxi_store_link_call_0(int, int);
extern int __noxi_store_link_call_1(int, int);
extern int __noxi_store_link_call_2(int, int);
extern int __noxi_store_link_call_3(int);
extern int __noxi_store_link_call_4(int);
extern int __noxi_store_link_call_5(int);
extern int __noxi_store_link_call_6(const char *);
extern int __noxi_store_link_call_7(void);
extern size_t __noxi_store_link_call_8(const char *);

int main(void) {
	if (__noxi_store_link_call_0(2, 3) != 5) return 10;
	if (__noxi_store_link_call_1(7, 4) != 3) return 11;
	if (__noxi_store_link_call_2(6, 7) != 42) return 12;
	if (__noxi_store_link_call_3(2) != 200) return 13;
	if (__noxi_store_link_call_4(2) != 20) return 14;
	if (__noxi_store_link_call_5(5) != -5) return 15;
	if (__noxi_store_link_call_7() != 77) return 17;
	if (__noxi_store_link_call_8("store-link") != 10) return 18;
	if (__noxi_store_link_targets[1] != (uintptr_t)dlsym(RTLD_DEFAULT, "strlen")) return 19;
	return __noxi_store_link_call_6("store-link") < 0 ? 16 : 0;
}
"#,
	)
	.unwrap();
	compile(
		root,
		&[
			"-fPIE",
			"-pie",
			"main.c",
			"stub.s",
			"runtime.c",
			"-ldl",
			"-o",
			"several",
		],
	);
	let run = Command::new(root.join("several")).output().unwrap();
	assert!(run.status.success(), "{:?}", run.status);
	assert_eq!(run.stdout, b"store-link\n");
	let executable = resolve_functions(&root.join("several"), &["main"])
		.err()
		.unwrap();
	assert!(
		executable
			.to_string()
			.contains("expected an x86-64 ELF shared object"),
		"{executable}"
	);
}
