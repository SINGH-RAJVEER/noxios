//! `noxi locate` over a small package set and a file binary cache.

use std::path::Path;
use std::process::{Command, Output};

use noxi_test_support::tempdir;

fn run(root: &Path, directory: &Path, args: &[&str]) -> Output {
	Command::new(env!("CARGO_BIN_EXE_noxi"))
		.args(args)
		.current_dir(directory)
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
		.env("https_proxy", "http://127.0.0.1:1")
		.env("http_proxy", "http://127.0.0.1:1")
		.env_remove("NIX_REMOTE")
		.output()
		.expect("noxi")
}

fn text(bytes: &[u8]) -> String {
	String::from_utf8_lossy(bytes).into_owned()
}

const LIBRARY: &str = "cccccccccccccccccccccccccccccccc";

/// The store path of `package.output` as the package set evaluates it.
fn out_path(root: &Path, attribute: &str) -> String {
	let output = run(
		root,
		root,
		&[
			"--extra-experimental-features",
			"nix-command",
			"eval",
			"--impure",
			"--raw",
			"--file",
			"set",
			attribute,
		],
	);
	assert!(output.status.success(), "{}", text(&output.stderr));
	text(&output.stdout)
}

fn publish(cache: &Path, store_path: &str, references: &str, entries: serde_json::Value) {
	let hash = store_path
		.trim_start_matches("/nix/store/")
		.split_once('-')
		.unwrap()
		.0;
	std::fs::write(
		cache.join(format!("{hash}.narinfo")),
		format!("StorePath: {store_path}\nReferences: {references}\n"),
	)
	.unwrap();
	let listing =
		serde_json::json!({"version": 1, "root": {"type": "directory", "entries": entries}});
	std::fs::write(cache.join(format!("{hash}.ls")), listing.to_string()).unwrap();
}

/// A package set with `tools`, which depends on a library no package names,
/// and `unbuilt`, which the cache has nothing for.
fn fixture(root: &Path) {
	let set = root.join("set");
	std::fs::create_dir_all(&set).unwrap();
	std::fs::write(
		set.join("default.nix"),
		r#"{ system ? builtins.currentSystem, config ? { }, overlays ? [ ] }:
let package = name: derivation { inherit name system; builder = "/bin/sh"; outputs = [ "out" ]; };
in { tools = package "tools-1"; unbuilt = package "unbuilt-1"; }
"#,
	)
	.unwrap();
	let cache = root.join("binary");
	std::fs::create_dir_all(&cache).unwrap();
	let file = |executable: bool| serde_json::json!({"type": "regular", "size": 7, "executable": executable});
	publish(
		&cache,
		&out_path(root, "tools.outPath"),
		&format!("{LIBRARY}-libfind-2"),
		serde_json::json!({"bin": {"type": "directory", "entries": {
			"dig": file(true),
			"digest": {"type": "symlink", "target": "dig"},
		}}}),
	);
	publish(
		&cache,
		&format!("/nix/store/{LIBRARY}-libfind-2"),
		"",
		serde_json::json!({"lib": {"type": "directory", "entries": {"libfind.so": file(false)}}}),
	);
}

fn build(root: &Path) -> Output {
	let cache = format!("file://{}", root.join("binary").display());
	run(
		root,
		root,
		&["locate", "--build", "--nixpkgs", "set", "--cache", &cache],
	)
}

#[test]
fn finds_files_of_packages_and_of_their_dependencies() {
	let directory = tempdir().unwrap();
	let root = directory.path();
	fixture(root);
	let built = build(root);
	assert!(built.status.success(), "{}", text(&built.stderr));
	let said = text(&built.stderr);
	assert!(said.contains("Indexed 2 store paths"), "{said}");
	assert!(said.contains("1 have no listing"), "{said}");

	let found = run(
		root,
		root,
		&["locate", "--nixpkgs", "set", "--whole-name", "bin/dig"],
	);
	assert!(found.status.success(), "{}", text(&found.stderr));
	let lines = text(&found.stdout);
	assert_eq!(lines.lines().count(), 1, "{lines}");
	assert!(lines.starts_with("tools.out "), "{lines}");
	assert!(lines.trim_end().ends_with("tools-1/bin/dig"), "{lines}");

	// A dependency is reported under the package that leads to it.
	let found = run(root, root, &["locate", "--nixpkgs", "set", "libfind.so"]);
	let lines = text(&found.stdout);
	assert!(lines.starts_with("(tools.out) "), "{lines}");
}

#[test]
fn answers_only_from_the_index_of_the_locked_source() {
	let directory = tempdir().unwrap();
	let root = directory.path();
	fixture(root);
	assert!(build(root).status.success());

	// The same files, changed: the index no longer describes them.
	std::fs::write(root.join("set/changed"), "").unwrap();
	let refused = run(root, root, &["locate", "--nixpkgs", "set", "bin/dig"]);
	assert_eq!(refused.status.code(), Some(2));
	assert!(
		text(&refused.stderr).contains("no index for"),
		"{}",
		text(&refused.stderr)
	);
	assert!(refused.stdout.is_empty());

	let other = run(
		root,
		root,
		&[
			"locate",
			"--nixpkgs",
			"set",
			"--any-revision",
			"--json",
			"bin/dig",
		],
	);
	assert!(other.status.success(), "{}", text(&other.stderr));
	let report: serde_json::Value = serde_json::from_slice(&other.stdout).unwrap();
	assert_eq!(report["matches"].as_array().unwrap().len(), 2, "{report}");

	let missing = run(
		root,
		root,
		&["locate", "--nixpkgs", "set", "--any-revision", "bin/absent"],
	);
	assert_eq!(missing.status.code(), Some(1));
}
