//! `noxi offline check`: commands that need the network, staged ones, and
//! ones whose evidence a collection or a daemon would spoil.
mod common;

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use common::{Fixture, fails, ok, text};
use serde_json::{Value, json};

/// The JSON report of checking `command` with the flags `flags`.
fn check(fixture: &Fixture, flags: &[&str], command: &[&str]) -> (Option<i32>, Value) {
	let mut args = vec!["offline", "check", "--json"];
	args.extend(flags);
	args.push("--");
	args.extend(command);
	let output = fixture.noxi(&args);
	(
		output.status.code(),
		serde_json::from_slice(&output.stdout)
			.unwrap_or_else(|_| panic!("{}", text(&output.stderr))),
	)
}

/// The names of what a report says is missing, of one kind.
fn missing(report: &Value, kind: &str) -> Vec<String> {
	report["missing"]
		.as_array()
		.unwrap_or_else(|| panic!("{report}"))
		.iter()
		.filter(|entry| entry["kind"] == kind)
		.map(|entry| entry["name"].as_str().unwrap().to_owned())
		.collect()
}

fn pack(fixture: &Fixture, name: &str, file: &str, contents: &str) {
	let tree = fixture.path(&format!("tree-{name}/top"));
	fs::create_dir_all(&tree).unwrap();
	fs::write(tree.join(file), contents).unwrap();
	assert!(
		Command::new("tar")
			.arg("-czf")
			.arg(fixture.path(&format!("{name}.tar.gz")))
			.arg("-C")
			.arg(tree.parent().unwrap())
			.arg("top")
			.status()
			.unwrap()
			.success()
	);
}

fn collect(fixture: &Fixture) {
	ok(fixture.noxi(&["store", "gc"]));
}

/// A flake with an input it uses and one it does not, whose package has a
/// source to download and a program that reads the URL in `PING`.
struct Project {
	fixture: Fixture,
	url: String,
}

impl Project {
	fn new() -> Self {
		let fixture = Fixture::new();
		let url = fixture.serve();
		pack(&fixture, "used", "text", "from the input");
		pack(&fixture, "unused", "text", "never read");
		fs::write(fixture.path("data"), "from the source\n").unwrap();
		fs::write(fixture.path("ping"), "pong\n").unwrap();
		let hash = ok(fixture.noxi(&["hash", "file", &fixture.path("data").to_string_lossy()]));
		// The busybox stays when the store is collected.
		std::os::unix::fs::symlink(
			&fixture.busybox,
			fixture.path("root/nix/var/nix/gcroots/busybox"),
		)
		.unwrap();
		let package = fixture.derivation(
			"package",
			r#"
				mkdir -p $out/bin
				cat $input/text $src > $out/text
				echo '#!'$PATH/sh > $out/bin/package
				echo "$PATH/wget -q -O - $url/ping" >> $out/bin/package
				chmod +x $out/bin/package
			"#,
			&format!(
				"url = \"{url}\"; input = used; src = derivation {{ name = \"data\"; system = \"builtin\"; builder = \"builtin:fetchurl\"; url = \"{url}/data\"; outputHashMode = \"flat\"; outputHash = \"{hash}\"; }};"
			),
		);
		fs::write(
			fixture.path("project/flake.nix"),
			format!(
				"{{\n\tinputs.used = {{ url = \"{url}/used.tar.gz\"; flake = false; }};\n\tinputs.unused = {{ url = \"{url}/unused.tar.gz\"; flake = false; }};\n\toutputs = {{ self, used, unused }}: {{\n\t\tpackages.x86_64-linux.default = {package};\n\t}};\n}}\n"
			),
		)
		.unwrap();
		let project = Self { fixture, url };
		ok(project
			.fixture
			.noxi(&["flake", "lock", &project.reference()]));
		project.forget();
		project
	}

	fn reference(&self) -> String {
		format!("path:{}", self.fixture.path("project").display())
	}

	/// Remove what evaluations left behind.
	fn forget(&self) {
		let _ = fs::remove_dir_all(self.fixture.path("home/.cache"));
		collect(&self.fixture);
	}
}

#[test]
fn a_flake_is_staged_and_survives_a_collection() {
	let project = Project::new();
	let (fixture, url) = (&project.fixture, &project.url);
	let reference = project.reference();
	let build = ["build", "--impure", &reference];
	let (code, report) = check(fixture, &[], &build);
	assert_eq!(code, Some(1));
	assert_eq!(report["result"], "not-ready");
	// Both locked inputs are listed, and only one is known to be needed.
	let inputs = report["missing"].as_array().unwrap();
	assert_eq!(inputs.len(), 2, "{report}");
	for (name, needed) in [("used", json!(true)), ("unused", Value::Null)] {
		let input = inputs
			.iter()
			.find(|input| {
				input["name"]
					.as_str()
					.unwrap()
					.starts_with(&format!("{url}/{name}.tar.gz"))
			})
			.unwrap_or_else(|| panic!("{report}"));
		assert_eq!(input["needed"], needed, "{report}");
		assert!(
			input["detail"]
				.as_str()
				.unwrap()
				.starts_with(&format!("locked as '{name}'"))
		);
	}
	assert!(!fixture.path("project/result").exists());

	let (code, report) = check(fixture, &["--stage"], &build);
	assert_eq!(
		(code, &report["result"]),
		(Some(0), &json!("ready")),
		"{report}"
	);
	// Nothing the build does not need was fetched.
	assert_eq!(
		report["staged"]["downloaded"],
		json!([format!("{url}/used.tar.gz")])
	);
	assert_eq!(report["staged"]["built"].as_array().unwrap().len(), 2);
	// The input, the package and the busybox that it names.
	let needs = report["needs"].as_object().unwrap();
	assert_eq!(needs.len(), 3, "{report}");
	assert!(
		needs.values().all(|path| path["rooted"] == true),
		"{report}"
	);

	// The roots alone are enough, without any cache of the evaluator.
	project.forget();
	let (code, report) = check(fixture, &[], &build);
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(report["built"], json!([]));

	let roots = fixture.path("home/.local/state/nix/offline");
	fs::remove_dir_all(&roots).unwrap();
	let (code, report) = check(fixture, &[], &build);
	assert_eq!(code, Some(0));
	assert!(
		report["needs"]
			.as_object()
			.unwrap()
			.iter()
			.all(|(path, needed)| needed["rooted"] == (*path == fixture.busybox)),
		"{report}"
	);
	let shown = text(
		&fixture
			.noxi(&["offline", "check", "--", "build", "--impure", &reference])
			.stdout,
	);
	assert!(
		shown.contains("a garbage collection would remove 2 store paths"),
		"{shown}"
	);
	project.forget();
	assert_eq!(check(fixture, &[], &build).0, Some(1));
}

#[test]
fn a_program_that_needs_the_network_is_found_out_by_running_it() {
	let project = Project::new();
	let fixture = &project.fixture;
	let reference = project.reference();
	let run = ["run", "--impure", &reference];
	// It works with the network, which this host has at least on loopback.
	assert_eq!(ok(fixture.noxi(&run)), "pong");
	let (code, report) = check(fixture, &[], &run);
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(report["program"]["started"], false);
	let (code, report) = check(fixture, &["--execute"], &run);
	assert_eq!(code, Some(1), "{report}");
	assert_eq!(report["program"]["started"], true);
	// A shell with the package needs no network itself.
	let shell = ["shell", "--impure", &reference, "--command", "package"];
	assert_eq!(check(fixture, &[], &shell).0, Some(0));
	let absent = [
		"shell",
		"--impure",
		&reference,
		"--command",
		"no-such-program",
	];
	let (code, report) = check(fixture, &[], &absent);
	assert_eq!(code, Some(1));
	assert!(
		report["error"]
			.as_str()
			.unwrap()
			.contains("there is no such program")
	);
}

/// The store path of the `bash` on the host.
fn bash() -> String {
	let path = std::env::var("PATH").unwrap_or_default();
	let bash = std::env::split_paths(&format!("/run/current-system/sw/bin:{path}"))
		.map(|directory| directory.join("bash"))
		.find(|bash| bash.exists())
		.expect("bash on the PATH");
	let bash = fs::canonicalize(bash).unwrap();
	let package = bash.parent().unwrap().parent().unwrap();
	assert!(
		package.starts_with("/nix/store"),
		"bash is not from a store"
	);
	package.to_string_lossy().into_owned()
}

#[test]
fn a_development_shell_that_falls_back_says_what_it_did_without() {
	let fixture = Fixture::new();
	let url = fixture.serve();
	fs::write(fixture.path("source"), "source\n").unwrap();
	let hash = ok(fixture.noxi(&["hash", "file", &fixture.path("source").to_string_lossy()]));
	let bash = bash();
	ok(fixture
		.command(Path::new(env!("CARGO_BIN_EXE_noxi")))
		.env_remove("NIX_REMOTE")
		.args(["copy", "--no-check-sigs", "--to", &fixture.store(), &bash])
		.output()
		.unwrap());
	// `develop` takes its interactive shell from nixpkgs, or the one there is.
	fs::create_dir(fixture.path("nixpkgs")).unwrap();
	let interactive = fixture.derivation(
		"interactive",
		"mkdir -p $out/bin; cat $src > $out/source; ln -s $bash/bin/bash $out/bin/bash",
		&format!(
			"bash = builtins.storePath {bash}; src = derivation {{ name = \"source\"; system = \"builtin\"; builder = \"builtin:fetchurl\"; url = \"{url}/source\"; outputHashMode = \"flat\"; outputHash = \"{hash}\"; }};"
		),
	);
	fs::write(
		fixture.path("nixpkgs/flake.nix"),
		format!(
			"{{ outputs = _: {{ legacyPackages.x86_64-linux.bashInteractive = {interactive}; }}; }}"
		),
	)
	.unwrap();
	let registry = fixture.path("registry.json").to_string_lossy().into_owned();
	fs::write(
		&registry,
		json!({"version": 2, "flakes": [{
			"from": {"type": "indirect", "id": "nixpkgs"},
			"to": {"type": "path", "path": fixture.path("nixpkgs")},
		}]})
		.to_string(),
	)
	.unwrap();
	let expression = format!(
		"derivation {{ name = \"dev\"; system = \"x86_64-linux\"; builder = \"${{builtins.storePath {bash}}}/bin/bash\"; args = [ \"-c\" \"echo > $out\" ]; outputs = [ \"out\" ]; PATH = \"${{builtins.storePath {}}}/bin\"; }}",
		fixture.busybox
	);
	let develop = [
		"develop",
		"--impure",
		"--option",
		"flake-registry",
		&registry,
		"--expr",
		&expression,
	];
	let (code, report) = check(&fixture, &[], &develop);
	assert_eq!(code, Some(0), "{report}");
	let without = report["wentWithout"].as_array().unwrap();
	assert_eq!(without.len(), 1, "{report}");
	assert!(
		without[0]["name"]
			.as_str()
			.unwrap()
			.ends_with("-interactive")
	);
	// A refused build is not counted as one that was made.
	let built = report["built"].as_array().unwrap();
	assert!(
		built.len() == 1 && built[0].as_str().unwrap().ends_with("-dev-env.drv"),
		"{report}"
	);

	let (code, report) = check(&fixture, &["--stage"], &develop);
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(report["wentWithout"], json!([]));
	let program = report["program"]["path"].as_str().unwrap();
	assert!(program.ends_with("-interactive/bin/bash"), "{report}");
	// The bash and the busybox that the expressions name are among them.
	let needs = report["needs"].as_object().unwrap();
	assert_eq!(needs.len(), 4, "{report}");
	assert!(needs.values().all(|path| path["rooted"] == true));
	collect(&fixture);
	let (code, report) = check(&fixture, &[], &develop);
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(report["wentWithout"], json!([]));
}

#[test]
fn sources_that_are_already_there_are_staged_too() {
	let fixture = Fixture::new();
	let url = fixture.serve();
	pack(&fixture, "tree", "text", "contents\n");
	fs::write(fixture.path("file"), "contents\n").unwrap();
	let hash = |mode: &str, path: &str| {
		ok(fixture.noxi(&["hash", mode, &fixture.path(path).to_string_lossy()]))
	};
	let (file, tree) = (hash("file", "file"), hash("path", "tree-tree/top"));
	let file_tree = hash("path", "file");
	let repository = fixture.path("repository");
	fs::create_dir(&repository).unwrap();
	fs::write(repository.join("text"), "contents\n").unwrap();
	let git = |args: &[&str]| {
		ok(fixture
			.command(Path::new("git"))
			.arg("-C")
			.arg(&repository)
			.args(["-c", "user.name=test", "-c", "user.email=test@localhost"])
			.args(args)
			.output()
			.unwrap())
	};
	git(&["init", "--quiet", "--initial-branch=main"]);
	git(&["add", "text"]);
	git(&["commit", "--quiet", "--message", "one"]);
	let revision = git(&["rev-parse", "HEAD"]);
	let repository = repository.display();
	for expression in [
		format!(
			"builtins.readFile (builtins.fetchurl {{ url = \"{url}/file\"; sha256 = \"{file}\"; }})"
		),
		format!(
			"builtins.readFile (builtins.fetchTarball {{ url = \"{url}/tree.tar.gz\"; sha256 = \"{tree}\"; }} + \"/text\")"
		),
		format!(
			"builtins.readFile (builtins.fetchTree {{ type = \"tarball\"; url = \"{url}/tree.tar.gz\"; narHash = \"{tree}\"; }} + \"/text\")"
		),
		format!(
			"builtins.readFile (builtins.fetchTree {{ type = \"file\"; url = \"{url}/file\"; narHash = \"{file_tree}\"; }})"
		),
		format!(
			"builtins.readFile (builtins.fetchGit {{ url = \"file://{repository}\"; rev = \"{revision}\"; }} + \"/text\")"
		),
	] {
		let eval = ["eval", "--raw", "--expr", &expression];
		assert_eq!(ok(fixture.noxi(&eval)), "contents", "{expression}");
		let (code, report) = check(&fixture, &[], &eval);
		assert_eq!(code, Some(0), "{expression}: {report}");
		let rooted = |report: &Value| -> Vec<bool> {
			report["needs"]
				.as_object()
				.unwrap()
				.values()
				.map(|path| path["rooted"] == true)
				.collect()
		};
		// A file has a path as it was downloaded and one as a tree.
		let every = |report: &Value, wanted: bool| {
			let rooted = rooted(report);
			assert!(!rooted.is_empty(), "{expression}: {report}");
			assert!(
				rooted.iter().all(|rooted| *rooted == wanted),
				"{expression}: {report}"
			);
		};
		every(&report, false);
		let (code, report) = check(&fixture, &["--stage"], &eval);
		assert_eq!(code, Some(0), "{expression}: {report}");
		every(&report, true);
		collect(&fixture);
		let (code, report) = check(&fixture, &[], &eval);
		assert_eq!(code, Some(0), "{expression}: {report}");
		every(&report, true);
		fs::remove_dir_all(fixture.path("home/.local/state/nix/offline")).unwrap();
		collect(&fixture);
	}
}

#[test]
fn every_missing_source_is_listed() {
	let fixture = Fixture::new();
	let url = fixture.serve();
	for name in ["one", "two", "three"] {
		fs::write(fixture.path(name), format!("{name}\n")).unwrap();
	}
	let source = |name: &str| {
		let hash = ok(fixture.noxi(&["hash", "file", &fixture.path(name).to_string_lossy()]));
		format!(
			"(derivation {{ name = \"{name}\"; system = \"builtin\"; builder = \"builtin:fetchurl\"; url = \"{url}/{name}\"; outputHashMode = \"flat\"; outputHash = \"{hash}\"; }})"
		)
	};
	fixture.build(&source("three"), &[]);
	let inner = fixture.derivation(
		"inner",
		"cat $src > $out",
		&format!("src = {};", source("one")),
	);
	let outer = fixture.derivation(
		"outer",
		"cat $srcs $inner > $out",
		&format!(
			"srcs = [ {} {} ]; inner = {inner};",
			source("two"),
			source("three")
		),
	);
	let build = ["build", "--impure", "--expr", &outer];
	let (code, report) = check(&fixture, &[], &build);
	assert_eq!(code, Some(1));
	let sources: Vec<_> = report["missing"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|entry| entry["kind"] == "source")
		.map(|entry| entry["detail"].as_str().unwrap().to_owned())
		.collect();
	assert_eq!(sources.len(), 2, "{report}");
	assert!(sources.contains(&format!("{url}/one")) && sources.contains(&format!("{url}/two")));
	let outputs = missing(&report, "output");
	assert!(
		outputs.len() == 1 && outputs[0].ends_with("-outer"),
		"{report}"
	);

	// With the sources there, the build itself runs in the namespace.
	fixture.build(&source("one"), &[]);
	fixture.build(&source("two"), &[]);
	let (code, report) = check(&fixture, &[], &build);
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(report["built"].as_array().unwrap().len(), 2);
}

#[test]
fn metadata_a_reference_needs_is_listed() {
	let fixture = Fixture::new();
	let url = fixture.serve();
	pack(
		&fixture,
		"dep",
		"flake.nix",
		"{ outputs = _: { text = \"hi\"; }; }",
	);
	fs::write(
		fixture.path("registry.json"),
		json!({"version": 2, "flakes": [{
			"from": {"type": "indirect", "id": "dep"},
			"to": {"type": "tarball", "url": format!("{url}/dep.tar.gz")},
		}]})
		.to_string(),
	)
	.unwrap();
	let registry = format!("{url}/registry.json");
	let eval = ["eval", "--option", "flake-registry", &registry, "dep#text"];
	let (code, report) = check(&fixture, &[], &eval);
	assert_eq!(code, Some(1));
	assert_eq!(
		missing(&report, "metadata"),
		std::slice::from_ref(&registry),
		"{report}"
	);
	let (code, report) = check(&fixture, &["--stage"], &eval);
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(report["staged"]["downloaded"].as_array().unwrap().len(), 2);
	collect(&fixture);
	assert_eq!(check(&fixture, &[], &eval).0, Some(0));
}

struct Daemon(Child);

impl Drop for Daemon {
	fn drop(&mut self) {
		let _ = self.0.kill();
		let _ = self.0.wait();
	}
}

#[test]
fn a_daemon_may_not_lend_its_network() {
	let fixture = Fixture::new();
	let url = fixture.serve();
	fs::write(fixture.path("one"), "one\n").unwrap();
	let socket = fixture.path("socket");
	let _daemon = Daemon(
		fixture
			.command(Path::new(env!("CARGO_BIN_EXE_noxi")))
			.env("NIX_DAEMON_SOCKET_PATH", &socket)
			.arg("daemon")
			.stderr(Stdio::null())
			.spawn()
			.unwrap(),
	);
	for _ in 0..200 {
		if socket.exists() {
			break;
		}
		std::thread::sleep(std::time::Duration::from_millis(50));
	}
	let remote = format!(
		"unix://{}?root={}",
		socket.display(),
		fixture.path("root").display()
	);
	let hash = ok(fixture.noxi(&["hash", "file", &fixture.path("one").to_string_lossy()]));
	let package = fixture.derivation(
		"package",
		"cat $src > $out",
		&format!(
			"src = derivation {{ name = \"one\"; system = \"builtin\"; builder = \"builtin:fetchurl\"; url = \"{url}/one\"; outputHashMode = \"flat\"; outputHash = \"{hash}\"; }};"
		),
	);
	let build = ["build", "--impure", "--expr", &package];
	let (code, report) = check(&fixture, &["--store", &remote], &build);
	assert_eq!(code, Some(1), "{report}");
	assert_eq!(missing(&report, "source").len(), 1, "{report}");
	assert!(
		!fs::read_dir(fixture.path("root/nix/store"))
			.unwrap()
			.any(|entry| entry
				.unwrap()
				.file_name()
				.to_string_lossy()
				.ends_with("-one"))
	);
	let (code, report) = check(&fixture, &["--store", &remote, "--stage"], &build);
	assert_eq!(code, Some(0), "{report}");
	let needs = report["needs"].as_object().unwrap();
	assert!(
		needs.len() == 2 && needs.values().all(|path| path["rooted"] == true),
		"{report}"
	);
}

#[test]
fn what_cannot_be_proven_is_not_called_ready() {
	let fixture = Fixture::new();
	// A command that fails for another reason.
	let error = fails(fixture.noxi(&[
		"offline",
		"check",
		"--stage",
		"--",
		"eval",
		"--expr",
		"throw \"broken\"",
	]));
	assert!(error.contains("fails with the network too"), "{error}");
	let output = fixture.noxi(&["offline", "check", "--", "store", "gc"]);
	assert_eq!(output.status.code(), Some(1));
	assert!(text(&output.stderr).contains("give one of these commands"));
	// The derivations would be in a store that nobody looks at.
	let store = fixture.store();
	let output = fixture.noxi(&[
		"offline",
		"check",
		"--",
		"build",
		"--eval-store",
		&store,
		"--expr",
		"1",
	]);
	assert_eq!(output.status.code(), Some(1));
	assert!(text(&output.stderr).contains("'--eval-store' cannot be checked"));
	// A system that lets nobody make network namespaces.
	let output = fixture
		.command(Path::new("unshare"))
		.args(["--user", "--map-root-user", "sh", "-c"])
		.arg(
			"echo 0 > /proc/sys/user/max_net_namespaces && exec \"$0\" offline check -- eval --expr 1",
		)
		.arg(env!("CARGO_BIN_EXE_noxi"))
		.output()
		.unwrap();
	assert_eq!(output.status.code(), Some(2), "{}", text(&output.stderr));
	assert!(text(&output.stdout).starts_with("not proven"));
}

#[test]
fn a_failure_no_request_explains_is_not_put_on_the_network() {
	let fixture = Fixture::new();
	let output = fixture.noxi(&[
		"offline",
		"check",
		"--",
		"eval",
		"--expr",
		"throw \"broken anyway\"",
	]);
	assert_eq!(output.status.code(), Some(1));
	let shown = text(&output.stdout);
	assert!(
		shown.contains("none of its recorded requests failed for want of one"),
		"{shown}"
	);
	assert!(shown.contains("broken anyway"), "{shown}");
	assert!(!text(&output.stderr).contains("Internet access"));

	// A builder that fails by itself, with everything it needs there.
	let input = fixture.derivation("input", "echo input > $out", "");
	let broken = fixture.derivation(
		"broken",
		"echo \"no good\" >&2; exit 3",
		&format!("input = {input};"),
	);
	let build = ["build", "--impure", "--expr", &broken];
	let (code, report) = check(&fixture, &[], &build);
	assert_eq!(code, Some(1), "{report}");
	assert_eq!(report["result"], "not-ready", "{report}");
	assert_eq!(report["missing"], json!([]), "{report}");
	assert_eq!(report["failedBuilding"], true, "{report}");
	let output = fixture.noxi(&[&["offline", "check", "--"][..], &build].concat());
	let shown = text(&output.stdout);
	assert!(
		shown.contains("the builder that failed is kept from the network in either case"),
		"{shown}"
	);

	// A builder that may use the network can fail for want of it.
	let url = fixture.serve();
	fs::write(fixture.path("one"), "one\n").unwrap();
	let fetcher = fixture.derivation(
		"fetcher",
		&format!("wget -q -O $out {url}/one"),
		"__impure = true; outputHashMode = \"recursive\"; outputHashAlgo = \"sha256\";",
	);
	let build = [
		"build",
		"--extra-experimental-features",
		"impure-derivations ca-derivations",
		"--no-link",
		"--impure",
		"--expr",
		&fetcher,
	];
	let (code, report) = check(&fixture, &[], &build);
	assert_eq!(code, Some(1), "{report}");
	let failed = report["failedBuilders"].as_array().unwrap();
	assert_eq!(failed.len(), 1, "{report}");
	assert_eq!(failed[0]["privateNetwork"], false, "{report}");
	let output = fixture.noxi(&[&["offline", "check", "--"][..], &build].concat());
	let shown = text(&output.stdout);
	assert!(
		shown.contains("in a builder that may use the network")
			&& !shown.contains("in either case"),
		"{shown}"
	);
	ok(fixture.noxi(&build));
}

/// Run `command` for real in a network namespace of its own.
fn without_network(fixture: &Fixture, command: &[&str]) -> std::process::Output {
	fixture
		.command(Path::new("unshare"))
		.args(["--map-current-user", "--net"])
		.arg(env!("CARGO_BIN_EXE_noxi"))
		.args(command)
		.output()
		.unwrap()
}

/// Give up the roots that `--stage` made.
fn unstage(fixture: &Fixture) {
	let _ = fs::remove_dir_all(fixture.path("home/.local/state/nix/offline"));
	collect(fixture);
}

const ADDRESSED: &str =
	"__contentAddressed = true; outputHashMode = \"recursive\"; outputHashAlgo = \"sha256\";";

/// A fixture with a source on a server, and the expression that fetches it.
fn with_source() -> (Fixture, String) {
	let fixture = Fixture::new();
	// Otherwise a collection takes the shell of the builders along, unless some
	// process on this host happens to run it.
	std::os::unix::fs::symlink(
		&fixture.busybox,
		fixture.path("root/nix/var/nix/gcroots/busybox"),
	)
	.unwrap();
	let url = fixture.serve();
	fs::write(fixture.path("source"), "source\n").unwrap();
	let hash = ok(fixture.noxi(&["hash", "file", &fixture.path("source").to_string_lossy()]));
	let source = format!(
		"(derivation {{ name = \"source\"; system = \"builtin\"; builder = \"builtin:fetchurl\"; url = \"{url}/source\"; outputHashMode = \"flat\"; outputHash = \"{hash}\"; }})"
	);
	(fixture, source)
}

/// The names of the store paths a report says the command needs.
fn needs(report: &Value) -> Vec<String> {
	report["needs"]
		.as_object()
		.unwrap_or_else(|| panic!("{report}"))
		.keys()
		.map(|path| path["/nix/store/".len() + 33..].to_owned())
		.collect()
}

#[test]
fn what_is_called_ready_works_after_a_collection() {
	let (fixture, source) = with_source();
	let features = "ca-derivations dynamic-derivations impure-derivations recursive-nix";
	let system = "--extra-experimental-features";
	let plain = |name: &str, more: &str| {
		fixture.derivation(name, "cat $src > $out", &format!("src = {source}; {more}"))
	};
	let addressed = plain("addressed", ADDRESSED);
	let on_addressed = |name: &str, more: &str| {
		fixture.derivation(
			name,
			"cat $src > $out",
			&format!("src = {addressed}; {more}"),
		)
	};
	let produced = format!(
		"(let inner = {}; producer = {}; in {})",
		plain("inner", ""),
		fixture.derivation(
			"inner.drv",
			"cp $drv $out",
			"drv = builtins.unsafeDiscardOutputDependency inner.drvPath; __contentAddressed = true; outputHashMode = \"text\"; outputHashAlgo = \"sha256\";",
		),
		fixture.derivation(
			"dynamic",
			"cat $src > $out",
			"src = builtins.outputOf producer.outPath \"out\";",
		)
	);
	let impure = "__impure = true; outputHashMode = \"recursive\"; outputHashAlgo = \"sha256\";";
	let impure_twice = fixture.derivation(
		"impure-twice",
		"cat $src > $out",
		&format!("src = {}; {impure}", plain("impure", impure)),
	);
	let imported = format!(
		"(let read = builtins.readFile {}; in {})",
		plain("imported", ""),
		fixture.derivation("importing", "echo \"$text\" > $out", "text = read;"),
	);
	for (name, expression, flags, needed) in [
		("plain", plain("plain", ""), &[][..], "plain"),
		("rebuilt", plain("rebuilt", ""), &["--rebuild"], "source"),
		("repaired", plain("repaired", ""), &["--repair"], "repaired"),
		("addressed", addressed.clone(), &[], "addressed"),
		("chain", on_addressed("chain", ADDRESSED), &[], "chain"),
		("deferred", on_addressed("deferred", ""), &[], "deferred"),
		("dynamic", produced, &[], "dynamic"),
		("impure", impure_twice, &[], "source"),
		("import", imported, &[], "imported"),
	] {
		let mut command = vec!["build", system, features, "--impure", "--no-link"];
		if flags.contains(&"--rebuild") {
			// There has to be something to compare with.
			let mut first = command.clone();
			first.extend(["--expr", &expression]);
			ok(fixture.noxi(&first));
		}
		command.extend(flags);
		command.extend(["--expr", &expression]);
		let (code, report) = check(&fixture, &["--stage"], &command);
		assert_eq!(code, Some(0), "{name}: {report}");
		assert_eq!(report["result"], "ready", "{name}: {report}");
		assert!(
			needs(&report).iter().any(|path| path == needed),
			"{name}: {report}"
		);
		assert!(
			report["needs"]
				.as_object()
				.unwrap()
				.values()
				.all(|path| path["rooted"] == true),
			"{name}: {report}"
		);
		collect(&fixture);
		let output = without_network(&fixture, &command);
		assert!(
			output.status.success(),
			"{name}: {report}\n{}",
			text(&output.stderr)
		);
		// The roots were what kept it.
		unstage(&fixture);
		assert!(
			!without_network(&fixture, &command).status.success(),
			"{name}"
		);
	}
}

#[test]
fn what_only_some_collections_keep_is_not_called_rooted() {
	let (fixture, source) = with_source();
	let features = "ca-derivations";
	let inner = fixture.derivation(
		"inner",
		"cat $src > $out",
		&format!("src = {source}; {ADDRESSED}"),
	);
	let outer = fixture.derivation(
		"outer",
		"cat $src > $out",
		&format!("src = {inner}; {ADDRESSED}"),
	);
	let command = [
		"build",
		"--extra-experimental-features",
		features,
		"--impure",
		"--no-link",
		"--expr",
		&outer,
	];
	ok(fixture.noxi(&command));
	// Everything has a root but the outputs, which `keep-outputs` keeps if the
	// collection reads their derivations first.
	for entry in fs::read_dir(fixture.path("root/nix/store")).unwrap() {
		let name = entry.unwrap().file_name().into_string().unwrap();
		if name.ends_with(".drv") {
			std::os::unix::fs::symlink(
				format!("/nix/store/{name}"),
				fixture.path(&format!("root/nix/var/nix/gcroots/{name}")),
			)
			.unwrap();
		}
	}
	let flags = [
		"--extra-experimental-features",
		features,
		"--option",
		"keep-outputs",
		"true",
	];
	let (code, report) = check(&fixture, &flags, &command);
	assert_eq!(code, Some(0), "{report}");
	let rooted = |report: &Value| {
		let (_, need) = report["needs"]
			.as_object()
			.unwrap()
			.iter()
			.find(|(path, _)| path.ends_with("-outer"))
			.unwrap_or_else(|| panic!("{report}"));
		need["rooted"].clone()
	};
	assert_eq!(rooted(&report), false, "{report}");
	let mut staging = vec!["--stage"];
	staging.extend(flags);
	let (code, report) = check(&fixture, &staging, &command);
	assert_eq!(code, Some(0), "{report}");
	let (_, report) = check(&fixture, &flags, &command);
	assert_eq!(rooted(&report), true, "{report}");
}

#[test]
fn a_rebuild_names_the_source_it_cannot_have() {
	let (fixture, source) = with_source();
	let package = fixture.derivation("package", "cat $src > $out", &format!("src = {source};"));
	let output = fixture.build(&package, &[]);
	let rebuild = [
		"build",
		"--rebuild",
		"--impure",
		"--no-link",
		"--expr",
		&package,
	];
	// It works as long as nobody collects the source.
	let (code, report) = check(&fixture, &[], &rebuild);
	assert_eq!(code, Some(0), "{report}");
	assert!(
		needs(&report).iter().any(|path| path == "source"),
		"{report}"
	);
	let keep = fixture.path("root/nix/var/nix/gcroots/package");
	std::os::unix::fs::symlink(&output, &keep).unwrap();
	collect(&fixture);
	let (code, report) = check(&fixture, &[], &rebuild);
	assert_eq!(code, Some(1), "{report}");
	assert_eq!(missing(&report, "source").len(), 1, "{report}");
	let outputs = report["missing"].as_array().unwrap();
	assert!(
		outputs.iter().any(|entry| entry["kind"] == "output"
			&& entry["needed"] == true
			&& entry["name"].as_str().unwrap().ends_with("-source")),
		"{report}"
	);
}

#[test]
fn an_evaluation_error_after_a_build_is_not_put_on_the_builder() {
	let fixture = Fixture::new();
	let imported = fixture.derivation("imported", "echo 1 > $out", "");
	let expression = format!("builtins.seq (import {imported}) (throw \"an error of its own\")");
	let eval = ["eval", "--impure", "--expr", &expression];
	// Built by the check itself, and there already.
	for _ in 0..2 {
		let (code, report) = check(&fixture, &[], &eval);
		assert_eq!(code, Some(1), "{report}");
		assert_eq!(report["failedBuilding"], false, "{report}");
		assert_eq!(report["failedBuilders"], json!([]), "{report}");
		let reason = report["reason"].as_str().unwrap();
		assert!(
			reason.contains("none of its recorded requests failed"),
			"{reason}"
		);
		assert!(
			report["error"]
				.as_str()
				.unwrap()
				.contains("an error of its own")
		);
	}
	// A failure of the build still is one.
	let failing = fixture.derivation("failing", "exit 3", "");
	let (_, report) = check(
		&fixture,
		&[],
		&["eval", "--impure", "--expr", &format!("import {failing}")],
	);
	assert_eq!(report["failedBuilding"], true, "{report}");
	assert_eq!(
		report["failedBuilders"].as_array().unwrap().len(),
		1,
		"{report}"
	);
	// So is an output with a wrong hash, though its builder succeeded.
	let wrong = fixture.derivation(
		"wrong",
		"echo other > $out",
		"outputHashMode = \"flat\"; outputHash = \"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAE=\";",
	);
	let (code, report) = check(&fixture, &[], &["build", "--impure", "--expr", &wrong]);
	assert_eq!(code, Some(1), "{report}");
}

#[test]
fn what_cannot_be_recorded_is_not_called_ready() {
	let (fixture, source) = with_source();
	let package = |name: &str, more: &str| {
		fixture.derivation(name, "cat $src > $out", &format!("src = {source}; {more}"))
	};
	let unproven = |flags: &[&str], command: &[&str], why: &str| {
		let (code, report) = check(&fixture, flags, command);
		assert_eq!(code, Some(2), "{report}");
		assert_eq!(report["result"], "unproven", "{report}");
		assert!(report["reason"].as_str().unwrap().contains(why), "{report}");
		let mut line = vec!["offline", "check"];
		line.extend(flags);
		line.push("--");
		line.extend(command);
		let output = fixture.noxi(&line);
		assert_eq!(output.status.code(), Some(2));
		let shown = text(&output.stdout);
		assert!(
			shown.contains("not proven: ") && !shown.contains("\nready: ") && shown.contains(why),
			"{shown}"
		);
	};

	// A builder that calls Nix, each time.
	let recursive = package(
		"recursive",
		"requiredSystemFeatures = [ \"recursive-nix\" ];",
	);
	let build = |flags: &[&'static str], expression: &str| -> Vec<String> {
		let mut command = vec![
			"build",
			"--extra-experimental-features",
			"recursive-nix",
			"--option",
			"extra-system-features",
			"recursive-nix",
			"--impure",
			"--no-link",
		];
		command.extend(flags);
		command.extend(["--expr", expression]);
		command.into_iter().map(str::to_owned).collect()
	};
	fn words(command: &[String]) -> Vec<&str> {
		command.iter().map(String::as_str).collect()
	}
	ok(fixture.noxi(&words(&build(&[], &recursive))));
	let rebuild = build(&["--rebuild"], &recursive);
	unproven(&["--stage"], &words(&rebuild), "whose builder calls Nix");
	unstage(&fixture);

	// Another machine, which has its own network. Once the output is there
	// and has a root, nothing is built any more.
	let machine = fixture.path("machine").to_string_lossy().into_owned();
	let remote = package("remote", "");
	fixture.build(&source, &[]);
	let build = [
		"build",
		"--impure",
		"--no-link",
		"--max-jobs",
		"0",
		"--builders",
		&machine,
		"--expr",
		&remote,
	];
	let (code, report) = check(&fixture, &[], &build);
	assert_eq!(
		(code, &report["result"]),
		(Some(2), &json!("unproven")),
		"{report}"
	);
	assert!(
		report["reason"]
			.as_str()
			.unwrap()
			.contains("on another machine"),
		"{report}"
	);
	let (code, report) = check(&fixture, &["--stage"], &build);
	assert_eq!(code, Some(0), "{report}");
	collect(&fixture);
	ok(without_network(&fixture, &build));
	unstage(&fixture);

	// A daemon that is to build again what is there.
	let socket = fixture.path("socket");
	let _daemon = Daemon(
		fixture
			.command(Path::new(env!("CARGO_BIN_EXE_noxi")))
			.env("NIX_DAEMON_SOCKET_PATH", &socket)
			.arg("daemon")
			.stderr(Stdio::null())
			.spawn()
			.unwrap(),
	);
	for _ in 0..200 {
		if socket.exists() {
			break;
		}
		std::thread::sleep(std::time::Duration::from_millis(50));
	}
	let store = format!(
		"unix://{}?root={}",
		socket.display(),
		fixture.path("root").display()
	);
	let again = package("again", "");
	fixture.build(&again, &[]);
	let rebuild = [
		"build",
		"--rebuild",
		"--impure",
		"--no-link",
		"--expr",
		&again,
	];
	unproven(&["--store", &store], &rebuild, "a network of its own");
	unproven(
		&["--store", &store, "--stage"],
		&rebuild,
		"a network of its own",
	);
}

#[test]
fn what_the_fetchers_remember_is_named() {
	let fixture = Fixture::new();
	let url = fixture.serve();
	pack(&fixture, "tree", "text", "contents\n");
	let address = format!("{url}/tree.tar.gz");
	// Without a hash, only the cache knows which store path that was.
	let expression = format!("builtins.readFile (builtins.fetchTarball \"{address}\" + \"/text\")");
	let eval = ["eval", "--impure", "--raw", "--expr", &expression];
	let (code, report) = check(&fixture, &["--stage"], &eval);
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(report["fromFetcherCache"], json!([address]), "{report}");
	let cache = fixture.path("home/.cache/nix");
	assert_eq!(report["fetcherCache"], json!([cache]), "{report}");
	let shown = text(
		&fixture
			.noxi(&[&["offline", "check", "--"][..], &eval].concat())
			.stdout,
	);
	assert!(
		shown.contains(cache.to_str().unwrap()) && shown.contains(&address),
		"{shown}"
	);
	collect(&fixture);
	assert_eq!(ok(without_network(&fixture, &eval)), "contents");
	fs::remove_dir_all(&cache).unwrap();
	assert_eq!(check(&fixture, &[], &eval).0, Some(1));
}

#[test]
fn what_a_cache_in_a_file_provided_is_kept_without_it() {
	let (fixture, source) = with_source();
	let package = fixture.derivation("package", "cat $src > $out", &format!("src = {source};"));
	let cache = fixture.path("binary-cache");
	let url = format!("file://{}", cache.display());
	for expression in [&source, &package] {
		let output = fixture.build(expression, &[]);
		ok(fixture.noxi(&["copy", "--no-check-sigs", "--to", &url, &output]));
	}
	let build = |flags: &[&'static str]| -> Vec<String> {
		let mut command = vec!["build", "--impure", "--no-link", "--substituters", &url];
		command.extend(["--option", "require-sigs", "false"]);
		command.extend(flags);
		command.extend(["--expr", &package]);
		command.into_iter().map(str::to_owned).collect()
	};
	for (flags, needed) in [(&[][..], "package"), (&["--rebuild"], "source")] {
		collect(&fixture);
		if !flags.is_empty() {
			ok(fixture.noxi(&build(&[]).iter().map(String::as_str).collect::<Vec<_>>()));
		}
		let command = build(flags);
		let command: Vec<&str> = command.iter().map(String::as_str).collect();
		let (code, report) = check(&fixture, &["--stage"], &command);
		assert_eq!(code, Some(0), "{report}");
		assert!(needs(&report).iter().any(|path| path == needed), "{report}");
		// The cache is not a store path, and may be gone tomorrow.
		collect(&fixture);
		let aside = fixture.path("aside");
		fs::rename(&cache, &aside).unwrap();
		ok(without_network(&fixture, &command));
		fs::rename(&aside, &cache).unwrap();
		unstage(&fixture);
	}
}
