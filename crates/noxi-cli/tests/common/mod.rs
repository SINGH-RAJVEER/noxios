//! An isolated `local?root=` store with the static test busybox in it, for
//! tests that run the real `noxi`.
#![allow(dead_code)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub struct Fixture {
	dir: noxi_test_support::TempDir,
	pub busybox: String,
}

pub fn text(bytes: &[u8]) -> String {
	String::from_utf8_lossy(bytes).into_owned()
}

/// The standard output of a command that has to succeed, without its last newline.
#[track_caller]
pub fn ok(output: Output) -> String {
	assert!(
		output.status.success(),
		"{}\nstdout:\n{}\nstderr:\n{}",
		output.status,
		text(&output.stdout),
		text(&output.stderr)
	);
	text(&output.stdout).trim_end().to_owned()
}

/// The standard error of a command that has to fail.
#[track_caller]
pub fn fails(output: Output) -> String {
	assert!(
		!output.status.success(),
		"unexpected success\nstdout:\n{}\nstderr:\n{}",
		text(&output.stdout),
		text(&output.stderr)
	);
	text(&output.stderr)
}

impl Fixture {
	pub fn new() -> Self {
		let dir = noxi_test_support::tempdir().unwrap();
		for sub in ["home", "conf", "project", "root"] {
			fs::create_dir(dir.path().join(sub)).unwrap();
		}
		let busybox = std::env::var_os("NOXI_TEST_BUSYBOX")
			.expect("set NOXI_TEST_BUSYBOX to a static busybox in the Nix store");
		let busybox = fs::canonicalize(busybox)
			.unwrap()
			.to_string_lossy()
			.into_owned();
		let fixture = Self { dir, busybox };
		ok(Command::new(env!("CARGO_BIN_EXE_noxi"))
			.env_clear()
			.env("HOME", fixture.path("home"))
			.env("NIX_CONF_DIR", fixture.path("conf"))
			.args(["copy", "--no-check-sigs", "--to", &fixture.store()])
			.arg(&fixture.busybox)
			.output()
			.unwrap());
		fixture
	}

	pub fn path(&self, name: &str) -> PathBuf {
		self.dir.path().join(name)
	}

	pub fn store(&self) -> String {
		format!("local?root={}", self.path("root").display())
	}

	/// Where the store path `path` is on disk.
	pub fn real(&self, path: &str) -> PathBuf {
		self.path("root").join(path.trim_start_matches('/'))
	}

	/// `program` on the fixture's store, run in its project directory.
	pub fn command(&self, program: &Path) -> Command {
		let mut command = Command::new(program);
		command
			.env_clear()
			.env("HOME", self.path("home"))
			.env("NIX_CONF_DIR", self.path("conf"))
			.env("NIX_REMOTE", self.store())
			.env(
				"NIX_CONFIG",
				"experimental-features = nix-command flakes\nbuild-users-group =\nsubstituters =\nsandbox = true\nsandbox-fallback = false\nsandbox-paths =\ncores = 1\n",
			)
			// The fetchers run the `git` of the development shell.
			.env(
				"PATH",
				format!(
					"/run/current-system/sw/bin:/usr/bin:/bin:{}",
					std::env::var("PATH").unwrap_or_default()
				),
			)
			.current_dir(self.path("project"));
		command
	}

	pub fn noxi(&self, args: &[&str]) -> Output {
		self.command(Path::new(env!("CARGO_BIN_EXE_noxi")))
			.args(args)
			.output()
			.unwrap()
	}

	/// A Nix expression for a derivation whose busybox shell runs `script`,
	/// with more attributes in `rest`. `bb` is the busybox.
	pub fn derivation(&self, name: &str, script: &str, rest: &str) -> String {
		format!(
			"(let bb = builtins.storePath {}; in derivation ({{ name = \"{name}\"; system = \"x86_64-linux\"; builder = \"${{bb}}/bin/sh\"; PATH = \"${{bb}}/bin\"; args = [ \"-c\" ''{script}'' ]; }} // {{ {rest} }}))",
			self.busybox
		)
	}

	/// Build `expr` and return its output path.
	#[track_caller]
	pub fn build(&self, expr: &str, more: &[&str]) -> String {
		let mut args = vec!["build", "--impure", "--print-out-paths", "--expr", expr];
		args.extend(if more.is_empty() {
			&["--no-link"][..]
		} else {
			more
		});
		ok(self.noxi(&args))
	}

	/// Serve the files of the fixture's directory over HTTP and return the URL.
	pub fn serve(&self) -> String {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let url = format!("http://{}", listener.local_addr().unwrap());
		let directory = self.path("");
		std::thread::spawn(move || {
			for stream in listener.incoming() {
				let mut stream = stream.unwrap();
				let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
				let Some(Ok(request)) = lines.next() else {
					continue;
				};
				while lines
					.next()
					.is_some_and(|line| line.is_ok_and(|line| !line.is_empty()))
				{}
				let path = request.split([' ', '?']).nth(1).unwrap();
				let path = path.trim_start_matches('/');
				let (status, body) = match fs::read(directory.join(path)) {
					Ok(body) => ("200 OK", body),
					Err(_) => ("404 Not Found", Vec::new()),
				};
				let _ = write!(
					stream,
					"HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
					body.len()
				);
				let _ = stream.write_all(&body);
			}
		});
		url
	}
}
