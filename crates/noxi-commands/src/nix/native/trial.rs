//! What the commands on the inputs of a flake share: the flake and its lock
//! file as they were read, runs of `noxi` on it, a temporary copy to try an
//! edit in, and writing a tried edit back.
use std::cell::{Cell, OnceCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use noxi_flakeref::input::FetchSettings;
use noxi_flakeref::lockfile::{LockFile, ROOT};
use serde_json::{Value, json};

use super::Arguments;
use super::scratch::{self, Ended, Scratch};
use super::{publish, seal};
use crate::cli::Failure;

/// An input path, such as `home-manager/nixpkgs`.
pub(super) type InputPath = Vec<String>;

/// Runs commands of `noxi` in processes of their own, so that nothing an
/// evaluation does, a crash included, ends the report.
pub(super) struct Noxi {
	globals: Vec<String>,
	/// How long each command can take, and how many took longer.
	pub(super) limit: Option<Duration>,
	pub(super) timeouts: Cell<usize>,
	/// Whether evaluations can read anything on this machine, and quote it.
	impure: bool,
	/// For the temporary files of the commands, such as copies of inputs
	/// that a command which is ended leaves behind.
	temporary: OnceCell<Scratch>,
}

pub(super) struct Ran {
	pub(super) ok: bool,
	pub(super) stdout: String,
	pub(super) stderr: String,
	signal: Option<i32>,
	/// Whether its messages can quote anything on this machine.
	impure: bool,
	/// The limit that the command did not end in.
	pub(super) timed_out: Option<Duration>,
}

impl Ran {
	/// The error the command ended with, in one line.
	pub(super) fn error(&self) -> String {
		if let Some(limit) = self.timed_out {
			return format!(
				"it was ended after {} seconds, the time limit",
				limit.as_secs()
			);
		}
		if let Some(signal) = self.signal {
			return format!("the evaluation was ended by signal {signal}");
		}
		if self.impure {
			return "the message is left out, since an impure evaluation can quote anything on this machine; run it by itself to see it".into();
		}
		let mut lines = self.stderr.lines().rev();
		let mut after: Option<&str> = None;
		for line in lines.by_ref() {
			let line = line.trim();
			if let Some(message) = line.strip_prefix("error:") {
				let message = message.trim();
				return match (message.is_empty(), after) {
					(true, Some(next)) => next.to_owned(),
					_ => message.to_owned(),
				};
			}
			if !line.is_empty() {
				after = Some(line);
			}
		}
		after
			.unwrap_or("the command failed without a message")
			.into()
	}

	/// All that the command said about its first error, such as the end of a
	/// build's log, up to a number of lines.
	pub(super) fn errors(&self) -> String {
		const MOST: usize = 25;
		let lines: Vec<&str> = self
			.stderr
			.lines()
			.skip_while(|line| !line.trim_start().starts_with("error:"))
			.map(str::trim_end)
			.filter(|line| !line.is_empty())
			.collect();
		if self.timed_out.is_some() || self.signal.is_some() || self.impure || lines.is_empty() {
			return self.error();
		}
		let mut text = lines[..lines.len().min(MOST)].join("\n");
		if lines.len() > MOST {
			text.push_str(&format!("\n({} more lines)", lines.len() - MOST));
		}
		match text.trim_start().strip_prefix("error:") {
			Some(rest) => rest.trim_start().to_owned(),
			None => text,
		}
	}
}

impl Noxi {
	pub(super) fn new(args: &Arguments) -> Self {
		Self {
			globals: args.globals.clone(),
			limit: None,
			timeouts: Cell::new(0),
			impure: args.parsed.settings.get("pure-eval") == Some("false"),
			temporary: OnceCell::new(),
		}
	}

	/// Run the command `words` with `rest` after the user's global flags.
	pub(super) fn run<S: AsRef<str>>(&self, words: &[&str], rest: &[S]) -> io::Result<Ran> {
		let temporary = match self.temporary.get() {
			Some(temporary) => temporary,
			None => {
				let new = Scratch::new()?;
				self.temporary.get_or_init(|| new)
			}
		};
		let ended = scratch::output(
			Command::new(std::env::current_exe()?)
				.env("TMPDIR", &**temporary)
				.args(words)
				.args(&self.globals)
				.args(rest.iter().map(AsRef::as_ref))
				.stdin(Stdio::null())
				.stdout(Stdio::piped())
				.stderr(Stdio::piped()),
			self.limit,
		)?;
		let Ended::Output(output) = ended else {
			self.timeouts.set(self.timeouts.get() + 1);
			return Ok(Ran {
				ok: false,
				stdout: String::new(),
				stderr: String::new(),
				signal: None,
				impure: self.impure,
				timed_out: self.limit,
			});
		};
		let text = |bytes: &[u8]| {
			String::from_utf8_lossy(&nix_compat::log::filter_ansi_escapes(bytes, true)).into_owned()
		};
		Ok(Ran {
			ok: output.status.success(),
			stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
			stderr: text(&output.stderr),
			signal: output.status.signal(),
			impure: self.impure,
			timed_out: None,
		})
	}

	/// The JSON value of `function` applied to `installable`, or the error.
	pub(super) fn apply(
		&self,
		installable: &str,
		function: &str,
		more: &[String],
	) -> Result<Value, String> {
		let mut args = vec![
			"--json".to_owned(),
			"--no-pretty".into(),
			"--option".into(),
			"eval-cache".into(),
			"false".into(),
			"--no-write-lock-file".into(),
			installable.into(),
			"--apply".into(),
			function.into(),
		];
		args.extend_from_slice(more);
		let ran = self.run(&["eval"], &args).map_err(|e| e.to_string())?;
		if !ran.ok {
			return Err(ran.error());
		}
		serde_json::from_str(&ran.stdout).map_err(|e| format!("reading the evaluation: {e}"))
	}
}

/// A flake in a directory of this machine.
pub(super) struct LocalFlake {
	pub(super) dir: PathBuf,
	/// The reference evaluations use.
	pub(super) reference: String,
	/// The top of the Git work tree, if Git decides which files are seen.
	git: Option<PathBuf>,
	pub(super) source: String,
	pub(super) lock_text: String,
	pub(super) lock: LockFile,
}

fn settings() -> FetchSettings {
	FetchSettings {
		flakes: true,
		..Default::default()
	}
}

fn git_top(dir: &Path) -> Option<PathBuf> {
	dir.ancestors()
		.find(|dir| dir.join(".git").exists())
		.map(Path::to_owned)
}

pub(super) fn parse_lock(text: &str, path: &str) -> Result<LockFile, String> {
	LockFile::parse(&settings(), text, path).map_err(|e| e.to_string())
}

impl LocalFlake {
	pub(super) fn open(args: &Arguments) -> Result<Self, Failure> {
		let given = args.value("flake").unwrap_or(".");
		let (path, forced) = match given.strip_prefix("path:") {
			Some(path) => (path, true),
			None => (given, false),
		};
		if path.contains(['?', '#']) || path.contains("://") || path.contains(':') {
			return Err(Failure::Usage(format!(
				"'{given}' is not a directory: this command edits copies of a local flake, so give --flake a directory"
			)));
		}
		let start = fs::canonicalize(path)
			.map_err(|e| Failure::Error(format!("the flake directory '{path}': {e}")))?;
		let dir = if given == "." {
			start
				.ancestors()
				.find(|dir| dir.join("flake.nix").is_file())
				.unwrap_or(&start)
				.to_owned()
		} else {
			start
		};
		publish::recover(&dir).map_err(Failure::Error)?;
		let source = fs::read_to_string(dir.join("flake.nix")).map_err(|e| {
			Failure::Error(format!(
				"there is no readable flake.nix in '{}': {e}",
				dir.display()
			))
		})?;
		let lock_path = dir.join("flake.lock");
		let lock_text = fs::read_to_string(&lock_path).map_err(|e| {
			Failure::Error(format!(
				"cannot read '{}': {e}; run `noxi flake lock` first",
				lock_path.display()
			))
		})?;
		let lock = parse_lock(&lock_text, &lock_path.to_string_lossy()).map_err(|error| {
			let strings = seal::strings(&lock_text);
			let secrets = seal::Secrets::of_references(strings.iter().map(String::as_str));
			Failure::Error(secrets.message(&error).text().to_owned())
		})?;
		let git = if forced { None } else { git_top(&dir) };
		let display = dir.to_string_lossy().into_owned();
		if display.contains(['?', '#', '%']) {
			return Err(Failure::Error(format!(
				"the directory name '{display}' has a character that flake references give a meaning"
			)));
		}
		Ok(Self {
			reference: if git.is_some() {
				display
			} else {
				format!("path:{display}")
			},
			dir,
			git,
			source,
			lock_text,
			lock,
		})
	}

	/// What messages about the flake can have in them that is not to be shown:
	/// credentials of its URLs or of `url`.
	pub(super) fn secrets(&self, url: Option<&str>) -> seal::Secrets {
		let strings: Vec<String> = [&self.source, &self.lock_text]
			.into_iter()
			.flat_map(|text| seal::strings(text))
			.chain(url.map(str::to_owned))
			.collect();
		seal::Secrets::of_references(strings.iter().map(String::as_str))
	}

	/// The files an evaluation of the flake sees, copied. Links stay links,
	/// as an evaluation sees them, so nothing may be written through one.
	pub(super) fn copy(&self) -> Result<Copy, String> {
		let directory = Scratch::new().map_err(|e| e.to_string())?;
		let root = directory
			.canonicalize()
			.map_err(|e| e.to_string())?
			.join("flake");
		let sub = match &self.git {
			Some(top) => {
				let listed = Command::new("git")
					.arg("-C")
					.arg(top)
					.args(["ls-files", "-z"])
					.stderr(Stdio::piped())
					.output()
					.map_err(|e| format!("running git: {e}"))?;
				if !listed.status.success() {
					return Err(format!(
						"git ls-files: {}",
						String::from_utf8_lossy(&listed.stderr).trim()
					));
				}
				let hold = scratch::hold();
				fs::create_dir(&root).map_err(|e| e.to_string())?;
				drop(hold);
				for name in listed.stdout.split(|byte| *byte == 0) {
					let name = Path::new(std::ffi::OsStr::from_bytes(name));
					let to = root.join(name);
					// A file with a conflict is listed several times.
					if name.as_os_str().is_empty() || to.symlink_metadata().is_ok() {
						continue;
					}
					let fail = |e| format!("copying '{}': {e}", name.display());
					if let Some(parent) = to.parent() {
						let hold = scratch::hold();
						fs::create_dir_all(parent).map_err(fail)?;
						drop(hold);
						if !parent.canonicalize().map_err(fail)?.starts_with(&root) {
							return Err(format!("'{}' is below a link", name.display()));
						}
					}
					copy_entry(&top.join(name), &to, false).map_err(fail)?;
				}
				self.dir
					.strip_prefix(top)
					.unwrap_or(Path::new(""))
					.to_owned()
			}
			None => {
				copy_entry(&self.dir, &root, true)
					.map_err(|e| format!("copying '{}': {e}", self.dir.display()))?;
				PathBuf::new()
			}
		};
		let dir = root.join(&sub);
		if dir.join("flake.nix").symlink_metadata().is_err() {
			return Err("Git does not track flake.nix, so an evaluation does not see it".into());
		}
		let inside = |path: &Path| {
			let real = path
				.canonicalize()
				.map_err(|e| format!("'{}' in the copy: {e}", path.display()))?;
			if real.starts_with(&root) {
				Ok(real)
			} else {
				Err(format!(
					"flake.nix is a link to '{}', which is not one of the files of the flake, and a trial run writes only to its own copy",
					real.display()
				))
			}
		};
		let copy = Copy {
			// What the copy's flake.nix is, if it is a link.
			source: inside(&dir.join("flake.nix"))?,
			dir: inside(&dir)?,
			reference: if sub.as_os_str().is_empty() {
				format!("path:{}", root.display())
			} else {
				format!("path:{}?dir={}", root.display(), sub.display())
			},
			_directory: directory,
		};
		// The lock file is used even while Git does not know it yet.
		copy.write(&self.source, &self.lock_text)?;
		Ok(copy)
	}

	/// Write an edit that was tried back, unless a file changed since it was
	/// read. Both files are replaced, or neither.
	pub(super) fn publish(&self, source: &str, lock: &str) -> Result<(), publish::Failed> {
		publish::publish(
			&self.dir,
			[(&self.source, source), (&self.lock_text, lock)],
			&|_| {},
		)
	}
}

/// Copy a file, a link or a directory. A signal waits for each step, so that
/// nothing is created in a copy that was removed.
fn copy_entry(from: &Path, to: &Path, recursive: bool) -> io::Result<()> {
	let metadata = match fs::symlink_metadata(from) {
		Ok(metadata) => metadata,
		// A tracked file that was deleted is not in the source either.
		Err(e) if !recursive && e.kind() == io::ErrorKind::NotFound => return Ok(()),
		Err(e) => return Err(e),
	};
	let hold = scratch::hold();
	if let Some(parent) = to.parent() {
		fs::create_dir_all(parent)?;
	}
	if metadata.is_symlink() {
		std::os::unix::fs::symlink(fs::read_link(from)?, to)
	} else if metadata.is_dir() {
		fs::create_dir_all(to)?;
		drop(hold);
		// A submodule in a list of tracked files is an empty directory.
		if recursive {
			for entry in fs::read_dir(from)? {
				let name = entry?.file_name();
				let from = from.join(&name);
				// The copy itself can be in there, if TMPDIR is.
				if name != ".git" && name != ".jj" && !scratch::is_temporary(&from) {
					copy_entry(&from, &to.join(&name), true)?;
				}
			}
		}
		Ok(())
	} else if metadata.is_file() {
		fs::copy(from, to).map(|_| ())
	} else {
		Ok(())
	}
}

/// A temporary copy of a flake.
pub(super) struct Copy {
	_directory: Scratch,
	/// Where flake.lock is, and the file that flake.nix is: both are really
	/// in the copy.
	dir: PathBuf,
	source: PathBuf,
	pub(super) reference: String,
}

impl Copy {
	/// Put `source` in the copy's flake.nix and `lock` beside it.
	pub(super) fn write(&self, source: &str, lock: &str) -> Result<(), String> {
		use std::io::Write;
		let fail = |e: io::Error| format!("writing the copy: {e}");
		let _hold = scratch::hold();
		// The lock file can be a link to anywhere, and flake.nix can be
		// read-only. In the copy both are new files.
		for (path, text) in [(&self.source, source), (&self.dir.join("flake.lock"), lock)] {
			match fs::remove_file(path) {
				Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(fail(e)),
				_ => {}
			}
			fs::OpenOptions::new()
				.write(true)
				.create_new(true)
				.open(path)
				.and_then(|mut file| file.write_all(text.as_bytes()))
				.map_err(fail)?;
		}
		Ok(())
	}

	/// Put `source` in the copy's flake.nix and `lock` beside it, let `noxi
	/// flake lock` complete the lock file, and return that.
	pub(super) fn relock(&self, noxi: &Noxi, source: &str, lock: &str) -> Result<String, String> {
		self.write(source, lock)?;
		let ran = noxi
			.run(&["flake", "lock"], &[self.reference.as_str()])
			.map_err(|e| e.to_string())?;
		if !ran.ok {
			return Err(ran.error());
		}
		fs::read_to_string(self.dir.join("flake.lock")).map_err(|e| e.to_string())
	}
}

/// What each input path resolves to, `follows` included.
pub(super) type Graph = BTreeMap<InputPath, String>;

/// How many input paths a graph can have before it is not worth comparing.
const MOST_PATHS: usize = 20_000;

/// The graph that evaluations of `lock` see.
pub(super) fn graph(lock: &LockFile) -> Result<Graph, String> {
	fn visit(
		lock: &LockFile,
		node: usize,
		path: &mut InputPath,
		above: &mut BTreeSet<usize>,
		graph: &mut Graph,
	) -> Result<(), String> {
		if !above.insert(node) {
			return Ok(());
		}
		for name in lock.nodes[node].inputs.keys() {
			path.push(name.clone());
			if graph.len() > MOST_PATHS {
				return Err("the lock file has too many input paths to compare".into());
			}
			let child = lock.find_input(path).map_err(|e| e.to_string())?;
			graph.insert(
				path.clone(),
				child.map_or("nothing".into(), |id| identity(lock, id)),
			);
			if let Some(child) = child.filter(|child| *child != ROOT) {
				visit(lock, child, path, above, graph)?;
			}
			path.pop();
		}
		above.remove(&node);
		Ok(())
	}
	let mut result = Graph::new();
	visit(
		lock,
		ROOT,
		&mut Vec::new(),
		&mut BTreeSet::new(),
		&mut result,
	)?;
	Ok(result)
}

/// The locked source of a node.
fn identity(lock: &LockFile, node: usize) -> String {
	match &lock.nodes[node].locked {
		Some(locked) if locked.is_flake => locked.locked_ref.to_string(),
		Some(locked) => format!("{} (not a flake)", locked.locked_ref),
		None => "the flake itself".into(),
	}
}

/// A function that finds the derivation of an output, or its value. An
/// application is what it runs.
pub(super) const OUTPUT: &str = "v: let
	set = if builtins.isAttrs v then v else { };
	drv = if set.type or null == \"derivation\" then v
		else if set ? activationPackage then v.activationPackage
		else if set ? config.system.build.toplevel then v.config.system.build.toplevel
		else null;
in if drv != null then { drvPath = builtins.unsafeDiscardStringContext drv.drvPath; }
	else if set.type or null == \"app\" then { program = builtins.unsafeDiscardStringContext \"${set.program}\"; }
	else { value = v; }";

/// The outputs of a flake, as attribute paths.
pub(super) struct Outputs {
	/// Those worth testing.
	pub(super) worth: Vec<InputPath>,
	/// The others, with the reason why not. One path can stand for all that
	/// is below it.
	pub(super) others: Vec<(InputPath, String)>,
}

/// How many packages of `legacyPackages` are looked at: it can be all of
/// Nixpkgs.
const MOST_LEGACY: usize = 50;

/// List the outputs of a flake for `system`, or for all systems.
pub(super) fn default_outputs(
	noxi: &Noxi,
	reference: &str,
	system: &str,
	all_systems: bool,
) -> Result<Outputs, String> {
	let function = format!(
		"flake: let
	inherit (builtins) attrNames concatMap elem filter isAttrs length map;
	outputs = flake.outputs;
	wanted = name: {all_systems} || name == {system:?};
	names = set: if isAttrs set then attrNames set else [ ];
	perSystem = [ \"packages\" \"devShells\" \"checks\" \"apps\" ];
	plain = [ \"nixosConfigurations\" \"homeConfigurations\" \"darwinConfigurations\" ];
	single = [ \"formatter\" \"devShell\" \"defaultPackage\" \"defaultApp\" ];
	of = kind:
		if elem kind perSystem then {{
			worth = concatMap (s: map (name: [ kind s name ]) (names outputs.${{kind}}.${{s}})) (filter wanted (names outputs.${{kind}}));
			systems = map (s: [ kind s ]) (filter (s: !(wanted s)) (names outputs.${{kind}}));
		}} else if elem kind single then {{
			worth = map (s: [ kind s ]) (filter wanted (names outputs.${{kind}}));
			systems = map (s: [ kind s ]) (filter (s: !(wanted s)) (names outputs.${{kind}}));
		}} else if elem kind plain then {{
			worth = map (name: [ kind name ]) (names outputs.${{kind}});
		}} else if kind == \"legacyPackages\" then {{
			legacy = filter wanted (names outputs.${{kind}});
			systems = map (s: [ kind s ]) (filter (s: !(wanted s)) (names outputs.${{kind}}));
		}} else {{ other = [ kind ]; }};
in map of (attrNames outputs)"
	);
	let value = noxi.apply(&format!("{reference}#."), &function, &[])?;
	let mut result = Outputs {
		worth: Vec::new(),
		others: Vec::new(),
	};
	let paths = |value: &Value| -> Result<Vec<InputPath>, String> {
		if value.is_null() {
			return Ok(Vec::new());
		}
		serde_json::from_value(value.clone()).map_err(|e| e.to_string())
	};
	for kind in value.as_array().into_iter().flatten() {
		result.worth.extend(paths(&kind["worth"])?);
		for path in paths(&kind["systems"])? {
			result
				.others
				.push((path, "it is for another system (--all-systems)".into()));
		}
		if !kind["other"].is_null() {
			for path in paths(&json!([kind["other"]]))? {
				result.others.push((
					path,
					"it is not known to have derivations; name one that has".into(),
				));
			}
		}
		for system in kind["legacy"].as_array().into_iter().flatten() {
			legacy(noxi, reference, system.as_str().unwrap_or(""), &mut result);
		}
	}
	Ok(result)
}

/// The derivations that are directly in `legacyPackages`.
fn legacy(noxi: &Noxi, reference: &str, system: &str, result: &mut Outputs) {
	let path = vec!["legacyPackages".to_owned(), system.to_owned()];
	let function = format!(
		"flake: let
	set = flake.outputs.legacyPackages.{system:?};
	names = builtins.attrNames set;
	is = name: builtins.tryEval (set.${{name}}.type or null == \"derivation\");
in if builtins.length names > {MOST_LEGACY} then builtins.length names
	else map (name: [ name (is name).value ]) names"
	);
	match noxi.apply(&format!("{reference}#."), &function, &[]) {
		Ok(Value::Array(found)) => {
			for item in found {
				let mut path = path.clone();
				path.push(item[0].as_str().unwrap_or("").to_owned());
				if item[1] == true {
					result.worth.push(path);
				} else {
					result
						.others
						.push((path, "it is not a derivation, or does not evaluate".into()));
				}
			}
		}
		Ok(count) => result.others.push((
			path,
			format!("it has {count} attributes, too many to test all; name those that matter"),
		)),
		Err(error) => result
			.others
			.push((path, format!("its packages cannot be listed: {error}"))),
	}
}

/// Print a report made of text that partly comes from the inputs. Control
/// characters in it do not reach the terminal.
pub(super) fn print(text: &str) -> io::Result<()> {
	use std::io::Write;
	let clean: String = text
		.chars()
		.map(|c| {
			if c.is_control() && c != '\n' && c != '\t' {
				char::REPLACEMENT_CHARACTER
			} else {
				c
			}
		})
		.collect();
	io::stdout().lock().write_all(clean.as_bytes())
}

pub(super) fn show_path(path: &[String]) -> String {
	path.join("/")
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_edit_is_not_written_over_a_later_change() {
		let directory = tempfile::tempdir().unwrap();
		let dir = directory.path().to_owned();
		let read = |name: &str| fs::read_to_string(dir.join(name)).unwrap();
		fs::write(dir.join("flake.nix"), "source").unwrap();
		fs::write(dir.join("flake.lock"), "lock").unwrap();
		let flake = LocalFlake {
			dir: dir.clone(),
			reference: String::new(),
			git: None,
			source: "source".into(),
			lock_text: "lock".into(),
			lock: LockFile::default(),
		};
		// The lock file is checked too, before anything is written.
		fs::write(dir.join("flake.lock"), "changed").unwrap();
		let error = flake.publish("edited", "new lock").unwrap_err();
		assert!(
			matches!(&error, publish::Failed::Nothing(why) if why.contains("changed while the edit was tried")),
			"{error:?}"
		);
		assert_eq!(
			(read("flake.nix"), read("flake.lock")),
			("source".into(), "changed".into())
		);
		fs::write(dir.join("flake.lock"), "lock").unwrap();
		flake.publish("edited", "new lock").unwrap();
		assert_eq!(
			(read("flake.nix"), read("flake.lock")),
			("edited".into(), "new lock".into())
		);
	}

	fn local(dir: &Path) -> LocalFlake {
		LocalFlake {
			reference: format!("path:{}", dir.display()),
			dir: dir.to_owned(),
			git: None,
			source: "source".into(),
			lock_text: "lock".into(),
			lock: LockFile::default(),
		}
	}

	fn prepare(dir: &Path) {
		for (name, text) in [
			("flake/flake.nix", "source"),
			("flake/flake.lock", "lock"),
			("flake/a/one", "1"),
			("flake/a/b/two", "2"),
			("flake/c/three", "3"),
		] {
			let path = dir.join(name);
			fs::create_dir_all(path.parent().unwrap()).unwrap();
			fs::write(path, text).unwrap();
		}
	}

	#[test]
	fn nothing_is_left_of_a_copy_that_was_interrupted() {
		for signal in [libc::SIGTERM, libc::SIGKILL] {
			super::super::held::at_each_call(
				concat!(
					module_path!(),
					"::nothing_is_left_of_a_copy_that_was_interrupted"
				),
				signal,
				prepare,
				|dir, begin| {
					let _scratch = Scratch::new().unwrap();
					begin();
					let copy = local(&dir.join("flake")).copy().unwrap();
					copy.write("edited", "lock").unwrap();
				},
				|dir| {
					let temporary = dir.join("tmp");
					if signal == libc::SIGKILL {
						// The next command does this, once it is not new.
						scratch::sweep(&temporary, Duration::ZERO);
					}
					let left: Vec<_> = fs::read_dir(&temporary).unwrap().flatten().collect();
					assert!(left.is_empty(), "{left:?}");
				},
			);
		}
	}

	#[test]
	fn a_read_only_flake_is_copied() {
		use std::os::unix::fs::PermissionsExt;
		let directory = tempfile::tempdir().unwrap();
		prepare(directory.path());
		let dir = directory.path().join("flake");
		for name in ["flake.nix", "flake.lock"] {
			fs::set_permissions(dir.join(name), fs::Permissions::from_mode(0o444)).unwrap();
		}
		let copy = local(&dir).copy().unwrap();
		copy.write("edited", "new lock").unwrap();
		assert_eq!(fs::read_to_string(&copy.source).unwrap(), "edited");
	}

	#[test]
	fn a_failed_build_is_reported_with_its_log() {
		let ran = |stderr: &str| Ran {
			ok: false,
			stdout: String::new(),
			stderr: stderr.into(),
			signal: None,
			impure: false,
			timed_out: None,
		};
		let text = "building\nerror: Cannot build 'x'.\n       Reason: exit code 1.\n\nerror: Build failed";
		assert_eq!(
			ran(text).errors(),
			"Cannot build 'x'.\n       Reason: exit code 1.\nerror: Build failed"
		);
		let mut impure = ran(text);
		impure.impure = true;
		assert!(impure.errors().starts_with("the message is left out"));
		assert!(
			ran(&format!("error: {}", "line\n".repeat(100)))
				.errors()
				.ends_with("(75 more lines)")
		);
	}
}
