//! What the commands on the inputs of a flake share: the flake and its lock
//! file as they were read, runs of `noxi` on it, a temporary copy to try an
//! edit in, and writing a tried edit back.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use noxi_flakeref::input::FetchSettings;
use noxi_flakeref::lockfile::{LockFile, ROOT};
use serde_json::Value;

use super::Arguments;
use crate::cli::Failure;

/// An input path, such as `home-manager/nixpkgs`.
pub(super) type InputPath = Vec<String>;

/// Runs commands of `noxi` in processes of their own, so that nothing an
/// evaluation does, a crash included, ends the report.
pub(super) struct Noxi {
	globals: Vec<String>,
}

pub(super) struct Ran {
	pub(super) ok: bool,
	pub(super) stdout: String,
	pub(super) stderr: String,
	signal: Option<i32>,
}

impl Ran {
	/// The error the command ended with, in one line.
	pub(super) fn error(&self) -> String {
		if let Some(signal) = self.signal {
			return format!("the evaluation was ended by signal {signal}");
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
}

impl Noxi {
	pub(super) fn new(args: &Arguments) -> Self {
		Self {
			globals: args.globals.clone(),
		}
	}

	/// Run the command `words` with `rest` after the user's global flags.
	pub(super) fn run<S: AsRef<str>>(&self, words: &[&str], rest: &[S]) -> io::Result<Ran> {
		let output = Command::new(std::env::current_exe()?)
			.args(words)
			.args(&self.globals)
			.args(rest.iter().map(AsRef::as_ref))
			.stdin(Stdio::null())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.output()?;
		let text = |bytes: &[u8]| {
			String::from_utf8_lossy(&nix_compat::log::filter_ansi_escapes(bytes, true)).into_owned()
		};
		Ok(Ran {
			ok: output.status.success(),
			stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
			stderr: text(&output.stderr),
			signal: output.status.signal(),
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
		let lock = parse_lock(&lock_text, &lock_path.to_string_lossy()).map_err(Failure::Error)?;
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

	/// The files an evaluation of the flake sees, copied.
	pub(super) fn copy(&self) -> Result<Copy, String> {
		let directory = tempfile::tempdir().map_err(|e| e.to_string())?;
		let root = directory
			.path()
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
				for name in listed.stdout.split(|byte| *byte == 0) {
					use std::os::unix::ffi::OsStrExt;
					let name = Path::new(std::ffi::OsStr::from_bytes(name));
					if name.as_os_str().is_empty() {
						continue;
					}
					copy_entry(&top.join(name), &root.join(name), false)
						.map_err(|e| format!("copying '{}': {e}", name.display()))?;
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
		if !dir.join("flake.nix").is_file() {
			return Err("Git does not track flake.nix, so an evaluation does not see it".into());
		}
		// The lock file is used even while Git does not know it yet.
		fs::write(dir.join("flake.lock"), &self.lock_text).map_err(|e| e.to_string())?;
		let mut reference = format!("path:{}", root.display());
		if !sub.as_os_str().is_empty() {
			reference.push_str(&format!("?dir={}", sub.display()));
		}
		Ok(Copy {
			_directory: directory,
			dir,
			reference,
		})
	}

	/// Write an edit that was tried back, unless a file changed since it was
	/// read. Both files are replaced, or neither.
	pub(super) fn publish(&self, source: &str, lock: &str) -> Result<(), String> {
		let (flake_path, lock_path) = (self.dir.join("flake.nix"), self.dir.join("flake.lock"));
		for (path, read) in [(&flake_path, &self.source), (&lock_path, &self.lock_text)] {
			let now = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
			if now != *read {
				return Err(format!(
					"{} changed while the edit was tried, so nothing was written; run the command again",
					path.display()
				));
			}
		}
		replace(&flake_path, source)?;
		if let Err(error) = replace(&lock_path, lock) {
			// Put the first file back.
			replace(&flake_path, &self.source)
				.map_err(|e| format!("{error}; and flake.nix could not be put back: {e}"))?;
			return Err(error);
		}
		Ok(())
	}
}

/// Replace a file, or what a link leads to, in one step, keeping its mode.
fn replace(path: &Path, text: &str) -> Result<(), String> {
	use std::io::Write;
	let fail = |e: io::Error| format!("writing {}: {e}", path.display());
	let target = fs::canonicalize(path).map_err(fail)?;
	let parent = target.parent().expect("a file has a directory");
	let mut file = tempfile::Builder::new()
		.prefix(".noxi-edit-")
		.tempfile_in(parent)
		.map_err(fail)?;
	file.write_all(text.as_bytes()).map_err(fail)?;
	file.as_file()
		.set_permissions(fs::metadata(&target).map_err(fail)?.permissions())
		.map_err(fail)?;
	file.as_file().sync_all().map_err(fail)?;
	file.persist(&target).map_err(|e| fail(e.error))?;
	Ok(())
}

fn copy_entry(from: &Path, to: &Path, recursive: bool) -> io::Result<()> {
	let metadata = match fs::symlink_metadata(from) {
		Ok(metadata) => metadata,
		// A tracked file that was deleted is not in the source either.
		Err(e) if !recursive && e.kind() == io::ErrorKind::NotFound => return Ok(()),
		Err(e) => return Err(e),
	};
	if let Some(parent) = to.parent() {
		fs::create_dir_all(parent)?;
	}
	if metadata.is_symlink() {
		std::os::unix::fs::symlink(fs::read_link(from)?, to)
	} else if metadata.is_dir() {
		fs::create_dir_all(to)?;
		// A submodule in a list of tracked files is an empty directory.
		if recursive {
			for entry in fs::read_dir(from)? {
				let name = entry?.file_name();
				if name != ".git" && name != ".jj" {
					copy_entry(&from.join(&name), &to.join(&name), true)?;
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
	_directory: tempfile::TempDir,
	dir: PathBuf,
	pub(super) reference: String,
}

impl Copy {
	/// Put `source` in the copy's flake.nix and `lock` beside it, let `noxi
	/// flake lock` complete the lock file, and return that.
	pub(super) fn relock(&self, noxi: &Noxi, source: &str, lock: &str) -> Result<String, String> {
		let write = |name: &str, text: &str| {
			fs::write(self.dir.join(name), text).map_err(|e| format!("writing the copy: {e}"))
		};
		write("flake.nix", source)?;
		write("flake.lock", lock)?;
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

/// A function that finds the derivation of an output, or its value.
pub(super) const OUTPUT: &str = "v: let
	set = if builtins.isAttrs v then v else { };
	drv = if set.type or null == \"derivation\" then v
		else if set ? activationPackage then v.activationPackage
		else if set ? config.system.build.toplevel then v.config.system.build.toplevel
		else null;
in if drv != null then { drvPath = builtins.unsafeDiscardStringContext drv.drvPath; }
	else { value = v; }";

/// The outputs of a flake worth testing for `system`, as attribute paths.
pub(super) fn default_outputs(
	noxi: &Noxi,
	reference: &str,
	system: &str,
) -> Result<Vec<InputPath>, String> {
	let function = format!(
		"flake: let
	outputs = flake.outputs;
	system = {system:?};
	names = path: set: if builtins.isAttrs set then map (name: path ++ [ name ]) (builtins.attrNames set) else [ ];
	perSystem = kind: names [ kind system ] (outputs.${{kind}}.${{system}} or null);
	plain = kind: names [ kind ] (outputs.${{kind}} or null);
in perSystem \"packages\" ++ perSystem \"devShells\" ++ perSystem \"checks\"
	++ (if outputs ? formatter.${{system}} then [ [ \"formatter\" system ] ] else [ ])
	++ plain \"nixosConfigurations\" ++ plain \"homeConfigurations\""
	);
	let value = noxi.apply(&format!("{reference}#."), &function, &[])?;
	serde_json::from_value(value).map_err(|e| e.to_string())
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
			error.contains("changed while the edit was tried"),
			"{error}"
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
}
