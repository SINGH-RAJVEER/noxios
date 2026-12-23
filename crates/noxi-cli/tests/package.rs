//! `noxi package search` against a small locked package set.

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

/// Writes a package set at `version` and locks it as `input`.
fn lock(root: &Path, input: &str, version: &str) {
	let set = root.join(format!("set-{version}"));
	std::fs::create_dir_all(&set).unwrap();
	let system = format!("{}-linux", std::env::consts::ARCH);
	let package = |system: &str, version: &str| {
		format!(
			"legacyPackages.{system}.finder = derivation {{ name = \"finder-{version}\"; system = \"{system}\"; builder = \"/bin/sh\"; }} // {{ pname = \"finder\"; version = \"{version}\"; meta.description = \"finds things\"; }};"
		)
	};
	std::fs::write(
		set.join("flake.nix"),
		format!(
			"{{ outputs = _: {{ {} {} }}; }}",
			package(&system, version),
			package("riscv64-linux", "9.9")
		),
	)
	.unwrap();
	lock_to(
		root,
		input,
		&set,
		serde_json::json!({ "type": "path", "path": set }),
	);
}

/// Locks `input` to the present contents of `set`, fetched as `source` says.
fn lock_to(root: &Path, input: &str, set: &Path, mut source: serde_json::Value) {
	let hash = run(
		root,
		root,
		&[
			"--extra-experimental-features",
			"nix-command",
			"hash",
			"path",
			set.to_str().unwrap(),
		],
	);
	assert!(hash.status.success(), "{}", text(&hash.stderr));
	let project = root.join("project");
	std::fs::create_dir_all(project.join("nested")).unwrap();
	let original = source.clone();
	source["narHash"] = text(&hash.stdout).trim().into();
	source["lastModified"] = 1.into();
	std::fs::write(
		project.join("flake.lock"),
		serde_json::json!({
			"version": 7,
			"root": "root",
			"nodes": {
				"root": { "inputs": { input: "set" } },
				"set": { "locked": source, "original": original },
			},
		})
		.to_string(),
	)
	.unwrap();
}

#[test]
fn searches_the_locked_set_and_says_which_one() {
	let directory = tempdir().unwrap();
	let root = directory.path();
	lock(root, "nixpkgs", "1.0");
	let output = run(
		root,
		&root.join("project/nested"),
		&["package", "search", "--json", "finder"],
	);
	assert!(output.status.success(), "{}", text(&output.stderr));
	let found = text(&output.stdout);
	assert!(found.contains("\"version\":\"1.0\""), "{found}");
	let said = text(&output.stderr);
	assert!(said.contains("locked by input 'nixpkgs'"), "{said}");
	assert!(said.contains(std::env::consts::ARCH), "{said}");
	// Repeated last, after any progress output.
	let last = said.lines().last().unwrap_or_default();
	assert!(
		last.starts_with("Searched ") && last.ends_with("flake.lock."),
		"{said}"
	);

	// The revision was evaluated once; its catalog answers without it.
	std::fs::remove_dir_all(root.join("set-1.0")).unwrap();
	let output = run(
		root,
		&root.join("project"),
		&["package", "search", "--json", "find"],
	);
	assert!(output.status.success(), "{}", text(&output.stderr));
	assert!(text(&output.stdout).contains("\"version\":\"1.0\""));
	let output = run(
		root,
		&root.join("project"),
		&["package", "search", "finder", "--exclude", "things"],
	);
	assert_eq!(output.status.code(), Some(1));
	assert!(
		text(&output.stderr).contains("no results"),
		"{}",
		text(&output.stderr)
	);

	// Only a refresh evaluates it again.
	let output = run(
		root,
		&root.join("project"),
		&["package", "search", "--refresh", "find"],
	);
	assert_eq!(output.status.code(), Some(1), "{}", text(&output.stdout));

	// A new lock is a new answer.
	lock(root, "nixpkgs", "2.0");
	let output = run(
		root,
		root,
		&["package", "search", "--flake", "project", "finder"],
	);
	assert!(
		text(&output.stdout).contains("2.0"),
		"{}",
		text(&output.stderr)
	);

	let output = run(
		root,
		root,
		&[
			"package",
			"search",
			"--flake",
			"project",
			"--system",
			"riscv64-linux",
			"finder",
		],
	);
	assert!(
		text(&output.stdout).contains("9.9"),
		"{}",
		text(&output.stderr)
	);
	assert!(text(&output.stderr).contains("for riscv64-linux"));
}

#[test]
fn a_missing_lock_or_input_is_an_error_and_not_a_channel() {
	let directory = tempdir().unwrap();
	let root = directory.path();
	let output = run(root, root, &["package", "search", "--flake", ".", "finder"]);
	assert_eq!(output.status.code(), Some(1));
	assert!(output.stdout.is_empty());
	assert!(text(&output.stderr).contains("flake.lock does not exist"));

	lock(root, "packages", "1.0");
	let project = root.join("project");
	let output = run(root, &project, &["package", "search", "finder"]);
	assert_eq!(output.status.code(), Some(1));
	let said = text(&output.stderr);
	assert!(said.contains("it has: packages"), "{said}");
	let output = run(
		root,
		&project,
		&["package", "search", "--input", "packages", "finder"],
	);
	assert!(
		text(&output.stdout).contains("1.0"),
		"{}",
		text(&output.stderr)
	);

	for usage in [&["package"][..], &["package", "search", "--bad", "x"]] {
		assert_eq!(run(root, root, usage).status.code(), Some(2), "{usage:?}");
	}
	// As `nix search` without a regular expression.
	let output = run(root, root, &["package", "search"]);
	assert_eq!(output.status.code(), Some(1));
	let output = run(root, root, &["package", "search", "--help"]);
	assert_eq!(output.status.code(), Some(0));
	assert!(text(&output.stdout).contains("--refresh"));
	// `nix search` rejects this one, so it is no search for "c" here either.
	let output = run(
		root,
		&project,
		&["package", "search", "--input", "packages", "c++"],
	);
	assert_eq!(output.status.code(), Some(1));
	assert!(
		text(&output.stderr).contains("prior to repetition operator"),
		"{}",
		text(&output.stderr)
	);
}

#[test]
fn an_input_that_locks_not_all_of_its_own_inputs_is_not_cached() {
	let directory = tempdir().unwrap();
	let root = directory.path();
	let (set, helper) = (root.join("set"), root.join("helper"));
	std::fs::create_dir_all(&set).unwrap();
	std::fs::create_dir_all(&helper).unwrap();
	let system = format!("{}-linux", std::env::consts::ARCH);
	std::fs::write(
		set.join("flake.nix"),
		format!(
			"{{ inputs.helper.url = \"path:{}\"; outputs = {{ helper, ... }}: {{ packages.{system}.finder = derivation {{ name = \"finder-${{helper.version}}\"; system = \"{system}\"; builder = \"/bin/sh\"; }}; }}; }}",
			helper.display(),
		),
	)
	.unwrap();
	lock_to(
		root,
		"nixpkgs",
		&set,
		serde_json::json!({ "type": "path", "path": set }),
	);
	for version in ["1.0", "2.0"] {
		std::fs::write(
			helper.join("flake.nix"),
			format!("{{ outputs = _: {{ version = \"{version}\"; }}; }}"),
		)
		.unwrap();
		let output = run(
			root,
			&root.join("project"),
			&["package", "search", "--json", "finder"],
		);
		assert!(
			text(&output.stdout).contains(&format!("\"version\":\"{version}\"")),
			"{}{}",
			text(&output.stdout),
			text(&output.stderr)
		);
	}
	assert!(!set.join("flake.lock").exists());
}

#[test]
fn a_changed_git_tree_is_not_the_locked_one() {
	let directory = tempdir().unwrap();
	let root = directory.path();
	let set = root.join("tree");
	std::fs::create_dir_all(&set).unwrap();
	let write = |version: &str| {
		std::fs::write(
			set.join("flake.nix"),
			format!(
				"{{ outputs = _: {{ packages.{}-linux.finder = derivation {{ name = \"finder-{version}\"; system = \"x\"; builder = \"/bin/sh\"; }}; }}; }}",
				std::env::consts::ARCH
			),
		)
		.unwrap();
	};
	write("1.0");
	// The hash covers the tree without `.git`, which is made afterwards.
	lock_to(
		root,
		"nixpkgs",
		&set,
		serde_json::json!({ "type": "git", "url": format!("file://{}", set.display()) }),
	);
	for arguments in [&["init", "-q"][..], &["add", "flake.nix"]] {
		let done = Command::new("git")
			.args(arguments)
			.current_dir(&set)
			.env("HOME", root)
			.status()
			.expect("git");
		assert!(done.success());
	}
	let search = || {
		run(
			root,
			&root.join("project"),
			&["package", "search", "finder"],
		)
	};
	let output = search();
	assert!(
		text(&output.stdout).contains("1.0"),
		"{}",
		text(&output.stderr)
	);
	write("2.0");
	let output = search();
	assert_eq!(output.status.code(), Some(1), "{}", text(&output.stdout));
	let said = text(&output.stderr);
	assert!(said.contains("changed since it was locked"), "{said}");
}
