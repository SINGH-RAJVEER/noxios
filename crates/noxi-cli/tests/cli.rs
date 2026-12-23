use std::process::Command;

use noxi_test_support::tempdir;

#[test]
fn evaluates_a_pure_expression() {
	let (_store, mut command) = eval_command();
	let output = command
		.args(["eval", "--expr", "1 + 2"])
		.output()
		.expect("run noxi");
	assert!(output.status.success());
	assert_eq!(output.stdout, b"3\n");
}

#[test]
fn evaluates_nested_values_before_printing() {
	let (_store, mut command) = eval_command();
	let output = command
		.args(["eval", "--expr", "rec { a = 1; b = [ (a + 1) ]; }"])
		.output()
		.expect("run noxi");
	assert!(output.status.success());
	assert_eq!(output.stdout, b"{ a = 1; b = [ 2 ]; }\n");
}

#[test]
fn evaluates_a_pure_file() {
	let directory = tempdir().expect("temporary directory");
	let path = directory.path().join("answer.nix");
	std::fs::write(&path, "6 * 7").expect("write expression");
	let (_store, mut command) = eval_command();
	let output = command
		.args(["eval", "--file", path.to_str().expect("UTF-8 path")])
		.output()
		.expect("run noxi");
	assert!(output.status.success());
	assert_eq!(output.stdout, b"42\n");
}

#[test]
fn reports_its_preview_version() {
	let output = Command::new(env!("CARGO_BIN_EXE_noxi"))
		.arg("--version")
		.output()
		.expect("run noxi");
	assert_eq!(output.status.code(), Some(0));
	assert_eq!(
		output.stdout,
		format!("noxi {} (preview)\n", env!("CARGO_PKG_VERSION")).as_bytes()
	);
	assert!(output.stderr.is_empty());
}

#[test]
fn rejects_extra_arguments_without_evaluating() {
	let (_store, mut command) = eval_command();
	let output = command
		.args(["eval", "--expr", "1 + 2", "one", "two"])
		.output()
		.expect("run noxi");
	assert_eq!(output.status.code(), Some(1));
	assert!(output.stdout.is_empty());
	assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected argument"));
}

#[test]
fn strict_evaluation_reports_errors_in_nested_values() {
	let (_store, mut command) = eval_command();
	let output = command
		.args(["eval", "--expr", "{ answer = missingName; }"])
		.output()
		.expect("run noxi");
	assert_eq!(output.status.code(), Some(1));
	assert!(output.stdout.is_empty());
	assert!(
		output
			.stderr
			.windows(b"missingName".len())
			.any(|part| part == b"missingName")
	);
}

#[test]
fn rejects_non_utf8_input_file() {
	let directory = tempdir().expect("temporary directory");
	let path = directory.path().join("invalid.nix");
	std::fs::write(&path, [0xff]).expect("write invalid UTF-8");
	let (_store, mut command) = eval_command();
	let output = command
		.args(["eval", "--file", path.to_str().expect("UTF-8 path")])
		.output()
		.expect("run noxi");
	assert_eq!(output.status.code(), Some(1));
	assert!(output.stdout.is_empty());
	assert!(String::from_utf8_lossy(&output.stderr).contains(path.to_str().unwrap()));
}

#[test]
fn reports_a_missing_file() {
	let directory = tempdir().expect("temporary directory");
	let path = directory.path().join("missing.nix");
	let (_store, mut command) = eval_command();
	let output = command
		.args(["eval", "--file", path.to_str().expect("UTF-8 path")])
		.output()
		.expect("run noxi");
	assert_eq!(output.status.code(), Some(1));
	assert!(String::from_utf8_lossy(&output.stderr).contains(path.to_str().unwrap()));
}

#[test]
fn reports_evaluation_errors() {
	let (_store, mut command) = eval_command();
	let output = command
		.args(["eval", "--expr", "missingName"])
		.output()
		.expect("run noxi");
	assert!(!output.status.success());
	assert!(
		output
			.stderr
			.windows(b"missingName".len())
			.any(|part| part == b"missingName")
	);
}

/// `noxi eval` opens a store as `nix eval` does. Each test gets its own, so it
/// passes where the default store cannot be created, as in a build sandbox.
fn eval_command() -> (noxi_test_support::TempDir, Command) {
	let directory = tempdir().expect("temporary directory");
	let command = project_command(directory.path());
	(directory, command)
}

fn project_command(root: &std::path::Path) -> Command {
	let config = root.join("config");
	let store = root.join("store");
	std::fs::create_dir_all(&config).unwrap();
	std::fs::create_dir_all(&store).unwrap();
	let mut command = Command::new(env!("CARGO_BIN_EXE_noxi"));
	command
		.current_dir(root)
		.env_remove("NIX_REMOTE")
		.env("NIX_CONF_DIR", config)
		.env("NIX_USER_CONF_FILES", "")
		.env("NIX_CONFIG", format!(
			"store = local?root={}\nexperimental-features =\nsubstituters =\nflake-registry =\nbuild-users-group =\n",
			store.display(),
		));
	command
}

#[test]
fn evaluates_an_ordinary_flake_without_feature_flags() {
	let directory = tempdir().unwrap();
	let root = directory.path();
	std::fs::write(
		root.join("flake.nix"),
		"{ outputs = { self }: { answer = 42; }; }",
	)
	.unwrap();
	let output = project_command(root)
		.args([
			"eval",
			"--option",
			"experimental-features",
			"",
			"path:.#answer",
		])
		.output()
		.unwrap();
	assert!(
		output.status.success(),
		"{}",
		String::from_utf8_lossy(&output.stderr)
	);
	assert_eq!(output.stdout, b"42\n");
}

#[test]
fn initializes_and_locks_a_standalone_devenv_project() {
	let directory = tempdir().unwrap();
	let root = directory.path();
	let output = project_command(root)
		.args(["flake", "init"])
		.output()
		.unwrap();
	assert!(
		output.status.success(),
		"{}",
		String::from_utf8_lossy(&output.stderr)
	);
	assert!(root.join("devenv.nix").is_file());
	let output = project_command(root)
		.args(["flake", "init"])
		.output()
		.unwrap();
	assert!(!output.status.success());
	std::fs::create_dir(root.join("source")).unwrap();
	std::fs::write(root.join("source/README"), "local input").unwrap();
	std::fs::write(
		root.join("devenv.yaml"),
		concat!(
			"inputs:\n",
			"  nixpkgs: { url: 'path:./source', flake: false }\n",
			"  devenv: { follows: nixpkgs }\n",
		),
	)
	.unwrap();
	let output = project_command(root)
		.args(["env", "show"])
		.output()
		.unwrap();
	assert!(!output.status.success());
	assert!(String::from_utf8_lossy(&output.stderr).contains("missing devenv.lock"));
	let output = project_command(root)
		.args(["flake", "lock"])
		.output()
		.unwrap();
	assert!(
		output.status.success(),
		"{}",
		String::from_utf8_lossy(&output.stderr)
	);
	let lock = std::fs::read_to_string(root.join("devenv.lock")).unwrap();
	assert!(
		lock.contains("\"devenv\": [\n          \"nixpkgs\""),
		"{lock}"
	);
	assert!(!root.join("flake.nix").exists());
	assert!(!root.join("flake.lock").exists());
}

#[test]
fn explains_diagnostic_codes() {
	let output = Command::new(env!("CARGO_BIN_EXE_noxi"))
		.args(["explain", "b0001"])
		.output()
		.expect("run noxi");
	assert!(output.status.success());
	assert!(
		output
			.stdout
			.starts_with(b"B0001: a derivation failed to build\n\n")
	);
	let output = Command::new(env!("CARGO_BIN_EXE_noxi"))
		.args(["explain", "X9999"])
		.output()
		.expect("run noxi");
	assert_eq!(output.status.code(), Some(1));
	assert_eq!(output.stderr, b"error: no diagnostic code 'X9999'\n");
}

/// A reader that has seen enough, such as `grep -q`, closes the output.
#[test]
fn closed_output_is_an_error_and_not_a_panic() {
	let (_store, mut eval) = eval_command();
	eval.args(["eval", "--expr", "builtins.genList (x: x) 100000"]);
	let mut version = Command::new(env!("CARGO_BIN_EXE_noxi"));
	version.arg("--version");
	for mut command in [eval, version] {
		let (reader, writer) = std::io::pipe().expect("pipe");
		drop(reader);
		let output = command
			.stdout(writer)
			.stderr(std::process::Stdio::piped())
			.output()
			.expect("run noxi");
		let error = String::from_utf8_lossy(&output.stderr);
		assert_eq!(output.status.code(), Some(1), "{error}");
		assert!(
			error.contains("error: ") && error.contains("Broken pipe"),
			"{error}"
		);
		assert!(!error.contains("panicked"), "{error}");
	}
}
