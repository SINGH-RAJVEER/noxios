//! `noxi package init` on small source trees.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use noxi_test_support::tempdir;

fn run(root: &Path, args: &[&str]) -> Output {
	Command::new(env!("CARGO_BIN_EXE_noxi"))
		.args(args)
		.current_dir(root)
		.env("HOME", root.join("home"))
		.env("XDG_CACHE_HOME", root.join("cache"))
		.env("NIX_CONF_DIR", root.join("etc"))
		.env("NIX_USER_CONF_FILES", "")
		.env(
			"NIX_CONFIG",
			format!(
				"store = local?root={}\nsubstituters =\nflake-registry =\nbuild-users-group =\n",
				root.join("store").display()
			),
		)
		.env_remove("NIX_REMOTE")
		.output()
		.expect("noxi")
}

fn text(bytes: &[u8]) -> String {
	String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn a_rust_tree_gets_a_rust_package_that_evaluates() {
	let directory = tempdir().unwrap();
	let root = directory.path();
	let project = root.join("hello");
	fs::create_dir_all(&project).unwrap();
	fs::write(
		project.join("Cargo.toml"),
		"[package]\nname = \"hello\"\nversion = \"1.2.3\"\nlicense = \"MIT\"\ndescription = \"says ${hi}\"\n",
	)
	.unwrap();
	fs::write(
		project.join("Cargo.lock"),
		"[[package]]\nname = \"openssl-sys\"\n",
	)
	.unwrap();

	let output = run(root, &["package", "init", "hello"]);
	assert!(output.status.success(), "{}", text(&output.stderr));
	let said = text(&output.stderr);
	assert!(said.contains("openssl-sys"), "{said}");
	assert!(said.contains("cargoHash is lib.fakeHash"), "{said}");

	// Evaluated with stand-ins for what `callPackage` would pass.
	let evaluated = run(
		root,
		&[
			"--extra-experimental-features",
			"nix-command",
			"eval",
			"--impure",
			"--json",
			"--expr",
			r#"(import ./hello/package.nix {
				lib = { fakeHash = "x"; licenses.mit = "mit"; };
				rustPlatform.buildRustPackage = a: removeAttrs a [ "src" ];
				openssl = "openssl";
				pkg-config = "pkg-config";
			})"#,
		],
	);
	assert!(evaluated.status.success(), "{}", text(&evaluated.stderr));
	let package: serde_json::Value = serde_json::from_slice(&evaluated.stdout).unwrap();
	assert_eq!(package["version"], "1.2.3");
	assert_eq!(package["buildInputs"], serde_json::json!(["openssl"]));
	assert_eq!(package["meta"]["description"], "says ${hi}");

	let again = run(root, &["package", "init", "hello"]);
	assert!(!again.status.success());
	assert!(text(&again.stderr).contains("nothing was written"));
}

#[test]
fn a_url_needs_a_revision_and_an_unknown_tree_says_so() {
	let directory = tempdir().unwrap();
	let root = directory.path();
	let refused = run(root, &["package", "init", "https://github.com/owner/repo"]);
	assert!(text(&refused.stderr).contains("--rev"));
	fs::create_dir_all(root.join("data")).unwrap();
	let output = run(root, &["package", "init", "data"]);
	assert!(output.status.success(), "{}", text(&output.stderr));
	assert!(text(&output.stderr).contains("only copies the source"));
}
