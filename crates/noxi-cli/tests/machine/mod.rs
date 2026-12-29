//! A pretend NixOS machine for tests of the `noxi` executable: a diverted
//! store without substituters, a system profile, a running-system link, a
//! snapshot journal, and an activation program that records what it was
//! asked. Nothing outside the temporary directory is touched.
//!
//! Systems are built for real, in the sandbox, by a static busybox that is
//! copied into the store. They are small directories in the shape of a
//! NixOS toplevel: `bin/switch-to-configuration`, `etc/systemd/system` and
//! `sw`.

// Each test binary uses its own part of this.
#![allow(dead_code)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use noxi_test_support::TempDir;

/// The library every fixture configuration imports. `system` builds a
/// toplevel; `package` a small package whose build prints a line. The tests
/// of Settings use it too.
const LIBRARY: &str = include_str!("lib.nix");

pub struct Machine {
	dir: TempDir,
	/// Extra lines for `NIX_CONFIG`.
	pub config: String,
}

pub struct Run {
	pub code: Option<i32>,
	pub out: String,
	pub err: String,
}

impl Run {
	pub fn json(&self) -> serde_json::Value {
		serde_json::from_str(&self.out)
			.unwrap_or_else(|e| panic!("{e}: {}\n{}", self.out, self.err))
	}

	/// The events of a run with `--events`.
	pub fn events(&self) -> Vec<serde_json::Value> {
		self.err
			.lines()
			.map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}")))
			.collect()
	}

	pub fn success(self) -> Self {
		assert_eq!(self.code, Some(0), "{}\n{}", self.out, self.err);
		self
	}

	pub fn failure(self) -> Self {
		assert_eq!(self.code, Some(1), "{}\n{}", self.out, self.err);
		self
	}
}

fn busybox() -> PathBuf {
	let dir = std::env::var_os("NOXI_TEST_BUSYBOX").map_or_else(
		|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-busybox"),
		PathBuf::from,
	);
	fs::canonicalize(&dir).unwrap_or_else(|e| {
		panic!(
			"{}: {e}; set NOXI_TEST_BUSYBOX to a static busybox in the store",
			dir.display()
		)
	})
}

impl Machine {
	/// A machine whose configuration directory `etc/nixos` is empty apart
	/// from the library, `lib.nix`.
	pub fn new() -> Self {
		let machine = Machine {
			dir: noxi_test_support::tempdir().unwrap(),
			config: String::new(),
		};
		for dir in ["home", "conf", "etc/nixos", "profiles", "tmp"] {
			fs::create_dir_all(machine.path(dir)).unwrap();
		}
		let busybox = busybox();
		let system = format!("{}-linux", std::env::consts::ARCH);
		machine.write(
			"etc/nixos/lib.nix",
			&LIBRARY
				.replace("@busybox@", busybox.to_str().unwrap())
				.replace("@system@", &system),
		);
		let to = machine.store_uri("store");
		let copied = machine
			.command()
			.env("NIX_CONFIG", "extra-experimental-features = nix-command")
			.args(["copy", "--no-check-sigs", "--to", &to])
			.arg(&busybox)
			.output()
			.unwrap();
		assert!(
			copied.status.success(),
			"{}",
			String::from_utf8_lossy(&copied.stderr)
		);
		machine
	}

	pub fn path(&self, name: &str) -> PathBuf {
		self.dir.path().join(name)
	}

	pub fn store_uri(&self, name: &str) -> String {
		format!("local?root={}", self.path(name).display())
	}

	/// Where a store path of the diverted store really is.
	pub fn physical(&self, path: &str) -> PathBuf {
		self.path("store").join(path.trim_start_matches('/'))
	}

	pub fn write(&self, name: &str, text: &str) {
		let path = self.path(name);
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		fs::write(path, text).unwrap();
	}

	pub fn read(&self, name: &str) -> String {
		fs::read_to_string(self.path(name)).unwrap()
	}

	/// The configuration as a flake whose `host` system is `expression`,
	/// with `lib` in scope.
	pub fn flake(&self, expression: &str) {
		self.write(
			"etc/nixos/flake.nix",
			&format!(
				"{{ outputs = {{ self }}: let lib = import ./lib.nix; in {{ nixosConfigurations.host.config.system.build.toplevel = {expression}; }}; }}"
			),
		);
	}

	/// The flake reference of [`Machine::flake`].
	pub fn reference(&self) -> String {
		format!("path:{}#host", self.path("etc/nixos").display())
	}

	/// `noxi` with everything it reads and writes in this machine.
	pub fn command(&self) -> Command {
		// Another one shows what a test finds in an earlier noxi.
		let program = std::env::var_os("NOXI_TEST_BIN");
		let mut command =
			Command::new(program.unwrap_or_else(|| env!("CARGO_BIN_EXE_noxi").into()));
		command
			.current_dir(self.path("tmp"))
			.env_clear()
			.env("PATH", std::env::var_os("PATH").unwrap_or_default())
			.env("HOME", self.path("home"))
			.env("TMPDIR", self.path("tmp"))
			.env("XDG_CACHE_HOME", self.path("cache"))
			.env("XDG_STATE_HOME", self.path("state"))
			.env("NIX_CONF_DIR", self.path("conf"))
			.env("NIX_USER_CONF_FILES", "")
			.env("GIT_CONFIG_GLOBAL", "/dev/null")
			.env("GIT_CONFIG_NOSYSTEM", "1")
			.env("NOXI_SYSTEM_PROFILE", self.path("profiles/system"))
			.env("NOXI_CURRENT_SYSTEM", self.path("current-system"))
			.env("NOXI_SNAPSHOT_DIR", self.path("snapshots"))
			.env(
				"NIX_CONFIG",
				format!(
					"store = {}\nsubstituters =\nflake-registry =\nwarn-dirty = false\nbuild-users-group =\nsandbox = true\nsandbox-fallback = false\nsandbox-paths =\n{}",
					self.store_uri("store"),
					self.config
				),
			);
		command
	}

	pub fn run(&self, args: &[&str]) -> Run {
		self.finish(self.command().args(args))
	}

	/// Run a command, such as one from [`Machine::command`] with more
	/// environment.
	pub fn finish(&self, command: &mut Command) -> Run {
		let Output {
			status,
			stdout,
			stderr,
		} = command.output().unwrap();
		Run {
			code: status.code(),
			out: String::from_utf8(stdout).unwrap(),
			err: String::from_utf8(stderr).unwrap(),
		}
	}

	/// `command` under strace with `options`, such as an error that a system
	/// call gives. Only noxi is traced, and not what it starts. The calls are
	/// in `trace` afterwards.
	pub fn traced(&self, command: &Command, options: &[&str]) -> Command {
		let mut traced = Command::new("strace");
		traced
			.env_clear()
			.args(["-qq", "-e", "signal=none", "-o"])
			.arg(self.path("trace"))
			.args(options)
			.arg(command.get_program())
			.args(command.get_args());
		for (name, value) in command.get_envs() {
			if let Some(value) = value {
				traced.env(name, value);
			}
		}
		if let Some(dir) = command.get_current_dir() {
			traced.current_dir(dir);
		}
		traced
	}

	/// The machine was started with the system `closure`, which nothing told
	/// noxi.
	pub fn started_with(&self, closure: &str) {
		let link = self.path("current-system");
		let _ = fs::remove_file(&link);
		symlink(closure, link).unwrap();
	}

	/// A stand-in for `journalctl` with these systems, oldest first, each as
	/// the message of its entry. They are of the present boot, and later than
	/// all that was done.
	pub fn journal(&self, messages: &[String]) -> PathBuf {
		let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
		let later = 4_000_000_000_000_000u64;
		let entries: String = messages
			.iter()
			.enumerate()
			.map(|(at, message)| {
				format!(
					"{}\n",
					serde_json::json!({
						"MESSAGE": message,
						"_BOOT_ID": boot.trim().replace('-', ""),
						"__REALTIME_TIMESTAMP": (later + at as u64).to_string(),
					})
				)
			})
			.collect();
		self.write("journal", &entries);
		let program = self.path("journalctl");
		fs::write(
			&program,
			format!(
				"#!/bin/sh\ncase \" $* \" in *\" --until\"*) echo '{{}}' ;; *) cat '{}' ;; esac\n",
				self.path("journal").display()
			),
		)
		.unwrap();
		fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
		program
	}

	/// Build the configuration and make it the running system, at
	/// generation 1 of the profile. Returns its store path.
	pub fn boot(&self) -> String {
		let link = self.path("tmp/boot");
		let run = self
			.run(&[
				"system",
				"build",
				"--flake",
				&self.reference(),
				"--json",
				"--out-link",
				link.to_str().unwrap(),
			])
			.success();
		let closure = run.json()["closure"].as_str().unwrap().to_owned();
		self.set_running(&closure);
		closure
	}

	/// Point the running system and generation 1 at `closure`.
	pub fn set_running(&self, closure: &str) {
		for (target, link) in [
			(closure, "current-system"),
			(closure, "profiles/system-1-link"),
			("system-1-link", "profiles/system"),
		] {
			let _ = fs::remove_file(self.path(link));
			symlink(target, self.path(link)).unwrap();
		}
	}

	/// A stand-in for `systemctl` on a machine where `units` are active.
	pub fn systemctl(&self, units: &[&str]) -> PathBuf {
		let program = self.path("systemctl");
		let mut text = "#!/bin/sh\ncat <<'END'\n".to_owned();
		for unit in units {
			text.push_str(&format!(
				"Id={unit}\nFollowing=\nActiveState=active\nFragmentPath=/etc/systemd/system/{unit}\n\n"
			));
		}
		text.push_str("END\n");
		fs::write(&program, text).unwrap();
		fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
		program
	}

	/// The stand-in for `systemctl` in `systemctl.sh`, which describes the
	/// files in `units` that change what a unit does. All of `units` are
	/// active.
	pub fn service_manager(&self, units: &[&str]) -> PathBuf {
		const PROGRAM: &str = include_str!("systemctl.sh");
		fs::create_dir_all(self.path("units")).unwrap();
		self.write("units/counter", "100\n");
		for (at, unit) in units.iter().enumerate() {
			self.write(&format!("units/{unit}"), &format!("active {}\n", at + 1));
		}
		let program = self.path("systemctl");
		let text = PROGRAM.replace("@units@", self.path("units").to_str().unwrap());
		fs::write(&program, text).unwrap();
		fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
		program
	}

	/// The state of a unit of [`Machine::service_manager`].
	pub fn unit_state(&self, unit: &str) -> String {
		let text = self.read(&format!("units/{unit}"));
		text.split(' ').next().unwrap().trim().to_owned()
	}

	/// Build the configuration, and return the store path of the system.
	pub fn build(&self, expression: &str) -> String {
		self.flake(expression);
		let reference = self.reference();
		let run = self
			.run(&[
				"system",
				"build",
				"--flake",
				&reference,
				"--json",
				"--no-snapshot",
			])
			.success();
		run.json()["closure"].as_str().unwrap().to_owned()
	}

	/// The names in a directory of the machine.
	pub fn list(&self, name: &str) -> Vec<String> {
		let mut names: Vec<String> = fs::read_dir(self.path(name))
			.into_iter()
			.flatten()
			.map(|entry| entry.unwrap().file_name().into_string().unwrap())
			.collect();
		names.sort();
		names
	}

	/// An activation program that appends its action to `activation.log`,
	/// runs `body`, and for `switch` and `test` moves the running-system
	/// link to `closure`, as the real program does.
	pub fn activation(&self, closure: &str, body: &str) -> PathBuf {
		let program = self.path("switch-to-configuration");
		fs::write(
			&program,
			format!(
				"#!/bin/sh\necho \"$1\" >> '{log}'\ncase \"$1\" in switch|test) ln -sfn '{closure}' '{current}' ;; esac\n{body}\n",
				log = self.path("activation.log").display(),
				current = self.path("current-system").display(),
			),
		)
		.unwrap();
		fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
		program
	}
}
