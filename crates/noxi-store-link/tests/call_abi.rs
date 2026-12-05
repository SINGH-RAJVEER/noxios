#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::fs;
use std::path::Path;
use std::process::Command;

use noxi_store_link::{resolve_functions, x86_64_call_stubs};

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
	assert_eq!(output.libraries, [library.clone()]);
	assert!(resolve_functions(&library, &["missing"]).is_err());
	assert!(resolve_functions(&library, &["exported_data"]).is_err());

	fs::write(directory.path().join("stub.s"), output.assembly).unwrap();
	fs::write(
		directory.path().join("main.c"),
		r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <link.h>
#include <stdint.h>

uintptr_t __noxi_store_link_bases[1];
extern double __noxi_store_link_call_0(int, ...);

int main(void) {
	void *handle = dlopen("./library.so", RTLD_NOW);
	struct link_map *mapping;
	if (handle == 0 || dlinfo(handle, RTLD_DI_LINKMAP, &mapping) != 0) {
		return 2;
	}
	__noxi_store_link_bases[0] = mapping->l_addr;
	return __noxi_store_link_call_0(2, 1.25, 2.5) == 3.75 ? 0 : 1;
}
"#,
	)
	.unwrap();
	compile(
		directory.path(),
		&[
			"-fPIE", "-pie", "main.c", "stub.s", "-ldl", "-o", "call-abi",
		],
	);
	assert!(
		Command::new(directory.path().join("call-abi"))
			.current_dir(directory.path())
			.status()
			.unwrap()
			.success()
	);
}
