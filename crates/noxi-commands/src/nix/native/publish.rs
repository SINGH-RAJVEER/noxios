//! Writing an edit of a flake back to its two files, so that both have it or
//! neither does.
//!
//! The new texts are written completely to a directory beside flake.nix
//! first. Then each trades places with the file it replaces, and what came
//! out is looked at once more, because an editor can have saved in the last
//! moment. A signal waits until this is over. If the process is killed
//! between the two exchanges, the directory stays, with a journal that has
//! the hashes of both files before and after. The next command that opens
//! the flake reads it: it removes what is left if the files agree, and says
//! how to finish or undo the edit if they do not.
//!
//! Whether a file got its new text is known from the file itself if it has
//! one of the two texts. If someone changed it since, the waiting file tells:
//! nobody edits that, so an old text there means that the exchange was made,
//! and a new one that it was not.
use std::fs;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nix_compat::nixhash::{HashAlgo, NixHashDigester};
use serde_json::{Value, json};

use super::scratch;

/// The names of the two files, in the order they are written.
const NAMES: [&str; 2] = ["flake.nix", "flake.lock"];

/// The names of the directories with new texts begin with this.
const STAGE: &str = ".noxi-edit-";
const JOURNAL: &str = "journal.json";

/// How long to wait for another process that writes an edit.
const PATIENCE: Duration = Duration::from_secs(10);

/// How long to wait for a program that has a replaced file open to write it.
const WRITING: Duration = Duration::from_secs(1);

/// Why an edit was not written as a whole.
#[derive(Debug)]
pub(super) enum Failed {
	/// Neither file has it.
	Nothing(String),
	/// A file has it, or it is not known whether one does.
	Partly(String),
}

impl From<String> for Failed {
	fn from(why: String) -> Self {
		Self::Nothing(why)
	}
}

/// What a report says of an edit that was to be written.
pub(super) fn report(applied: Option<&Result<(), Failed>>) -> Value {
	match applied {
		None => Value::Null,
		Some(Ok(())) => json!({"written": true, "error": null, "unfinished": null}),
		Some(Err(Failed::Nothing(why))) => {
			json!({"written": false, "error": why, "unfinished": null})
		}
		// Not an `error`, which is left out if it can quote a URL: this is
		// made of the names of the files.
		Some(Err(Failed::Partly(why))) => {
			json!({"written": null, "error": null, "unfinished": why})
		}
	}
}

/// The line for people of a [`report`] that is not of a written edit.
pub(super) fn line(report: &Value) -> Option<String> {
	let text = |name: &str| report[name].as_str();
	text("unfinished")
		.map(|why| format!("the edit was not written as a whole: {why}"))
		.or_else(|| Some(format!("nothing was written: {}", text("error")?)))
}

fn changed(path: &Path) -> String {
	format!("{} changed while the edit was tried", path.display())
}

fn hash(contents: &[u8]) -> String {
	let mut digester = NixHashDigester::new(HashAlgo::Sha256);
	digester.update(contents);
	digester
		.finalize()
		.digest_as_bytes()
		.iter()
		.map(|byte| format!("{byte:02x}"))
		.collect()
}

/// Let two files trade places. `false` if the file system cannot do that.
fn exchange(a: &Path, b: &Path) -> io::Result<bool> {
	let path = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes());
	let (a, b) = (path(a)?, path(b)?);
	// SAFETY: both are NUL-terminated strings that outlive the call.
	let result = unsafe {
		libc::syscall(
			libc::SYS_renameat2,
			libc::AT_FDCWD,
			a.as_ptr(),
			libc::AT_FDCWD,
			b.as_ptr(),
			libc::RENAME_EXCHANGE,
		)
	};
	if result == 0 {
		return Ok(true);
	}
	let error = io::Error::last_os_error();
	match error.raw_os_error() {
		Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP) => Ok(false),
		_ => Err(error),
	}
}

/// The lock on a directory of one process that writes an edit in it.
enum Lock {
	Held(#[allow(dead_code)] fs::File),
	/// The file system has no locks.
	None,
}

fn lock(directory: &Path) -> Result<Lock, String> {
	let fail = |e: io::Error| format!("opening {}: {e}", directory.display());
	let file = fs::File::open(directory).map_err(fail)?;
	let start = Instant::now();
	loop {
		// SAFETY: flock only takes the descriptor, which is open.
		if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
			return Ok(Lock::Held(file));
		}
		match io::Error::last_os_error().raw_os_error() {
			Some(libc::EWOULDBLOCK | libc::EINTR) if start.elapsed() < PATIENCE => {
				std::thread::sleep(Duration::from_millis(20));
			}
			Some(libc::EWOULDBLOCK | libc::EINTR) => {
				return Err(format!(
					"another process has locked {}, as noxi does while it writes an edit; run the command again when it has ended",
					directory.display()
				));
			}
			_ => return Ok(Lock::None),
		}
	}
}

/// Whether no program has the file open to write it, so that nothing can come
/// into it that was not looked at. It is given some time to end that. Where
/// this cannot be known, the answer is yes.
fn released(path: &Path) -> bool {
	let Ok(file) = fs::File::open(path) else {
		return true;
	};
	let start = Instant::now();
	loop {
		// SAFETY: these only take the descriptor, which is open. A lease to
		// read is only given if nobody can write, and is given back at once.
		let error = unsafe {
			if libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_RDLCK) == 0 {
				libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK);
				return true;
			}
			io::Error::last_os_error()
		};
		if error.raw_os_error() != Some(libc::EAGAIN) {
			return true;
		}
		if start.elapsed() > WRITING {
			return false;
		}
		std::thread::sleep(Duration::from_millis(20));
	}
}

/// What a file has in it, as the journal knows it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
	Before,
	After,
	Other,
	Missing,
}

/// One of the two files.
struct File {
	name: &'static str,
	/// The file itself, if the flake has a link to it.
	target: PathBuf,
	/// Where its new text waits, and where the old one is afterwards.
	staged: PathBuf,
	/// The hashes of both texts.
	before: String,
	after: String,
}

impl File {
	fn state(&self, path: &Path) -> io::Result<State> {
		let found = match fs::read(path) {
			Ok(contents) => hash(&contents),
			Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(State::Missing),
			Err(e) => return Err(e),
		};
		// An edit can leave a file as it was.
		Ok(if found == self.after {
			State::After
		} else if found == self.before {
			State::Before
		} else {
			State::Other
		})
	}

	fn part(&self) -> PathBuf {
		self.staged.with_file_name(format!("{}.part", self.name))
	}

	/// The old text while the file systems takes two steps to exchange it.
	fn old(&self) -> PathBuf {
		self.staged.with_file_name(format!("{}.old", self.name))
	}

	/// The text that waits, and where: the new one before the exchange, and
	/// then what was replaced.
	fn waiting(&self) -> io::Result<(PathBuf, State)> {
		let state = self.state(&self.staged)?;
		if state != State::Missing {
			return Ok((self.staged.clone(), state));
		}
		let old = self.old();
		let state = self.state(&old)?;
		Ok(if state == State::Missing {
			(self.staged.clone(), state)
		} else {
			(old, state)
		})
	}

	/// Whether the file at `path` has the text with this hash.
	fn is(&self, path: &Path, hash: &str) -> Result<bool, String> {
		match fs::read(path) {
			Ok(text) => Ok(self::hash(&text) == hash),
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
			Err(e) => Err(self.failed(e)),
		}
	}

	fn failed(&self, error: io::Error) -> String {
		format!("writing {}: {error}", self.target.display())
	}

	/// Let the file and the waiting one trade places.
	fn swap(&self) -> io::Result<()> {
		if exchange(&self.staged, &self.target)? {
			return Ok(());
		}
		// The old text is never without a name, but an editor that replaces
		// the file between the first two steps loses what it saved. There is
		// no better way on such a file system.
		let old = self.old();
		match fs::remove_file(&old) {
			Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
			_ => {}
		}
		if fs::hard_link(&self.target, &old).is_err() {
			fs::copy(&self.target, &old)?;
		}
		fs::rename(&self.staged, &self.target)?;
		fs::rename(&old, &self.staged)
	}

	/// Put `text` in the waiting file, with the mode of the file it is for.
	/// The waiting file has all of it or does not exist.
	fn stage(&self, text: &str) -> io::Result<()> {
		let part = self.part();
		let mut file = fs::OpenOptions::new()
			.write(true)
			.create_new(true)
			.mode(0o600)
			.open(&part)?;
		file.write_all(text.as_bytes())?;
		file.set_permissions(fs::metadata(&self.target)?.permissions())?;
		file.sync_all()?;
		fs::rename(&part, &self.staged)
	}

	/// Replace the file in one step, if it is still as it was. What was
	/// replaced is looked at when nobody finds it by its name any longer, and
	/// an edit goes back. `racing` runs between the first look and the
	/// exchange.
	fn replace(&self, racing: &dyn Fn()) -> Result<(), String> {
		if !self.is(&self.target, &self.before)? {
			return Err(changed(&self.target));
		}
		racing();
		self.swap().map_err(|e| self.failed(e))?;
		if self.is(&self.staged, &self.before)? {
			return Ok(());
		}
		self.swap().map_err(|e| self.failed(e))?;
		if !self.is(&self.staged, &self.after)? {
			// It was edited again in that moment, and the last edit stays.
			self.swap().map_err(|e| self.failed(e))?;
		}
		Err(changed(&self.target))
	}

	/// Whether the waiting file has nothing that is not known, and will not.
	fn settled(&self) -> bool {
		self.waiting().is_ok_and(|(place, _)| released(&place))
			&& self.waiting().is_ok_and(|(_, state)| state != State::Other)
	}

	/// Put back what was replaced, if the file still has the new text.
	fn undo(&self, before: &str) -> io::Result<()> {
		if self.before == self.after || self.state(&self.target)? != State::After {
			return Ok(());
		}
		match self.waiting()?.1 {
			// It was never replaced: someone else wrote the same.
			State::After => return Ok(()),
			State::Missing => self.stage(before)?,
			_ => {}
		}
		self.swap()
	}
}

/// The file that `name` in the flake is or leads to, also if it is gone.
fn target(dir: &Path, name: &str) -> io::Result<PathBuf> {
	match fs::canonicalize(dir.join(name)) {
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(dir.join(name)),
		result => result,
	}
}

/// The files of the flake in `dir`, with new texts in directories named
/// `stage`. A link in the flake can lead to files in two directories.
fn files(dir: &Path, stage: &std::ffi::OsStr, hashes: [[String; 2]; 2]) -> io::Result<[File; 2]> {
	let [source, lock] = hashes;
	let file = |name: &'static str, [before, after]: [String; 2]| {
		let target = target(dir, name)?;
		let parent = target.parent().expect("a file has a directory");
		io::Result::Ok(File {
			name,
			staged: parent.join(stage).join(name),
			target,
			before,
			after,
		})
	};
	Ok([file(NAMES[0], source)?, file(NAMES[1], lock)?])
}

fn sync(directory: Option<&Path>) {
	// Not every file system can do this, and the files are synchronised.
	if let Some(directory) = directory.and_then(|path| fs::File::open(path).ok()) {
		let _ = directory.sync_all();
	}
}

/// Remove the waiting files. Only files that this module creates are
/// removed, and the journal first: without it, there is nothing to explain.
fn discard(home: &Path, files: &[File; 2]) {
	let _ = fs::remove_file(home.join(JOURNAL));
	for file in files {
		for path in [file.part(), file.old(), file.staged.clone()] {
			let _ = fs::remove_file(path);
		}
		if let Some(stage) = file.staged.parent().filter(|stage| *stage != home) {
			let _ = fs::remove_dir(stage);
		}
	}
	let _ = fs::remove_dir(home);
}

/// A path for a shell.
fn quoted(path: &Path) -> String {
	format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// What an edit left in the files.
enum Left {
	/// Neither file has it.
	Nothing,
	/// Both have it.
	Both,
	/// Only one has it, or something else would be lost: what to say, which
	/// has a way out.
	Unfinished(String),
}

fn left(files: &[File; 2]) -> io::Result<Left> {
	let mut lost = Vec::new();
	let mut found = Vec::new();
	for file in files {
		let target = file.state(&file.target)?;
		let (place, waiting) = file.waiting()?;
		if waiting == State::Other {
			lost.push(format!(
				"{} has what {} said when it was replaced, which neither noxi nor the command wrote",
				quoted(&place),
				file.name
			));
		}
		let edited = match (target, waiting) {
			(State::Before, _) => Some(false),
			(State::After, _) => Some(true),
			(_, State::After) => Some(false),
			// It was moved to its place by hand, as this had said to do, and
			// changed after that. The other file has the same edit then.
			(_, State::Missing) => None,
			(_, State::Before | State::Other) => Some(true),
		};
		// One that does not change goes with either.
		if file.before != file.after {
			found.push((file, target, place, waiting, edited));
		}
	}
	let of = |wanted: bool| found.iter().find(|(.., edited)| *edited == Some(wanted));
	let mut text = match (of(true), of(false)) {
		(Some(done), Some(open)) => {
			let name = |file: &File| file.target.display().to_string();
			let mut text = match done.1 {
				State::After => format!("{} has the edit, but ", name(done.0)),
				State::Missing => format!("{} got the edit and is gone now, and ", name(done.0)),
				_ => format!("{} got the edit and was changed since, and ", name(done.0)),
			};
			text.push_str(&match open.1 {
				State::Before => format!("{} does not", name(open.0)),
				State::Missing => format!("{} is gone", name(open.0)),
				_ => format!(
					"{} did not get it and was changed by someone else",
					name(open.0)
				),
			});
			// Only a text that is known is replaced.
			let way = |(file, _, place, ..): &(&File, State, PathBuf, State, Option<bool>)| {
				format!("mv -T {} {}", quoted(place), quoted(&file.target))
			};
			if open.3 == State::After {
				text.push_str(&if matches!(open.1, State::Before | State::Missing) {
					format!("; to finish it, run: {}", way(open))
				} else {
					format!("; the {} of the edit is {}", open.0.name, quoted(&open.2))
				});
			}
			if done.3 == State::Before {
				text.push_str(&if matches!(done.1, State::After | State::Missing) {
					format!("; to undo it, run: {}", way(done))
				} else {
					format!(
						"; what {} said before the edit is in {}",
						done.0.name,
						quoted(&done.2)
					)
				});
			}
			text
		}
		(done, _) if lost.is_empty() => {
			return Ok(if done.is_some() {
				Left::Both
			} else {
				Left::Nothing
			});
		}
		_ => "an edit of someone else was replaced".into(),
	};
	for lost in lost {
		text.push_str("; ");
		text.push_str(&lost);
	}
	let mut stages: Vec<String> = files
		.iter()
		.filter_map(|file| file.staged.parent())
		.filter(|stage| stage.exists())
		.map(quoted)
		.collect();
	stages.dedup();
	text.push_str(&format!(
		"; to leave the files as they are now and give up the rest, run: rm -r {}",
		stages.join(" ")
	));
	Ok(Left::Unfinished(text))
}

/// Write `texts`, the old and the new one of flake.nix and of flake.lock, to
/// the flake in `dir`. `racing` runs before each of the exchanges.
pub(super) fn publish(
	dir: &Path,
	texts: [(&str, &str); 2],
	racing: &dyn Fn(usize),
) -> Result<(), Failed> {
	let fail = |e: io::Error| format!("writing the edit in {}: {e}", dir.display());
	let hashes = texts.map(|(before, after)| [before, after].map(|text| hash(text.as_bytes())));
	let target = fs::canonicalize(dir.join(NAMES[0])).map_err(fail)?;
	let parent = target.parent().expect("a file has a directory");
	let _lock = lock(parent)?;
	// From here on a signal waits until all is done or undone.
	let mut hold = scratch::hold();
	let stage = tempfile::Builder::new()
		.prefix(STAGE)
		.tempdir_in(parent)
		.map_err(fail)?;
	let home = stage.path().to_owned();
	let files = files(dir, home.file_name().unwrap_or_default(), hashes.clone()).map_err(fail)?;
	let prepare = || -> io::Result<()> {
		// Before anything else, because it says what the rest is.
		let mut journal = fs::OpenOptions::new()
			.write(true)
			.create_new(true)
			.mode(0o600)
			.open(home.join(JOURNAL))?;
		let text = json!({
			"note": "noxi writes an edit of this flake; if no noxi runs, one was killed, and `noxi inputs duplicates` says what to do",
			"files": hashes,
		});
		journal.write_all(text.to_string().as_bytes())?;
		journal.sync_all()?;
		for (file, (_, text)) in files.iter().zip(texts) {
			let stage = file.staged.parent().expect("a file has a directory");
			if stage != home {
				fs::DirBuilder::new().mode(0o700).create(stage)?;
			}
			file.stage(text)?;
			sync(Some(stage));
			sync(stage.parent());
		}
		Ok(())
	};
	let written = prepare().map_err(fail).and_then(|()| {
		// Both are looked at before either is written.
		for file in &files {
			if !file.is(&file.target, &file.before)? {
				return Err(changed(&file.target));
			}
		}
		for (index, file) in files.iter().enumerate() {
			file.replace(&|| racing(index))?;
			sync(file.target.parent());
		}
		// A program that had a file open can have written to it after it was
		// replaced. When nobody has it open any longer, that is over.
		let mut open = Vec::new();
		for file in &files {
			if !released(&file.staged) {
				open.push(file);
			}
			if !file.is(&file.staged, &file.before)? {
				return Err(changed(&file.target));
			}
		}
		for file in open {
			eprintln!(
				"warning: another program still has the replaced {} open to write it, so it stays as {} until the next command",
				file.name,
				super::plain(&quoted(&file.staged))
			);
		}
		Ok(())
	});
	let result = match written {
		Ok(()) => {
			hold.done(format!(
				"noxi was ended by a signal, after the edit was written to {} and {}",
				files[0].target.display(),
				files[1].target.display()
			));
			Ok(())
		}
		Err(error) => {
			let mut failed = None;
			for (file, (before, _)) in files.iter().zip(texts) {
				if let Err(e) = file.undo(before) {
					failed = Some(e);
				}
				sync(file.target.parent());
			}
			let why = failed.map_or(String::new(), |e| format!(" ({e})"));
			match left(&files) {
				Ok(Left::Nothing) => {
					Err(Failed::Nothing(format!("{error}; run the command again")))
				}
				Ok(Left::Both) => Err(Failed::Partly(format!(
					"{error}, but both files got the edit{why}"
				))),
				Ok(Left::Unfinished(left)) => {
					let _ = stage.keep();
					return Err(Failed::Partly(format!(
						"{error}, and what was written could not be undone{why}: {left}"
					)));
				}
				Err(e) => {
					let _ = stage.keep();
					return Err(Failed::Partly(format!(
						"{error}; whether the files are as they were is unknown: {e}; {} has what is left",
						home.display()
					)));
				}
			}
		}
	};
	if files.iter().all(File::settled) {
		discard(&home, &files);
	} else {
		let _ = stage.keep();
	}
	result
}

/// The hashes in a journal. `None` if it was not finished, in which case
/// nothing was written yet.
fn journal(home: &Path) -> Option<[[String; 2]; 2]> {
	let text = fs::read(home.join(JOURNAL)).ok()?;
	let value: Value = serde_json::from_slice(&text).ok()?;
	serde_json::from_value(value["files"].clone()).ok()
}

/// Look for an edit of the flake in `dir` whose process was killed. What it
/// left is removed if both files have the edit or neither has it.
pub(super) fn recover(dir: &Path) -> Result<(), String> {
	let Ok(target) = target(dir, NAMES[0]) else {
		return Ok(());
	};
	let parent = target.parent().expect("a file has a directory");
	let stages = || -> Vec<PathBuf> {
		fs::read_dir(parent)
			.into_iter()
			.flatten()
			.flatten()
			.filter(|entry| entry.file_name().to_string_lossy().starts_with(STAGE))
			// SAFETY: geteuid has no conditions.
			.filter(|entry| {
				entry
					.metadata()
					.is_ok_and(|found| found.is_dir() && found.uid() == unsafe { libc::geteuid() })
			})
			.map(|entry| entry.path())
			.collect()
	};
	if stages().is_empty() {
		return Ok(());
	}
	// It is not of a process that is still at work.
	let lock = lock(parent)?;
	for home in stages() {
		// The journal only has hashes. The names are always these, because
		// a flake from elsewhere can have such a directory in it.
		let hashes = journal(&home);
		let unfinished = hashes.is_none();
		let fail = |e: io::Error| format!("reading what is left in {}: {e}", home.display());
		let files = files(
			dir,
			home.file_name().unwrap_or_default(),
			hashes.unwrap_or_default(),
		)
		.map_err(fail)?;
		if !unfinished && let Left::Unfinished(left) = left(&files).map_err(fail)? {
			return Err(format!(
				"an earlier command did not finish writing an edit: {left}. The next command removes {} once the files agree",
				home.display()
			));
		}
		if matches!(lock, Lock::Held(_)) {
			let _hold = scratch::hold();
			if unfinished || files.iter().all(File::settled) {
				discard(&home, &files);
			}
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use std::os::unix::fs::{PermissionsExt, symlink};
	use std::process::Command;

	use super::super::held::at_each_call;
	use super::super::scratch::Scratch;
	use super::*;

	const OLD: [&str; 2] = ["old source", "old lock"];
	const NEW: [&str; 2] = ["new source", "new lock"];
	const TEXTS: [(&str, &str); 2] = [(OLD[0], NEW[0]), (OLD[1], NEW[1])];

	/// A flake whose flake.lock is a link to another directory if `linked`.
	fn prepare(dir: &Path, linked: bool) {
		fs::create_dir(dir.join("flake")).unwrap();
		fs::create_dir(dir.join("real")).unwrap();
		let nix = dir.join("flake/flake.nix");
		fs::write(&nix, OLD[0]).unwrap();
		fs::set_permissions(&nix, fs::Permissions::from_mode(0o444)).unwrap();
		if linked {
			fs::write(dir.join("real/lock"), OLD[1]).unwrap();
			symlink("../real/lock", dir.join("flake/flake.lock")).unwrap();
		} else {
			fs::write(dir.join("flake/flake.lock"), OLD[1]).unwrap();
		}
	}

	fn read(dir: &Path) -> [String; 2] {
		NAMES.map(|name| fs::read_to_string(dir.join("flake").join(name)).unwrap())
	}

	/// The names of all that is beside the files.
	fn beside(dir: &Path) -> Vec<String> {
		let mut names: Vec<String> = ["flake", "real", "tmp"]
			.iter()
			.filter_map(|name| fs::read_dir(dir.join(name)).ok())
			.flatten()
			.map(|entry| entry.unwrap().file_name().into_string().unwrap())
			.filter(|name| !NAMES.contains(&name.as_str()) && name != "lock")
			.collect();
		names.sort();
		names
	}

	fn work(dir: &Path, begin: &dyn Fn()) {
		let _scratch = Scratch::new().unwrap();
		begin();
		publish(&dir.join("flake"), TEXTS, &|_| {}).unwrap();
	}

	#[test]
	fn a_signal_waits_until_both_files_are_written() {
		for linked in [false, true] {
			at_each_call(
				concat!(
					module_path!(),
					"::a_signal_waits_until_both_files_are_written"
				),
				libc::SIGTERM,
				|dir| prepare(dir, linked),
				work,
				|dir| {
					let found = read(dir);
					assert!(found == OLD || found == NEW, "{found:?}");
					assert_eq!(beside(dir), [""; 0]);
				},
			);
		}
	}

	/// What someone does with the files after a command was killed: `None`
	/// removes the file.
	const LATER: [[Option<&str>; 2]; 6] = [
		[Some(""), Some("")],
		[Some(" and more"), Some("")],
		[Some(""), Some(" and more")],
		[Some(" and more"), Some(" and more")],
		[Some(""), None],
		[None, Some("")],
	];

	fn found(dir: &Path) -> [Option<String>; 2] {
		NAMES.map(|name| fs::read_to_string(dir.join("flake").join(name)).ok())
	}

	/// The commands in a message, by what they are for.
	fn ways(message: &str) -> Vec<(&str, String)> {
		[
			("finish", "to finish it, run: "),
			("undo", "to undo it, run: "),
			("leave", "give up the rest, run: "),
		]
		.into_iter()
		.filter_map(|(name, before)| {
			let (_, command) = message.split_once(before)?;
			// It ends with a quoted path.
			let end = command
				.find("; ")
				.or_else(|| command.find(". "))
				.unwrap_or(command.len());
			Some((name, command[..end].to_owned()))
		})
		.collect()
	}

	/// Follow one of the ways in `error`. The next command has nothing to say
	/// after that, and no text that is not one of the edit is lost.
	fn follow(dir: &Path, error: &str, turn: usize) {
		let before = found(dir);
		let ways = ways(error);
		let (way, command) = &ways[turn % ways.len()];
		let status = Command::new("sh").args(["-c", command]).status().unwrap();
		assert!(status.success(), "{error}");
		recover(&dir.join("flake")).unwrap();
		assert_eq!(beside(dir), [""; 0], "{error}");
		let after = found(dir);
		for (index, (before, after)) in before.iter().zip(&after).enumerate() {
			let known = [None, Some(OLD[index]), Some(NEW[index])].contains(&before.as_deref());
			assert!(before == after || known, "{before:?} {after:?} {error}");
		}
		match *way {
			"finish" => assert!(after.contains(&Some(NEW[1].to_owned())), "{after:?}"),
			"undo" => assert!(after.contains(&Some(OLD[0].to_owned())), "{after:?}"),
			_ => assert_eq!(before, after),
		}
	}

	#[test]
	fn what_a_killed_process_left_is_removed_or_explained() {
		for (linked, later) in LATER
			.map(|later| (false, later))
			.into_iter()
			.chain([(true, LATER[0])])
		{
			let explained = std::sync::atomic::AtomicUsize::new(0);
			at_each_call(
				concat!(
					module_path!(),
					"::what_a_killed_process_left_is_removed_or_explained"
				),
				libc::SIGKILL,
				|dir| prepare(dir, linked),
				work,
				|dir| {
					let flake = dir.join("flake");
					// The temporary directory is swept by its own test.
					let _ = fs::remove_dir_all(dir.join("tmp"));
					let half = ![OLD, NEW]
						.map(|both| both.map(str::to_owned))
						.contains(&read(dir));
					for (name, more) in NAMES.iter().zip(later) {
						let path = flake.join(name);
						match more {
							Some("") => {}
							Some(more) => {
								let text = fs::read_to_string(&path).unwrap() + more;
								// As an editor does.
								fs::write(flake.join("new"), text).unwrap();
								fs::rename(flake.join("new"), path).unwrap();
							}
							None => fs::remove_file(path).unwrap(),
						}
					}
					let edited = found(dir);
					let result = recover(&flake);
					assert_eq!(found(dir), edited);
					if !half {
						result.unwrap();
						assert_eq!(beside(dir), [""; 0]);
						return;
					}
					let error = result.unwrap_err();
					let says = if later[0] == Some("") {
						"flake.nix has the edit"
					} else {
						"flake.nix got the edit and "
					};
					assert!(error.contains(says), "{edited:?}: {error}");
					let turn = explained.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
					follow(dir, &error, turn);
				},
			);
			assert!(explained.into_inner() > 2, "it was never killed in between");
		}
	}

	#[test]
	fn an_edit_of_both_files_between_the_exchanges_is_kept_and_said() {
		for turn in 0..3 {
			let directory = tempfile::tempdir().unwrap();
			let dir = directory.path();
			prepare(dir, false);
			let flake = dir.join("flake");
			let failed = publish(&flake, TEXTS, &|at| {
				if at == 1 {
					for name in NAMES {
						let text = fs::read_to_string(flake.join(name)).unwrap() + " and theirs";
						fs::write(flake.join("new"), text).unwrap();
						fs::rename(flake.join("new"), flake.join(name)).unwrap();
					}
				}
			})
			.unwrap_err();
			let Failed::Partly(error) = failed else {
				panic!("{failed:?}");
			};
			assert!(
				error.contains("flake.nix got the edit and was changed since"),
				"{error}"
			);
			assert_eq!(read(dir), ["new source and theirs", "old lock and theirs"]);
			// The next command says it too, and how to go on.
			let error = recover(&flake).unwrap_err();
			assert!(
				error.contains("flake.nix got the edit and was changed since"),
				"{error}"
			);
			follow(dir, &error, turn);
			assert_eq!(read(dir), ["new source and theirs", "old lock and theirs"]);
		}
	}

	#[test]
	fn what_is_written_through_an_open_file_is_kept() {
		for (index, name) in NAMES.iter().enumerate() {
			let directory = tempfile::tempdir().unwrap();
			let dir = directory.path();
			prepare(dir, false);
			let path = dir.join("flake").join(name);
			fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
			let mut open = fs::OpenOptions::new().append(true).open(&path).unwrap();
			let error = std::thread::scope(|scope| {
				// After the exchange, before the program closes the file.
				let staged = |dir: &Path| {
					fs::read_dir(dir.join("flake"))
						.unwrap()
						.flatten()
						.map(|entry| entry.path().join(name))
						.find(|path| fs::read_to_string(path).is_ok_and(|text| text == OLD[index]))
				};
				scope.spawn(move || {
					while staged(dir).is_none() {
						std::thread::sleep(Duration::from_millis(1));
					}
					std::thread::sleep(Duration::from_millis(100));
					open.write_all(b" and theirs").unwrap();
				});
				publish(&dir.join("flake"), TEXTS, &|_| {}).unwrap_err()
			});
			assert!(
				matches!(&error, Failed::Nothing(why) if why.contains("changed while")),
				"{error:?}"
			);
			let mut expected = OLD.map(str::to_owned);
			expected[index].push_str(" and theirs");
			assert_eq!(read(dir), expected);
			assert_eq!(beside(dir), [""; 0]);
		}
	}

	#[test]
	fn a_replaced_file_stays_while_a_program_can_write_to_it() {
		let directory = tempfile::tempdir().unwrap();
		let dir = directory.path();
		prepare(dir, false);
		let flake = dir.join("flake");
		let mut open = fs::OpenOptions::new()
			.append(true)
			.open(flake.join("flake.lock"))
			.unwrap();
		publish(&flake, TEXTS, &|_| {}).unwrap();
		assert_eq!(read(dir), NEW);
		assert_eq!(beside(dir).len(), 1);
		// Nothing is lost yet, and nothing is removed.
		recover(&flake).unwrap();
		assert_eq!(beside(dir).len(), 1);
		open.write_all(b" and theirs").unwrap();
		drop(open);
		let error = recover(&flake).unwrap_err();
		assert!(
			error.contains("which neither noxi nor the command wrote"),
			"{error}"
		);
		follow(dir, &error, 0);
	}

	/// The first and the last step of an exchange on a file system without it.
	#[test]
	fn an_exchange_in_steps_is_understood_too() {
		for steps in 0..3 {
			let directory = tempfile::tempdir().unwrap();
			let dir = directory.path();
			prepare(dir, false);
			let flake = dir.join("flake");
			let home = flake.join(format!("{STAGE}test"));
			fs::create_dir(&home).unwrap();
			let hashes = TEXTS.map(|(old, new)| [old, new].map(|text| hash(text.as_bytes())));
			fs::write(home.join(JOURNAL), json!({"files": hashes}).to_string()).unwrap();
			for (name, text) in NAMES.iter().zip(NEW) {
				fs::write(home.join(name), text).unwrap();
			}
			fs::hard_link(flake.join("flake.nix"), home.join("flake.nix.old")).unwrap();
			if steps > 0 {
				fs::rename(home.join("flake.nix"), flake.join("flake.nix")).unwrap();
			}
			if steps > 1 {
				fs::rename(home.join("flake.nix.old"), home.join("flake.nix")).unwrap();
			}
			let nix = fs::read_to_string(flake.join("flake.nix")).unwrap() + " and more";
			fs::write(flake.join("new"), &nix).unwrap();
			fs::rename(flake.join("new"), flake.join("flake.nix")).unwrap();
			match recover(&flake) {
				Ok(()) => assert_eq!(steps, 0),
				Err(error) => {
					assert!(steps > 0 && error.contains("was changed since"), "{error}");
					follow(dir, &error, steps);
				}
			}
			assert_eq!(fs::read_to_string(flake.join("flake.nix")).unwrap(), nix);
			assert_eq!(beside(dir), [""; 0]);
		}
	}

	#[test]
	fn an_edit_in_the_last_moment_is_kept() {
		// Before each of the exchanges, an edit of the file it replaces.
		for (index, name) in NAMES.iter().enumerate() {
			let directory = tempfile::tempdir().unwrap();
			let dir = directory.path();
			prepare(dir, false);
			let path = dir.join("flake").join(name);
			let error = publish(&dir.join("flake"), TEXTS, &|at| {
				if at == index {
					let _ = fs::remove_file(&path);
					fs::write(&path, "their edit").unwrap();
				}
			})
			.unwrap_err();
			assert!(
				matches!(&error, Failed::Nothing(why) if why.contains("changed while the edit was tried")),
				"{error:?}"
			);
			let mut expected = OLD.map(str::to_owned);
			expected[index] = "their edit".into();
			assert_eq!(read(dir), expected);
			assert_eq!(beside(dir), [""; 0]);
		}
	}

	#[test]
	fn an_edit_of_someone_else_is_not_removed_with_the_rest() {
		let directory = tempfile::tempdir().unwrap();
		let dir = directory.path();
		prepare(dir, false);
		let flake = dir.join("flake");
		let home = flake.join(format!("{STAGE}test"));
		fs::create_dir(&home).unwrap();
		let hashes = TEXTS.map(|(old, new)| [old, new].map(|text| hash(text.as_bytes())));
		fs::write(home.join(JOURNAL), json!({"files": hashes}).to_string()).unwrap();
		// It was saved between the first look and the exchange.
		fs::write(home.join("flake.nix"), "their edit").unwrap();
		fs::write(home.join("flake.lock"), NEW[1]).unwrap();
		fs::remove_file(flake.join("flake.nix")).unwrap();
		fs::write(flake.join("flake.nix"), NEW[0]).unwrap();
		let error = recover(&flake).unwrap_err();
		assert!(
			error.contains("neither noxi nor the command wrote"),
			"{error}"
		);
		assert_eq!(
			fs::read_to_string(home.join("flake.nix")).unwrap(),
			"their edit"
		);
		// To undo the edit is to put theirs back, which is not offered as such.
		follow(dir, &error, 1);
	}
}
