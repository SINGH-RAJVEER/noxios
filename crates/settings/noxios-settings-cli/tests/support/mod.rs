//! A private store, a small package set, and a logging `nix` for running the
//! real executable. Nothing here reaches the network or the host's profiles.

#![allow(dead_code, reason = "each test file uses its own part")]

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

/// The revision the fixture locks `nixpkgs-old` to.
pub const OLD_REVISION: &str = "0123456789abcdef0123456789abcdef01234567";

/// The profile of the machine applications.
pub const MACHINE_PROFILE: &str = "root/nix/var/nix/profiles/noxios-applications";

pub struct Fixture {
	dir: tempfile::TempDir,
	system: String,
	env: BTreeMap<String, String>,
	/// Where later runs start, relative to the fixture.
	pub current_dir: Option<String>,
}

/// The `noxi` that a project is evaluated with, which the tests of drafts use
/// too.
fn noxi() -> PathBuf {
	tool("NOXI_TEST_ENGINE_DIR", "debug", "noxi")
}

fn tool(variable: &str, built: &str, file: &str) -> PathBuf {
	let dir = std::env::var_os(variable).map_or_else(
		|| {
			Path::new(env!("CARGO_MANIFEST_DIR"))
				.join("../../../target")
				.join(built)
		},
		PathBuf::from,
	);
	let path = dir.join(file);
	assert!(
		path.exists(),
		"{} is missing; set {variable}, or build it as the root justfile does",
		path.display()
	);
	fs::canonicalize(dir).expect("tool directory").join(file)
}

/// `program` as the test's own PATH finds it.
fn on_path(program: &str) -> PathBuf {
	std::env::var_os("PATH")
		.iter()
		.flat_map(std::env::split_paths)
		.map(|dir| dir.join(program))
		.find(|path| path.is_file())
		.unwrap_or_else(|| panic!("{program} is not on PATH"))
}

pub fn busybox() -> PathBuf {
	let path = tool("NOXI_TEST_BUSYBOX", "test-busybox", "bin/busybox");
	fs::canonicalize(path).expect("busybox")
}

impl Fixture {
	/// A configuration whose lock names version 1.0 of the package set.
	pub fn new() -> Self {
		let dir = tempfile::tempdir().expect("temporary directory");
		let system = format!("{}-linux", std::env::consts::ARCH);
		let fixture = Self {
			env: BTreeMap::new(),
			current_dir: None,
			dir,
			system,
		};
		for name in ["config", "home", "root", "engine", "bin"] {
			fs::create_dir_all(fixture.path(name)).expect("fixture directory");
		}
		let reference = tool("NOXI_REFERENCE_BIN", "nix-reference/bin", "nix");
		for program in ["nix", "nix-env"] {
			// Logs what was run, and stands in for a failure or a crash.
			fixture.script(
				&format!("engine/{program}"),
				&format!(
					"printf '%s\\n' \"{program} $*\" >> {log}\nif [ -e {dir}/fail-{program} ]; then echo 'error: fixture failure' >&2; exit 1; fi\nif [ -e {dir}/crash-{program} ]; then kill -9 $PPID; exit 1; fi\nif [ -e {dir}/rewrite.sed ]; then\n\tfor arg; do shift; set -- \"$@\" \"$(printf '%s' \"$arg\" | {busybox} sed -f {dir}/rewrite.sed)\"; done\nfi\nif [ -e {dir}/late-{program} ]; then {real} \"$@\"; echo 'error: failed at the end' >&2; exit 1; fi\nexec {real} \"$@\"\n",
					busybox = busybox().display(),
					log = fixture.path("commands.log").display(),
					dir = fixture.dir.path().display(),
					real = reference.with_file_name(program).display(),
				),
			);
		}
		// The packaged application puts git on PATH; noxi's fetchers use it.
		fixture.link(on_path("git"), "bin/git");
		fixture.write("config/configuration.nix", "{ ... }: { }\n");
		fixture.write(
			"config/home.nix",
			"{ pkgs, ... }:\n{\n\thome.packages = with pkgs; [\n\t\tviewer\n\t];\n}\n",
		);
		fixture.write(
			"config/flake.nix",
			"{ inputs.nixpkgs.url = \"nixpkgs\"; outputs = _: { }; }\n",
		);
		fixture.package_set("nixpkgs", "1.0");
		fixture.lock("nixpkgs");
		fixture
	}

	pub fn path(&self, relative: &str) -> PathBuf {
		self.dir.path().join(relative)
	}

	pub fn system(&self) -> &str {
		&self.system
	}

	pub fn write(&self, relative: &str, text: &str) {
		let path = self.path(relative);
		fs::create_dir_all(path.parent().expect("parent")).expect("parent directory");
		fs::write(path, text).expect("fixture file");
	}

	pub fn script(&self, relative: &str, body: &str) {
		self.write(relative, &format!("#!/bin/sh\n{body}"));
		fs::set_permissions(self.path(relative), fs::Permissions::from_mode(0o755))
			.expect("script mode");
	}

	pub fn link(&self, target: impl AsRef<Path>, relative: &str) {
		let path = self.path(relative);
		fs::create_dir_all(path.parent().expect("parent")).expect("parent directory");
		symlink(target, path).expect("fixture link");
	}

	/// Writes a package set whose tools are at `version`.
	pub fn package_set(&self, name: &str, version: &str) {
		self.write(
			&format!("{name}/default.nix"),
			&include_str!("../fixtures/packages.nix")
				.replace("@busybox@", &busybox().display().to_string())
				.replace("@version@", version),
		);
		self.write(
			&format!("{name}/flake.nix"),
			&format!(
				"{{ outputs = _: {{ legacyPackages.{0} = import ./. {{ system = \"{0}\"; }}; }}; }}\n",
				self.system
			),
		);
	}

	/// Locks `nixpkgs` to the package set in `name`, as a path.
	pub fn lock(&self, name: &str) {
		self.write_lock(&json!({ "nixpkgs": self.path_node(name) }));
	}

	/// Locks `nixpkgs` to a tree outside the fixture.
	pub fn lock_path(&self, tree: &str) {
		self.write_lock(&json!({ "nixpkgs": self.node(Path::new(tree)) }));
	}

	fn path_node(&self, name: &str) -> Value {
		self.node(&self.path(name))
	}

	fn node(&self, tree: &Path) -> Value {
		json!({
			"locked": {
				"type": "path",
				"path": tree,
				"narHash": self.nar_hash(tree),
				"lastModified": 1,
			},
			"original": { "type": "path", "path": tree },
		})
	}

	/// Also locks `nixpkgs-old`, a GitHub nixpkgs whose tree is `name`. The
	/// engine reads that tree instead of downloading the revision.
	pub fn lock_with_old(&self, current: &str, name: &str) {
		let tree = self.path(name);
		let local = format!("path = \"{}\"; type = \"path\";", tree.display());
		let github = "owner = \"NixOS\"; repo = \"nixpkgs\"; rev = ";
		self.write(
			"rewrite.sed",
			&format!(
				"s|{github}\"{OLD_REVISION}\"; type = \"github\";|{local}|g\ns|type = \"github\"; {github}\"{OLD_REVISION}\";|{local}|g\n"
			),
		);
		self.write_lock(&json!({
			"nixpkgs": self.path_node(current),
			"nixpkgs-old": {
				"locked": {
					"type": "github",
					"owner": "NixOS",
					"repo": "nixpkgs",
					"rev": OLD_REVISION,
					"narHash": self.nar_hash(&tree),
					"lastModified": 1,
				},
				"original": { "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": OLD_REVISION },
			},
		}));
	}

	fn write_lock(&self, inputs: &Value) {
		let mut nodes = inputs.clone();
		let names: serde_json::Map<String, Value> = inputs
			.as_object()
			.expect("inputs")
			.keys()
			.map(|name| (name.clone(), json!(name)))
			.collect();
		nodes["root"] = json!({ "inputs": names });
		let lock = json!({ "version": 7, "root": "root", "nodes": nodes });
		self.write("config/flake.lock", &lock.to_string());
	}

	fn nar_hash(&self, path: &Path) -> String {
		self.nix(&["hash", "path", &path.display().to_string()])
	}

	/// `text` with the GitHub revision replaced as the engine replaces it.
	pub fn offline(&self, text: &str) -> String {
		let github = format!(
			"type = \"github\"; owner = \"NixOS\"; repo = \"nixpkgs\"; rev = \"{OLD_REVISION}\";"
		);
		assert!(text.contains(&github), "{text}");
		text.replace(
			&github,
			&format!(
				"type = \"path\"; path = \"{}\";",
				self.path("old").display()
			),
		)
	}

	/// Runs the engine's `nix` directly, for setting up and checking.
	pub fn nix(&self, args: &[&str]) -> String {
		let output = self
			.isolated(Command::new(tool(
				"NOXI_REFERENCE_BIN",
				"nix-reference/bin",
				"nix",
			)))
			.args(args)
			.output()
			.expect("nix");
		assert!(
			output.status.success(),
			"nix {args:?}: {}",
			String::from_utf8_lossy(&output.stderr)
		);
		String::from_utf8(output.stdout)
			.expect("nix output")
			.trim()
			.to_owned()
	}

	/// Makes `dir` a project whose packages come from the package set
	/// `nixpkgs`, locks it, and puts the real `noxi` behind Settings.
	pub fn project(&self, dir: &str, file: &str, yaml: &str) {
		self.write(
			"nixpkgs/lib/default.nix",
			include_str!("../fixtures/project-lib.nix"),
		);
		self.write("modules/modules/top-level.nix", "{ }\n");
		self.write(
			"modules/flake.nix",
			"{ outputs = _: { modules = ./modules; }; }\n",
		);
		self.write(&format!("{dir}/devenv.nix"), file);
		self.write(
			&format!("{dir}/devenv.yaml"),
			&format!(
				"inputs:\n  nixpkgs: {{ url: \"path:{}\", flake: false }}\n  devenv: {{ url: \"path:{}\" }}\n{yaml}",
				self.path("nixpkgs").display(),
				self.path("modules").display(),
			),
		);
		self.link(noxi(), "engine/noxi");
		let output = self
			.isolated(Command::new(noxi()))
			.args(["env", "lock"])
			.current_dir(self.path(dir))
			.output()
			.expect("noxi");
		assert!(
			output.status.success(),
			"noxi env lock: {}",
			String::from_utf8_lossy(&output.stderr)
		);
	}

	/// Stands in for `sudo`: runs the one kind of command a change of the
	/// machine applications needs, on the profile of this fixture, and refuses
	/// every other. `deny-sudo` makes it refuse that too, and `race` holds
	/// what somebody else does while it asks for the password.
	pub fn machine_applications(&mut self) {
		let profile = self.path(MACHINE_PROFILE);
		fs::create_dir_all(profile.parent().expect("parent")).expect("profiles");
		self.script(
			"bin/sudo",
			&format!(
				"[ $# = 5 ] && [ \"$1 $2 $3\" = \"{engine}/nix-env --profile {profile}\" ] || {{ echo \"refused: $*\" >&2; exit 1; }}\ncase \"$4\" in --set|--switch-generation) ;; *) echo \"refused: $*\" >&2; exit 1 ;; esac\nif [ -e {dir}/deny-sudo ]; then echo 'sudo: a password is required' >&2; exit 1; fi\nif [ -s {dir}/race ]; then while read -r line; do {engine}/nix-env --profile {profile} $line || exit 1; done < {dir}/race; : > {dir}/race; fi\nprintf '%s\\n' \"$*\" >> {dir}/sudo.log\nexec \"$@\"\n",
				engine = self.path("engine").display(),
				profile = self.path(MACHINE_PROFILE).display(),
				dir = self.dir.path().display(),
			),
		);
		let sudo = self.path("bin/sudo").display().to_string();
		self.set("NOXIOS_SETTINGS_SUDO", sudo);
	}

	/// Collects garbage, only ever in this fixture's own store.
	pub fn collect_garbage(&self) {
		let store = self.nix(&["eval", "--impure", "--raw", "--expr", "builtins.storeDir"]);
		assert_eq!(PathBuf::from(store), self.path("store"));
		self.nix(&["store", "gc"]);
	}

	/// Sets a variable for every later run.
	pub fn set(&mut self, name: &str, value: impl Into<String>) {
		self.env.insert(name.into(), value.into());
	}

	fn isolated(&self, mut command: Command) -> Command {
		let at = |name: &str| self.path(name);
		command
			.env_clear()
			.env("HOME", at("home"))
			.env("USER", "tester")
			.env("PATH", at("bin"))
			.env("XDG_CACHE_HOME", at("home/.cache"))
			.env("XDG_CONFIG_HOME", at("home/.config"))
			.env("XDG_STATE_HOME", at("home/.local/state"))
			.env("XDG_DATA_HOME", at("home/.local/share"))
			.env("NIX_REMOTE", "local")
			.env("NIX_STORE_DIR", at("store"))
			.env("NIX_STATE_DIR", at("var"))
			.env("NIX_LOG_DIR", at("log"))
			.env("NIX_CONF_DIR", at("etc"))
			.env(
				"NIX_CONFIG",
				"experimental-features = nix-command flakes\nsandbox = false\nsubstituters =\nflake-registry =\nbuild-users-group =\n",
			)
			.env("NOXIOS_SETTINGS_CONFIG_DIR", at("config"))
			.env("NOXIOS_SETTINGS_ENGINE_DIR", at("engine"))
			.env("NOXIOS_SETTINGS_PROFILE_ROOT", at("root"))
			// Anything that is not served by the test fails at once.
			.env("http_proxy", "http://127.0.0.1:1")
			.env("https_proxy", "http://127.0.0.1:1")
			.env("no_proxy", "127.0.0.1")
			.env("NOXIOS_SETTINGS_RELEASE_LISTING", "http://127.0.0.1:1")
			.env("NOXIOS_SETTINGS_RELEASE_FILES", "http://127.0.0.1:1")
			.env("NOXIOS_SETTINGS_GITHUB_API", "http://127.0.0.1:1")
			.envs(&self.env);
		// Not where the test runs, which is a project itself.
		command.current_dir(self.path(self.current_dir.as_deref().unwrap_or("home")));
		command
	}

	/// Moves the configuration to the dendritic layout: one flake output, and
	/// a tree of modules that is imported as a whole.
	pub fn dendritic(&self) {
		for file in ["home.nix", "configuration.nix"] {
			fs::remove_file(self.path("config").join(file)).expect("single file");
		}
		for file in ["flake.nix", "modules/host.nix", "modules/desktop.nix"] {
			let source = Path::new(env!("CARGO_MANIFEST_DIR"))
				.join("../noxios-settings-engine/tests/fixtures/dendritic")
				.join(file);
			self.write(
				&format!("config/{file}"),
				&fs::read_to_string(source).expect("dendritic fixture"),
			);
		}
	}

	pub fn run(&self, args: &[&str]) -> Output {
		self.run_in(&[], args)
	}

	/// Runs the executable as the last arguments of the command `outer`.
	pub fn run_in(&self, outer: &[&str], args: &[&str]) -> Output {
		let executable = env!("CARGO_BIN_EXE_noxios-settings");
		let mut command = [outer, &[executable], args].concat().into_iter();
		// Found on the PATH of the test, not on that of the fixture.
		let program = command.next().expect("a program");
		self.isolated(Command::new(on_path(program)))
			.args(command)
			.output()
			.unwrap_or_else(|error| panic!("{program}: {error}"))
	}

	/// Runs a command that must succeed, and returns its standard output.
	pub fn ok(&self, args: &[&str]) -> String {
		let output = self.run(args);
		assert!(
			output.status.success(),
			"{args:?} failed\nstdout: {}\nstderr: {}",
			String::from_utf8_lossy(&output.stdout),
			String::from_utf8_lossy(&output.stderr)
		);
		String::from_utf8(output.stdout).expect("output")
	}

	pub fn json(&self, args: &[&str]) -> Value {
		serde_json::from_str(&self.ok(args)).expect("JSON output")
	}

	/// Runs a command that must exit with 1, and returns everything it said.
	pub fn fails(&self, args: &[&str]) -> String {
		let output = self.run(args);
		let said = format!(
			"{}{}",
			String::from_utf8_lossy(&output.stdout),
			String::from_utf8_lossy(&output.stderr)
		);
		assert_eq!(output.status.code(), Some(1), "{args:?}: {said}");
		said
	}

	/// Runs a command that must exit with 1, and reads its JSON output.
	pub fn json_of_failure(&self, args: &[&str]) -> Value {
		let output = self.run(args);
		assert_eq!(output.status.code(), Some(1), "{args:?}");
		serde_json::from_slice(&output.stdout).expect("JSON output")
	}

	/// Every engine command run so far.
	pub fn commands(&self) -> String {
		fs::read_to_string(self.path("commands.log")).unwrap_or_default()
	}
}

/// Serves `files` by path, without the query, until the test ends.
pub fn serve(files: BTreeMap<String, Vec<u8>>) -> String {
	let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
	let address = listener.local_addr().expect("address");
	std::thread::spawn(move || {
		for stream in listener.incoming() {
			let Ok(mut stream) = stream else { return };
			let mut reader = BufReader::new(stream.try_clone().expect("stream"));
			let mut request = String::new();
			let _ = reader.read_line(&mut request);
			let mut header = String::new();
			while reader.read_line(&mut header).is_ok_and(|read| read > 2) {
				header.clear();
			}
			let mut words = request.split(' ');
			let head = words.next() == Some("HEAD");
			let path = words.next().unwrap_or_default();
			let path = path.split('?').next().unwrap_or_default();
			let (status, body) = files
				.get(path)
				.map_or(("404 Not Found", &[][..]), |body| ("200 OK", &body[..]));
			let _ = write!(
				stream,
				"HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
				body.len()
			);
			if !head {
				let _ = stream.write_all(body);
			}
		}
	});
	format!("http://{address}")
}
