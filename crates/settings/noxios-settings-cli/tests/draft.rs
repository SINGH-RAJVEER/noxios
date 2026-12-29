//! Changing a configuration with the real `noxi` behind Settings: a change
//! is built in a staged copy, reported, and saved only once it is built.
//! The systems are small, and `sudo` and the activation are stand-ins, so
//! nothing outside a temporary directory is touched.
//!
//! `NOXI_TEST_ENGINE_DIR` names the directory with `noxi` and `nix`; the
//! default is the debug build of this checkout.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use noxios_settings_config::Target;
use noxios_settings_core::draft::Side;
use noxios_settings_core::failure::Remedy;
use noxios_settings_core::progress::{StepKind, StepState};
use noxios_settings_core::{BuildEnded, Engine, Enqueued, Op, Session};
use noxios_settings_engine::preflight::LockedNixpkgs;

const LIBRARY: &str = include_str!("../../../../crates/noxi-cli/tests/machine/lib.nix");

/// The packages of a system: a module in miniature. Without `hello`, a
/// package that does not build is needed.
const SYSTEM: &str = "module: let lib = import ./lib.nix; pkgs = { hello = lib.package \"hello-1.0\" { }; jq = lib.package \"jq-1.8\" { }; }; names = (import module { inherit pkgs; }).environment.systemPackages; in lib.system { packages = names ++ (if builtins.elem pkgs.hello names then [ ] else [ (lib.broken \"crash-2.0\") ]); }\n";

const CONFIGURATION: &str =
	"{ pkgs, ... }:\n{\n\tenvironment.systemPackages = with pkgs; [\n\t\thello\n\t\tjq\n\t];\n}\n";

/// How to get the engine the tests need.
const BUILD: &str = "run `cargo build -p noxi --bin noxi -p noxi-commands --bin nix` in the checkout, or set NOXI_TEST_ENGINE_DIR to a directory with both";

struct Machine {
	dir: tempfile::TempDir,
	engine: PathBuf,
}

struct Run {
	code: Option<i32>,
	text: String,
}

fn checkout() -> PathBuf {
	Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn from_env(name: &str, default: &str) -> PathBuf {
	let path = std::env::var_os(name).map_or_else(|| checkout().join(default), PathBuf::from);
	fs::canonicalize(&path)
		.unwrap_or_else(|error| panic!("{}: {error}; set {name}", path.display()))
}

/// How Git's own tests have it take every repository for someone else's.
const FOREIGN: [(&str, &str); 1] = [("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")];

impl Machine {
	/// A machine with the library and `configuration.nix`.
	fn new() -> Self {
		let engine = from_env("NOXI_TEST_ENGINE_DIR", "target/debug");
		for name in ["noxi", "nix"] {
			assert!(
				engine.join(name).is_file(),
				"{}/{name} is missing; {BUILD}",
				engine.display()
			);
		}
		let machine = Machine {
			dir: tempfile::tempdir().unwrap(),
			engine,
		};
		for dir in ["home", "conf", "profiles", "tmp", "bin"] {
			fs::create_dir_all(machine.path(dir)).unwrap();
		}
		// An older build would make Settings edit in place, and every test
		// here would then test that instead.
		let candidates = machine
			.isolated(machine.engine.join("noxi"))
			.args(["system", "candidate", "list", "--json"])
			.output()
			.unwrap();
		assert!(
			candidates.status.success(),
			"{} has no `system candidate`; {BUILD}\n{}",
			machine.engine.join("noxi").display(),
			String::from_utf8_lossy(&candidates.stderr)
		);
		let busybox = from_env("NOXI_TEST_BUSYBOX", "target/test-busybox");
		machine.write(
			"etc/nixos/lib.nix",
			&LIBRARY
				.replace("@busybox@", busybox.to_str().unwrap())
				.replace("@system@", &format!("{}-linux", std::env::consts::ARCH)),
		);
		machine.write("etc/nixos/system.nix", SYSTEM);
		machine.write("etc/nixos/configuration.nix", CONFIGURATION);
		let copied = machine
			.isolated(machine.engine.join("noxi"))
			.env("NIX_CONFIG", "extra-experimental-features = nix-command")
			.args(["copy", "--no-check-sigs", "--to"])
			.arg(machine.store())
			.arg(&busybox)
			.output()
			.unwrap();
		assert!(
			copied.status.success(),
			"{}",
			String::from_utf8_lossy(&copied.stderr)
		);
		machine.sudo("");
		// Moves the running system as `switch-to-configuration` does.
		machine.program(
			"activate",
			&format!(
				"echo \"$1\" >> '{log}'\ncd '{root}'\ncase \"$1\" in switch|test) ln -sfn \"$(readlink \"profiles/$(readlink profiles/system)\")\" current-system ;; esac",
				log = machine.path("activation.log").display(),
				root = machine.dir.path().display(),
			),
		);
		machine
	}

	/// The same as a flake in a Git repository.
	fn flake() -> Self {
		let machine = Self::new();
		machine.write(
			"etc/nixos/flake.nix",
			"{ outputs = { self }: { nixosConfigurations.host.config.system.build.toplevel = import ./system.nix ./configuration.nix; }; }\n",
		);
		machine.git(&["init", "--quiet"]);
		machine.git(&["add", "--all"]);
		machine.git(&["commit", "--quiet", "--message", "first"]);
		machine
	}

	fn path(&self, name: &str) -> PathBuf {
		self.dir.path().join(name)
	}

	fn store(&self) -> String {
		format!("local?root={}", self.path("store").display())
	}

	fn write(&self, name: &str, text: &str) {
		let path = self.path(name);
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		fs::write(path, text).unwrap();
	}

	fn read(&self, name: &str) -> String {
		fs::read_to_string(self.path(name)).unwrap_or_default()
	}

	fn program(&self, name: &str, body: &str) {
		let path = self.path("bin").join(name);
		fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
		fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
	}

	/// Runs noxi as root would: with a home and channels of its own, after
	/// `first`, and with an activation that is only noted down.
	fn sudo(&self, first: &str) {
		self.program(
			"sudo",
			&format!(
				"echo \"$*\" >> '{}'\n{first}\nunset NIX_PATH\nexport HOME='{}'\nshift\nexec '{}' \"$@\"",
				self.path("sudo.log").display(),
				self.path("root").display(),
				self.engine.join("noxi").display()
			),
		);
	}

	fn git(&self, args: &[&str]) -> String {
		let output = self
			.isolated("git")
			.current_dir(self.path("etc/nixos"))
			.args(["-c", "user.name=Test", "-c", "user.email=test@localhost"])
			.args(args)
			.output()
			.unwrap();
		assert!(output.status.success(), "{args:?}: {output:?}");
		String::from_utf8(output.stdout).unwrap()
	}

	/// A program that reads and writes only this machine.
	fn isolated(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
		let mut command = Command::new(program);
		command
			.current_dir(self.path("tmp"))
			.env_clear()
			.env("PATH", std::env::var_os("PATH").unwrap_or_default())
			.env("HOME", self.path("home"))
			.env("USER", "test")
			.env("TMPDIR", self.path("tmp"))
			.env("XDG_CACHE_HOME", self.path("cache"))
			.env("XDG_CONFIG_HOME", self.path("config"))
			.env("XDG_STATE_HOME", self.path("state"))
			.env("GIT_CONFIG_GLOBAL", "/dev/null")
			.env("GIT_CONFIG_NOSYSTEM", "1")
			.env("NIX_CONF_DIR", self.path("conf"))
			.env("NIX_USER_CONF_FILES", "")
			.env(
				"NIX_PATH",
				format!(
					"nixos-config={}",
					self.path("etc/nixos/configuration.nix").display()
				),
			)
			.env(
				"NIX_CONFIG",
				format!(
					"store = {}\nextra-experimental-features = nix-command flakes\nsubstituters =\nflake-registry =\nwarn-dirty = false\nbuild-users-group =\nsandbox = true\nsandbox-fallback = false\nsandbox-paths =\n",
					self.store()
				),
			)
			.env("NOXI_SYSTEM_PROFILE", self.path("profiles/system"))
			.env("NOXI_CURRENT_SYSTEM", self.path("current-system"))
			.env("NOXI_SNAPSHOT_DIR", self.path("snapshots"))
			.env("NOXI_ACTIVATION_PROGRAM", self.path("bin/activate"))
			.env("NOXIOS_SETTINGS_CONFIG_DIR", self.path("etc/nixos"))
			.env("NOXIOS_SETTINGS_ENGINE_DIR", &self.engine)
			.env("NOXIOS_SETTINGS_HOST", "host")
			.env("NOXIOS_SETTINGS_SUDO", self.path("bin/sudo"));
		command
	}

	fn settings(&self, args: &[&str]) -> Run {
		self.settings_with(&[], args)
	}

	fn settings_with(&self, variables: &[(&str, &str)], args: &[&str]) -> Run {
		let output = self
			.isolated(env!("CARGO_BIN_EXE_noxios-settings"))
			.envs(variables.iter().copied())
			.args(args)
			.output()
			.unwrap();
		Run {
			code: output.status.code(),
			text: format!(
				"{}{}",
				String::from_utf8_lossy(&output.stdout),
				String::from_utf8_lossy(&output.stderr)
			),
		}
	}

	/// The candidates that are left.
	fn candidates(&self) -> usize {
		fs::read_dir(self.path("state/noxi/candidates"))
			.into_iter()
			.flatten()
			.filter(|entry| {
				entry
					.as_ref()
					.unwrap()
					.path()
					.join("candidate.json")
					.exists()
			})
			.count()
	}
}

impl Run {
	#[track_caller]
	fn code(self, code: i32) -> Self {
		assert_eq!(self.code, Some(code), "{}", self.text);
		self
	}

	#[track_caller]
	fn says(self, text: &str) -> Self {
		assert!(
			self.text.contains(text),
			"missing {text:?} in\n{}",
			self.text
		);
		self
	}
}

#[test]
fn a_change_is_saved_only_once_it_is_built() {
	let machine = Machine::flake();

	// Without hello the system does not build: nothing changes, the edited
	// copy stays for another attempt, and it can be dropped.
	machine
		.settings(&["-t", "nixos", "remove", "hello", "--yes"])
		.code(3)
		.says("crash-2.0")
		.says("The change was not applied: ")
		.says("Your configuration was not changed.");
	assert_eq!(machine.read("etc/nixos/configuration.nix"), CONFIGURATION);
	assert_eq!(machine.git(&["status", "--porcelain"]), "");
	assert_eq!(machine.read("activation.log"), "");
	assert_eq!(machine.candidates(), 1);
	machine
		.settings(&["-t", "nixos", "apply", "--yes"])
		.code(3)
		.says("Continuing with the edited copy")
		.says("crash-2.0");
	machine
		.settings(&["-t", "nixos", "resume", "--discard"])
		.code(0)
		.says("Dropped the edited copy");
	assert_eq!(machine.candidates(), 0);

	// A preview reports and changes nothing.
	machine
		.settings(&["-t", "nixos", "remove", "jq", "--preview"])
		.code(0)
		.says("What this changes:")
		.says("Work: ")
		.says("nothing was saved or activated");
	assert_eq!(machine.read("etc/nixos/configuration.nix"), CONFIGURATION);
	assert_eq!(machine.candidates(), 0);

	let run = machine
		.settings(&["-t", "nixos", "remove", "jq", "--yes"])
		.code(0)
		.says("What this changes:")
		.says("Saved ")
		.says("Done.");
	let saved = machine.read("etc/nixos/configuration.nix");
	assert!(!saved.contains("jq") && saved.contains("hello"), "{saved}");
	assert_eq!(
		machine.git(&["status", "--porcelain"]),
		" M configuration.nix\n"
	);
	assert_eq!(machine.read("activation.log"), "switch\n", "{}", run.text);
	// What was built is activated, by the noxi that verified it.
	let sudo = machine.read("sudo.log");
	assert!(
		sudo.starts_with(&format!(
			"{} system switch --flake path:",
			machine.engine.join("noxi").display()
		)) && sudo.contains("--store-path /nix/store/")
			&& sudo.contains("--expect-derivation /nix/store/"),
		"{sudo}"
	);
	assert_eq!(machine.candidates(), 0);
	assert_eq!(
		fs::read_link(machine.path("profiles/system")).unwrap(),
		Path::new("system-1-link")
	);
}

#[test]
fn a_file_changed_on_both_sides_is_settled_without_dropping_the_copy() {
	let machine = Machine::flake();
	machine
		.settings(&["-t", "nixos", "remove", "hello", "--yes"])
		.code(3)
		.says("crash-2.0");
	machine.write(
		"etc/nixos/configuration.nix",
		&format!("{CONFIGURATION}# first note\n"),
	);

	// A choice for files that nothing named yet names them first.
	let first = machine
		.settings(&["-t", "nixos", "resume", "--keep-staged"])
		.code(1)
		.says("no choice was made for them yet: configuration.nix");
	assert!(!first.text.contains("changed again"), "{}", first.text);

	// Fixing the files by hand cannot help, so the advice is to take a side.
	machine
		.settings(&["-t", "nixos", "apply", "--yes"])
		.code(3)
		.says("both the edited copy and your configuration changed: configuration.nix")
		.says("resume --keep-original: Your files stay as they are.")
		.says("resume --keep-staged: The copy's version replaces your files");
	machine
		.settings(&["-t", "nixos", "resume", "--recovery"])
		.code(0)
		.says("1  Keep your version of configuration.nix and rebuild")
		.says("2  Use the edited copy's version of configuration.nix and rebuild");

	// What was not seen yet is not given up.
	let unseen = format!("{CONFIGURATION}# first note\n# unseen\n");
	machine.write("etc/nixos/configuration.nix", &unseen);
	machine
		.settings(&["-t", "nixos", "resume", "--keep-staged"])
		.code(1)
		.says("changed again and still need a choice: configuration.nix");
	let settled = machine
		.settings(&["-t", "nixos", "resume", "--keep-staged"])
		.code(0)
		.says(
			"Kept the edited copy's version of the files that both sides changed: configuration.nix.",
		);
	let (_, kept) = settled
		.text
		.split_once("configuration.nix is kept in ")
		.unwrap();
	assert_eq!(
		fs::read_to_string(kept.lines().next().unwrap()).unwrap(),
		unseen
	);
	machine
		.settings(&["-t", "nixos", "apply", "--yes"])
		.code(3)
		.says("crash-2.0")
		.says("Fix the error");
	assert_eq!(machine.candidates(), 1);

	let edited = format!("{CONFIGURATION}# first note\n# second note\n");
	machine.write("etc/nixos/configuration.nix", &edited);
	machine
		.settings(&["-t", "nixos", "apply", "--yes"])
		.code(3)
		.says("configuration.nix");
	machine
		.settings(&["-t", "nixos", "resume", "--keep-original"])
		.code(0)
		.says("Took your configuration's version");
	machine
		.settings(&["-t", "nixos", "apply", "--yes"])
		.code(0)
		.says("Done.");
	assert_eq!(machine.read("etc/nixos/configuration.nix"), edited);
	assert_eq!(machine.read("activation.log"), "switch\n");
	assert_eq!(machine.candidates(), 0);

	// The recovery action says where the other version is as well.
	machine
		.settings(&["-t", "nixos", "remove", "hello", "--yes"])
		.code(3);
	machine.write(
		"etc/nixos/configuration.nix",
		&format!("{edited}# third note\n"),
	);
	machine
		.settings(&["-t", "nixos", "apply", "--yes"])
		.code(3)
		.says("configuration.nix");
	let recovered = machine
		.settings(&["-t", "nixos", "resume", "--recovery", "1", "--yes"])
		.code(0);
	let (_, kept) = recovered
		.text
		.split_once("configuration.nix is kept in ")
		.unwrap();
	let kept = fs::read_to_string(kept.lines().next().unwrap()).unwrap();
	assert!(!kept.contains("hello"), "{kept}");
}

#[test]
fn a_noxi_without_candidates_has_the_configuration_edited_in_place() {
	let mut machine = Machine::flake();
	// A noxi from before `system candidate`, with the same nix.
	let (real, old) = (machine.engine.clone(), machine.path("old-engine"));
	fs::create_dir_all(&old).unwrap();
	std::os::unix::fs::symlink(real.join("nix"), old.join("nix")).unwrap();
	fs::write(
		old.join("noxi"),
		format!(
			"#!/bin/sh\ncase \"$1 $2\" in 'system candidate') echo \"error: unknown system command 'candidate'\" >&2; exit 2 ;; esac\nexec '{}' \"$@\"\n",
			real.join("noxi").display()
		),
	)
	.unwrap();
	fs::set_permissions(old.join("noxi"), fs::Permissions::from_mode(0o755)).unwrap();
	machine.engine = old;

	machine
		.settings(&["-t", "nixos", "remove", "jq", "--yes"])
		.code(0)
		.says("cannot stage a copy of the configuration, so the configuration is edited in place.");
	assert!(!machine.read("etc/nixos/configuration.nix").contains("jq"));
	assert_eq!(machine.read("activation.log"), "switch\n");
	assert_eq!(machine.candidates(), 0);
}

#[test]
fn a_configuration_that_is_not_a_flake_is_changed_the_same_way() {
	let machine = Machine::new();
	let system = machine.path("etc/nixos/system.nix");
	// A channel of the user, which root does not have.
	machine.write(
		"home/.nix-defexpr/channels/nixpkgs/nixos/default.nix",
		&format!(
			"{{ config.system.build.toplevel = import {} <nixos-config>; }}",
			system.display()
		),
	);
	machine
		.settings(&["-t", "nixos", "remove", "hello", "--yes"])
		.code(3)
		.says("Your configuration was not changed.");
	assert_eq!(machine.read("etc/nixos/configuration.nix"), CONFIGURATION);
	machine
		.settings(&["-t", "nixos", "resume", "--discard"])
		.code(0);
	machine
		.settings(&["-t", "nixos", "remove", "jq", "--yes"])
		.code(0);
	assert!(!machine.read("etc/nixos/configuration.nix").contains("jq"));
	assert_eq!(machine.read("activation.log"), "switch\n");
}

#[test]
fn an_update_that_breaks_the_system_leaves_the_lock_file() {
	let machine = Machine::new();
	machine.write("dep/flake.nix", "{ outputs = _: { broken = false; }; }\n");
	machine.write(
		"etc/nixos/flake.nix",
		&format!(
			"{{ inputs.dep.url = \"path:{}\"; outputs = {{ self, dep }}: {{ nixosConfigurations.host.config.system.build.toplevel = if dep.broken then throw \"dep is broken\" else import ./system.nix ./configuration.nix; }}; }}\n",
			machine.path("dep").display()
		),
	);
	machine.settings(&["-t", "nixos", "apply", "--yes"]).code(0);
	let lock = machine.read("etc/nixos/flake.lock");
	assert!(lock.contains("dep"), "{lock}");
	machine.write("dep/flake.nix", "{ outputs = _: { broken = true; }; }\n");
	machine
		.settings(&["update", "--yes"])
		.code(3)
		.says("dep is broken")
		.says("Nothing was switched.");
	assert_eq!(machine.read("etc/nixos/flake.lock"), lock);
	machine.settings(&["resume", "--discard"]).code(0);
	machine.write(
		"dep/flake.nix",
		"{ outputs = _: { broken = false; new = 1; }; }\n",
	);
	machine.settings(&["update", "--yes"]).code(0);
	assert_ne!(machine.read("etc/nixos/flake.lock"), lock);
	assert_eq!(machine.read("activation.log"), "switch\nswitch\n");
}

#[test]
fn a_lock_file_that_was_edited_since_the_update_is_left() {
	let mut machine = Machine::new();
	machine.write("dep/flake.nix", "{ outputs = _: { broken = false; }; }\n");
	machine.write(
		"etc/nixos/flake.nix",
		&format!(
			"{{ inputs.dep.url = \"path:{}\"; outputs = {{ self, dep }}: {{ nixosConfigurations.host.config.system.build.toplevel = if dep.broken then throw \"dep is broken\" else import ./system.nix ./configuration.nix; }}; }}\n",
			machine.path("dep").display()
		),
	);
	machine.settings(&["-t", "nixos", "apply", "--yes"]).code(0);
	machine.write("dep/flake.nix", "{ outputs = _: { broken = true; }; }\n");
	// Someone saves the copy's lock file right after the update.
	let copies = machine.path("state/noxi/candidates");
	machine.program(
		"noxi",
		&format!(
			"case \"$3\" in build) for lock in '{}'/*/source/flake.lock; do echo >> \"$lock\"; done ;; esac\nexec '{}' \"$@\"",
			copies.display(),
			machine.engine.join("noxi").display()
		),
	);
	std::os::unix::fs::symlink(machine.engine.join("nix"), machine.path("bin/nix")).unwrap();
	machine.engine = machine.path("bin");
	machine
		.settings(&["update", "--yes"])
		.code(3)
		.says("flake.lock in the copy changed since the update");
	let locks: Vec<String> = fs::read_dir(&copies)
		.unwrap()
		.filter_map(|entry| {
			fs::read_to_string(entry.unwrap().path().join("source/flake.lock")).ok()
		})
		.collect();
	assert_eq!(locks.len(), 1);
	assert!(locks[0].ends_with("\n\n"), "{locks:?}");
}

#[test]
fn an_edit_right_before_the_activation_is_not_activated() {
	let machine = Machine::flake();
	machine.sudo(&format!(
		"sed -i 's/jq-1.8/jq-1.9/' '{}'",
		machine.path("etc/nixos/system.nix").display()
	));
	let run = machine
		.settings(&["-t", "nixos", "apply", "--yes"])
		.code(3)
		.says("nothing was activated, because the saved configuration is not what was built")
		.says("what differs: ")
		.says("jq")
		.says("Your configuration is saved.")
		.says("builds and activates it as it is now");
	assert!(!run.text.contains("Fix the error"), "{}", run.text);
	assert_eq!(machine.read("activation.log"), "");
	machine.settings(&["-t", "nixos", "apply", "--yes"]).code(0);
	assert_eq!(machine.read("activation.log"), "switch\n");
}

#[test]
fn a_save_that_is_killed_is_undone_before_it_is_said_that_nothing_changed() {
	let machine = Machine::flake();
	let found = machine.path("found.nix");
	// The noxi that saves the copy dies at one sync after another.
	fs::create_dir(machine.path("engine")).unwrap();
	std::os::unix::fs::symlink(machine.engine.join("nix"), machine.path("engine/nix")).unwrap();
	let noxi = machine.path("engine/noxi");
	let settings = |nth: usize, args: &[&str]| {
		fs::write(
			&noxi,
			format!(
				"#!/bin/sh\ncase \" $* \" in *\" publish \"*) strace -f -qq -o /dev/null -e trace=fsync -e inject=fsync:signal=KILL:when={nth} '{noxi}' \"$@\" && exit; cp '{live}' '{found}'; kill -KILL $$ ;; esac\nexec '{noxi}' \"$@\"\n",
				noxi = machine.engine.join("noxi").display(),
				live = machine.path("etc/nixos/configuration.nix").display(),
				found = found.display(),
			),
		)
		.unwrap();
		fs::set_permissions(&noxi, fs::Permissions::from_mode(0o755)).unwrap();
		let output = machine
			.isolated(env!("CARGO_BIN_EXE_noxios-settings"))
			.env("NOXIOS_SETTINGS_ENGINE_DIR", machine.path("engine"))
			.args(args)
			.output()
			.unwrap();
		let text = String::from_utf8_lossy(&output.stderr).into_owned();
		(output.status.success(), text)
	};
	let mut saved = 0;
	for nth in 1.. {
		assert!(nth < 40);
		let args: &[&str] = if nth == 1 {
			&["-t", "nixos", "remove", "jq", "--yes"]
		} else {
			&["-t", "nixos", "apply", "--yes"]
		};
		let (done, text) = settings(nth, args);
		let live = machine.read("etc/nixos/configuration.nix");
		if done {
			assert!(!live.contains("jq"), "{text}");
			break;
		}
		if fs::read_to_string(&found).unwrap() != CONFIGURATION {
			saved += 1;
		}
		assert!(text.contains("The change was not applied"), "{nth}: {text}");
		assert!(text.contains("The edited copy is kept"), "{nth}: {text}");
		if text.contains("Your configuration was not changed.") {
			assert_eq!(live, CONFIGURATION, "{nth}: {text}");
		} else {
			// It ended, and died before it could say so.
			assert!(text.contains("has everything"), "{nth}: {text}");
			assert!(!live.contains("jq"), "{nth}: {text}");
			fs::write(machine.path("etc/nixos/configuration.nix"), CONFIGURATION).unwrap();
			settings(1000, &["resume", "--discard"]);
			break;
		}
	}
	assert!(saved > 0, "no kill found the new text saved");
}

/// What a `noxi system candidate` command leaves that is killed after it put
/// a version of `old.nix` aside: the list of what was not named yet.
fn killed_before_it_named(root: &Path) {
	let kept = root.join("state/noxi/candidates/kept/earlier");
	let file = kept.join("1/old.nix");
	fs::create_dir_all(kept.join("1")).unwrap();
	fs::write(&file, "old").unwrap();
	let list = serde_json::json!({
		"root": fs::canonicalize(root.join("etc/nixos")).unwrap(),
		"places": [{ "path": "old.nix", "file": file, "spare": [] }],
	});
	fs::write(kept.join("untold-x.json"), list.to_string()).unwrap();
}

#[test]
fn what_a_killed_command_put_aside_is_named_by_the_next_one() {
	let machine = Machine::flake();
	let run = |args: &[&str], code: i32| {
		killed_before_it_named(machine.dir.path());
		let named = "old.nix is kept in ";
		let run = machine.settings(args).code(code).says(named);
		assert_eq!(run.text.matches(named).count(), 1, "{}", run.text);
	};
	// Copying the configuration, refreshing the copy, and dropping it.
	run(&["-t", "nixos", "remove", "hello", "--yes"], 3);
	run(&["-t", "nixos", "apply", "--yes"], 3);
	run(&["resume", "--discard"], 0);
	let left = fs::read_dir(machine.path("state/noxi/candidates/kept/earlier")).unwrap();
	let left: Vec<_> = left.map(|entry| entry.unwrap().file_name()).collect();
	assert_eq!(left, ["1"]);
}

/// Runs a test again in a process of its own, with the machine's
/// environment.
fn inside(machine: &Machine, name: &str) {
	inside_with(machine, name, &[]);
}

fn inside_with(machine: &Machine, name: &str, variables: &[(&str, &str)]) {
	const CHILD: &str = "NOXIOS_SETTINGS_DRAFT_TEST";
	let output = machine
		.isolated(std::env::current_exe().unwrap())
		.args(["--exact", name, "--nocapture"])
		.env(CHILD, machine.dir.path())
		.envs(variables.iter().copied())
		.output()
		.unwrap();
	let text = format!(
		"{}{}",
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr)
	);
	assert!(
		output.status.success() && text.contains("1 passed"),
		"{text}"
	);
}

/// Waits until the running rebuild ends.
async fn finish(
	session: &mut Session,
	events: &mut tokio::sync::mpsc::UnboundedReceiver<noxios_settings_engine::BuildEvent>,
) -> BuildEnded {
	loop {
		let event = events.recv().await.expect("a verdict");
		if let Some(ended) = session.on_build_event(event) {
			return ended;
		}
	}
}

#[test]
fn a_file_that_is_new_does_not_change_what_was_built() {
	if std::env::var_os("NOXIOS_SETTINGS_DRAFT_TEST").is_none() {
		let name = "a_file_that_is_new_does_not_change_what_was_built";
		// A pin writes a file that Git then cannot be told about.
		let machine = Machine::flake();
		inside_with(&machine, name, &FOREIGN);
		assert_eq!(machine.read("activation.log"), "switch\n");
		let status = machine.git(&["status", "--porcelain"]);
		assert!(status.contains("??"), "{status}");
		let machine = Machine::flake();
		// The system has the path of its own source in it.
		machine.write(
			"etc/nixos/flake.nix",
			"{ outputs = { self }: { nixosConfigurations.host.config.system.build.toplevel = let lib = import ./lib.nix; in lib.system { packages = [ (lib.package \"self-1.0\" { src = \"${self}\"; }) ]; }; }; }\n",
		);
		machine.git(&["commit", "--quiet", "--all", "--message", "self"]);
		inside(&machine, name);
		assert_eq!(machine.read("activation.log"), "switch\n");
		let status = machine.git(&["status", "--porcelain"]);
		assert!(status.contains(" A ") && !status.contains("??"), "{status}");
		return;
	}
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.unwrap()
		.block_on(async {
			let (mut session, mut events) = Session::new(Engine::load().unwrap());
			// Pins are written to a file of their own.
			let set = Op::Pin {
				package: "jq".into(),
				scope: Target::NixosSystem,
				locked: LockedNixpkgs {
					owner: "NixOS".into(),
					repo: "nixpkgs".into(),
					rev: "0".repeat(40),
					nar_hash: "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
				},
			};
			assert!(matches!(session.enqueue(set), Enqueued::Started(_)));
			let ended = finish(&mut session, &mut events).await;
			assert!(
				matches!(ended, BuildEnded::Succeeded { .. }),
				"{ended:?}: {:#?}",
				session.log
			);
			let refused = std::env::var_os(FOREIGN[0].0).is_some();
			let named = session
				.file_notes
				.iter()
				.any(|note| note.contains("could not be added to Git"));
			assert_eq!(named, refused, "{:?}", session.file_notes);
		});
}

/// What the TUI and the GUI drive.
#[test]
fn a_session_keeps_failed_edits_in_the_copy_until_they_are_undone() {
	let Some(root) = std::env::var_os("NOXIOS_SETTINGS_DRAFT_TEST").map(PathBuf::from) else {
		let machine = Machine::flake();
		inside(
			&machine,
			"a_session_keeps_failed_edits_in_the_copy_until_they_are_undone",
		);
		return;
	};
	let live = root.join("etc/nixos/configuration.nix");
	let read = || fs::read_to_string(&live).unwrap();
	let remove = |name: &str| Op::Uninstall {
		name: name.into(),
		scope: Target::NixosSystem,
	};
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.unwrap()
		.block_on(async {
			let (mut session, mut events) = Session::new(Engine::load().unwrap());
			killed_before_it_named(&root);
			assert!(matches!(
				session.enqueue(remove("hello")),
				Enqueued::Started(_)
			));
			let named = |session: &Session, count| {
				let lines = &session.put_aside;
				assert_eq!(lines.len(), count, "{lines:?}");
				assert!(
					lines
						.iter()
						.all(|line| line.starts_with("old.nix is kept in "))
				);
			};
			named(&session, 1);
			let ended = finish(&mut session, &mut events).await;
			named(&session, 1);
			assert!(matches!(ended, BuildEnded::Failed { .. }), "{ended:?}");
			assert_eq!(read(), CONFIGURATION);
			assert_eq!(session.progress.failed_step(), Some(StepKind::Build));
			let failure = session.last_failure.clone().unwrap().failure;
			assert_eq!(failure.kind.culprit(), Some("crash-2.0"));

			// The copy survives a restart, and undoing drops it.
			let (mut session, mut events) = Session::new(Engine::load().unwrap());
			session.restore();
			assert!(!session.engine.is_tracked("hello", Target::NixosSystem));
			let undo = Remedy::Undo {
				scope: Target::NixosSystem,
			};
			assert!(session.remedies().contains(&undo));
			session.apply_remedy(undo).unwrap();
			assert!(session.engine.config.draft.is_none());
			assert!(session.engine.is_tracked("hello", Target::NixosSystem));

			// Someone else edits the same file before the build ends: neither
			// edit is lost, and nothing is overwritten.
			assert!(matches!(
				session.enqueue(remove("jq")),
				Enqueued::Started(_)
			));
			let edited = format!("# edited\n{CONFIGURATION}");
			fs::write(&live, &edited).unwrap();
			let ended = finish(&mut session, &mut events).await;
			let BuildEnded::Failed { error, .. } = ended else {
				panic!("{ended:?}");
			};
			assert!(error.contains("configuration.nix"), "{error}");
			assert_eq!(read(), edited);

			// Either version can be taken, also after a restart.
			let (mut session, mut events) = Session::new(Engine::load().unwrap());
			session.restore();
			let settle = |side| Remedy::Settle {
				scope: Target::NixosSystem,
				files: vec!["configuration.nix".into()],
				side,
			};
			let remedies = session.remedies();
			assert_eq!(remedies[..2], Side::BOTH.map(settle));
			session.apply_remedy(settle(Side::Original)).unwrap();
			assert!(session.engine.is_tracked("jq", Target::NixosSystem));
			let ended = finish(&mut session, &mut events).await;
			assert!(matches!(ended, BuildEnded::Succeeded { .. }), "{ended:?}");
			assert_eq!(read(), edited);
			// The rebuild is over and has cleared its log, but this stays.
			let [note] = session.put_aside.as_slice() else {
				panic!("{:?}", session.put_aside);
			};
			let (_, kept) = note.split_once("configuration.nix is kept in ").unwrap();
			assert!(!fs::read_to_string(kept).unwrap().contains("jq"));

			assert!(matches!(
				session.enqueue(remove("jq")),
				Enqueued::Started(_)
			));
			let edited = format!("# edited again\n{CONFIGURATION}");
			fs::write(&live, &edited).unwrap();
			let ended = finish(&mut session, &mut events).await;
			assert!(matches!(ended, BuildEnded::Failed { .. }), "{ended:?}");
			assert_eq!(read(), edited);
			session
				.apply_remedy(Remedy::Undo {
					scope: Target::NixosSystem,
				})
				.unwrap();
			assert_eq!(read(), edited);

			assert!(matches!(
				session.enqueue(remove("jq")),
				Enqueued::Started(_)
			));
			let ended = finish(&mut session, &mut events).await;
			assert!(
				matches!(ended, BuildEnded::Succeeded { .. }),
				"{ended:?}: {:#?}",
				session.log
			);
			assert!(read().starts_with("# edited again\n") && !read().contains("jq"));
			assert!(session.engine.config.draft.is_none());
			let review = session.progress.step(StepKind::Review).unwrap();
			assert_eq!(review.state, StepState::Succeeded);
			assert!(review.lines.iter().any(|line| line.starts_with("Work: ")));
			let activate = session.progress.step(StepKind::Activate).unwrap();
			assert_eq!(activate.state, StepState::Succeeded);
		});
}

/// `etc/nixos` as a link to where the configuration really is.
fn behind_a_link(machine: &Machine) -> PathBuf {
	let real = machine.path("work/nixos");
	fs::create_dir_all(real.parent().unwrap()).unwrap();
	fs::rename(machine.path("etc/nixos"), &real).unwrap();
	std::os::unix::fs::symlink(&real, machine.path("etc/nixos")).unwrap();
	fs::canonicalize(real).unwrap()
}

#[test]
fn a_flake_behind_a_linked_directory_is_changed_where_it_is() {
	let machine = Machine::flake();
	let real = behind_a_link(&machine);
	let link = machine.path("etc/nixos");
	machine
		.settings(&["-t", "nixos", "remove", "jq", "--yes"])
		.code(0)
		.says(&format!(
			"{} is a link to {}",
			link.display(),
			real.display()
		));
	assert!(link.is_symlink());
	let saved = fs::read_to_string(real.join("configuration.nix")).unwrap();
	assert!(!saved.contains("jq") && saved.contains("hello"), "{saved}");
	let sudo = machine.read("sudo.log");
	assert!(
		sudo.contains(&format!("--flake path:{}#host", real.display())),
		"{sudo}"
	);
	assert_eq!(machine.read("activation.log"), "switch\n");
	assert_eq!(machine.candidates(), 0);
}

#[test]
fn a_repository_of_another_user_does_not_fail_a_saved_change() {
	let machine = Machine::flake();
	machine
		.settings_with(&FOREIGN, &["commit", "--yes"])
		.code(1)
		.says("dubious ownership");
	machine
		.settings_with(&FOREIGN, &["-t", "nixos", "remove", "jq", "--yes"])
		.code(0);
	assert!(!machine.read("etc/nixos/configuration.nix").contains("jq"));
	assert_eq!(machine.read("activation.log"), "switch\n");
	assert_eq!(machine.candidates(), 0);
	// The change is still there to be committed by who may do so.
	machine
		.settings(&["commit", "--dry-run"])
		.says("Operations in application order");
}

#[test]
fn what_cannot_be_saved_is_refused_before_it_is_built() {
	let machine = Machine::flake();
	let main = machine.path("etc/nixos/configuration.nix");
	fs::hard_link(&main, machine.path("twin")).unwrap();
	// Building it would fail with `crash`.
	let run = machine
		.settings(&["-t", "nixos", "remove", "hello", "--yes"])
		.code(3)
		.says("another hard link")
		.says("nothing was built");
	assert!(!run.text.contains("crash"), "{}", run.text);
	assert_eq!(machine.read("etc/nixos/configuration.nix"), CONFIGURATION);
	machine
		.settings(&["-t", "nixos", "resume", "--discard"])
		.code(0);
	// Looking at what it would do needs no permission to save it.
	machine
		.settings(&["-t", "nixos", "remove", "jq", "--preview"])
		.code(0)
		.says("What this changes:");
}

#[test]
fn a_lock_file_that_cannot_be_saved_stops_an_update_before_it_begins() {
	if fs::metadata("/proc/self").is_ok_and(|own| std::os::unix::fs::MetadataExt::uid(&own) == 0) {
		return;
	}
	let machine = Machine::new();
	let dep = |text: &str| machine.write("dep/flake.nix", text);
	dep("{ outputs = _: { }; }\n");
	let flake = |more: &str| {
		format!(
			"{{ inputs.dep.url = \"path:{}\"; {more}outputs = {{ self, ... }}: {{ nixosConfigurations.host.config.system.build.toplevel = import ./system.nix ./configuration.nix; }}; }}\n",
			machine.path("dep").display()
		)
	};
	machine.write("etc/nixos/flake.nix", &flake(""));
	machine.settings(&["-t", "nixos", "apply", "--yes"]).code(0);
	let lock = machine.read("etc/nixos/flake.lock");
	let sealed = fs::Permissions::from_mode(0o444);
	fs::set_permissions(machine.path("etc/nixos/flake.lock"), sealed).unwrap();
	dep("{ outputs = _: { new = 1; }; }\n");
	let run = machine
		.settings(&["update", "--yes"])
		.code(3)
		.says("the lock file cannot be saved")
		.says("chmod u+w");
	assert!(!run.text.contains("flake update"), "{}", run.text);
	assert_eq!(machine.read("etc/nixos/flake.lock"), lock);
	machine.settings(&["resume", "--discard"]).code(0);

	// A change that leaves it as it is needs no lock file, and one with a new
	// input does.
	machine
		.settings(&["-t", "nixos", "remove", "jq", "--yes"])
		.code(0);
	let input = format!(
		"inputs.more.url = \"path:{}\"; ",
		machine.path("dep").display()
	);
	machine.write("etc/nixos/flake.nix", &flake(&input));
	machine
		.settings(&["-t", "nixos", "apply", "--yes"])
		.code(3)
		.says("the lock file cannot be saved");
	assert_eq!(machine.read("etc/nixos/flake.lock"), lock);
}

#[test]
fn of_a_repository_around_a_channel_configuration_only_its_own_files_are_copied() {
	let machine = Machine::new();
	let system = machine.path("etc/nixos/system.nix");
	machine.write(
		"home/.nix-defexpr/channels/nixpkgs/nixos/default.nix",
		&format!(
			"{{ config.system.build.toplevel = import {} <nixos-config>; }}",
			system.display()
		),
	);
	// Copying this would fail, as it cannot be read.
	machine.write("etc/private/key", "secret");
	let private = machine.path("etc/private");
	let mode = |mode| fs::set_permissions(&private, fs::Permissions::from_mode(mode)).unwrap();
	mode(0o000);
	fs::create_dir(machine.path("etc/.git")).unwrap();
	let run = machine
		.settings(&["-t", "nixos", "remove", "jq", "--yes"])
		.code(0);
	assert!(!run.text.contains("The copy has"), "{}", run.text);

	// A real repository, and a file of it that the configuration names.
	fs::remove_dir(machine.path("etc/.git")).unwrap();
	machine.git(&["-C", "..", "init", "--quiet"]);
	machine.write("etc/shared.nix", "{ }\n");
	let main = machine.read("etc/nixos/configuration.nix");
	machine.write(
		"etc/nixos/configuration.nix",
		&main.replace("hello\n", "hello\n\t\tjq\n").replacen(
			"{\n",
			"{\n\timports = [ ../shared.nix ];\n",
			1,
		),
	);
	machine
		.settings(&["-t", "nixos", "remove", "jq", "--yes"])
		.code(0)
		.says("The copy has everything in ")
		.says("shared.nix");
	mode(0o755);
	assert!(!machine.read("etc/nixos/configuration.nix").contains("jq"));
}

/// What the desktop and the TUI show about files, after a change that went
/// through a copy.
#[test]
fn a_session_keeps_what_is_to_be_known_about_files() {
	if std::env::var_os("NOXIOS_SETTINGS_DRAFT_TEST").is_none() {
		let machine = Machine::flake();
		behind_a_link(&machine);
		inside(&machine, "a_session_keeps_what_is_to_be_known_about_files");
		return;
	}
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.unwrap()
		.block_on(async {
			let (mut session, mut events) = Session::new(Engine::load().unwrap());
			let remove = |name: &str| Op::Uninstall {
				name: name.into(),
				scope: Target::NixosSystem,
			};
			assert!(matches!(
				session.enqueue(remove("jq")),
				Enqueued::Started(_)
			));
			let ended = finish(&mut session, &mut events).await;
			assert!(matches!(ended, BuildEnded::Succeeded { .. }), "{ended:?}");
			let [note] = session.file_notes.as_slice() else {
				panic!("{:?}", session.file_notes);
			};
			assert!(note.contains(" is a link to "), "{note}");
			assert!(session.put_aside.is_empty());
			session.on_build_event(noxios_settings_engine::build::BuildEvent::Files(vec![
				"a.nix belongs to user 1 now".into(),
			]));
			assert_eq!(session.file_notes.len(), 2);
		});
}
