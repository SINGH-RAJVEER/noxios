#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::fs;
use std::process::Command;

use noxi_store_link::{ResolvedFunction, x86_64_call_stubs};

#[test]
fn generated_stub_preserves_variadic_arguments() {
	let directory = tempfile::tempdir().unwrap();
	let output = x86_64_call_stubs(&[ResolvedFunction {
		library: "/nix/store/example/lib/libexample.so".into(),
		offset: 32,
	}]);
	fs::write(directory.path().join("stub.s"), output.assembly).unwrap();
	fs::write(
		directory.path().join("main.c"),
		r#"
#include <stdarg.h>
#include <stdint.h>

uintptr_t __noxi_store_link_bases[1];
extern double __noxi_store_link_call_0(int, ...);

static double target(int count, ...) {
	va_list args;
	va_start(args, count);
	double sum = 0;
	for (int i = 0; i < count; i++) {
		sum += va_arg(args, double);
	}
	va_end(args);
	return sum;
}

int main(void) {
	__noxi_store_link_bases[0] = (uintptr_t)target - 32;
	return __noxi_store_link_call_0(2, 1.25, 2.5) == 3.75 ? 0 : 1;
}
"#,
	)
	.unwrap();
	let build = Command::new("cc")
		.current_dir(directory.path())
		.args(["-fPIE", "-pie", "main.c", "stub.s", "-o", "call-abi"])
		.output()
		.unwrap();
	assert!(
		build.status.success(),
		"{}",
		String::from_utf8_lossy(&build.stderr)
	);
	assert!(
		Command::new(directory.path().join("call-abi"))
			.status()
			.unwrap()
			.success()
	);
}
