//! `noxi types check` through the real executable.

use std::path::Path;
use std::process::{Command, Output};

fn check(file: &Path, args: &[&str]) -> Output {
	Command::new(env!("CARGO_BIN_EXE_noxi"))
		.args(["types", "check"])
		.args(args)
		.arg(file)
		.output()
		.expect("run noxi types check")
}

#[test]
fn infers_types_across_imports() {
	let directory = tempfile::tempdir().unwrap();
	std::fs::write(directory.path().join("lib.nix"), "{ double = x: x * 2; }\n").unwrap();
	let file = directory.path().join("main.nix");
	std::fs::write(
		&file,
		"let lib = import ./lib.nix; in { four = lib.double 2; name = \"noxi\"; }\n",
	)
	.unwrap();

	let output = check(&file, &["--json"]);
	assert!(output.status.success(), "{output:?}");
	let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
	assert_eq!(report["diagnostics"], serde_json::json!([]));
	assert_eq!(report["bindings"]["four"], "int");
	assert_eq!(report["bindings"]["name"], "string");
}

#[test]
fn reports_a_type_error_and_a_missing_file() {
	let directory = tempfile::tempdir().unwrap();
	let file = directory.path().join("bad.nix");
	std::fs::write(&file, "{\n  x = (1 + 2).foo;\n}\n").unwrap();

	let output = check(&file, &[]);
	assert_eq!(output.status.code(), Some(1), "{output:?}");
	let stderr = String::from_utf8_lossy(&output.stderr);
	assert!(stderr.contains("bad.nix:2:"), "{stderr}");
	assert!(stderr.contains("error[E"), "{stderr}");

	let missing = check(&directory.path().join("absent.nix"), &[]);
	assert_eq!(missing.status.code(), Some(2), "{missing:?}");
}
