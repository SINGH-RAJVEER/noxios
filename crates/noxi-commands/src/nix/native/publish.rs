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

fn changed(path: &Path) -> String {
	format!(
		"{} changed while the edit was tried, so nothing was written to it; run the command again",
		path.display()
	)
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

/// What a file has in it, as the journal knows it.
#[derive(Clone, Copy, PartialEq)]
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
	/// replaced is looked at when nobody can edit it there any longer, and
	/// an edit goes back. `racing` runs between the first look and the
	/// exchange.
	fn replace(&self, racing: &dyn Fn()) -> Result<(), String> {
		let fail = |e: io::Error| format!("writing {}: {e}", self.target.display());
		let is = |path: &Path, hash: &str| -> Result<bool, String> {
			Ok(self::hash(&fs::read(path).map_err(fail)?) == hash)
		};
		if !is(&self.target, &self.before)? {
			return Err(changed(&self.target));
		}
		racing();
		if !exchange(&self.staged, &self.target).map_err(fail)? {
			// This leaves a moment in which an edit is lost, but there is no
			// better way on such a file system.
			return fs::rename(&self.staged, &self.target).map_err(fail);
		}
		if is(&self.staged, &self.before)? {
			return Ok(());
		}
		exchange(&self.staged, &self.target).map_err(fail)?;
		if !is(&self.staged, &self.after)? {
			// It was edited again in that moment, and the last edit stays.
			exchange(&self.staged, &self.target).map_err(fail)?;
		}
		Err(changed(&self.target))
	}

	/// Put the old text back, if the file has the new one.
	fn undo(&self, before: &str) -> io::Result<()> {
		if self.before == self.after || self.state(&self.target)? != State::After {
			return Ok(());
		}
		if self.state(&self.staged)? == State::Missing {
			self.stage(before)?;
		}
		if !exchange(&self.staged, &self.target)? {
			fs::rename(&self.staged, &self.target)?;
		}
		Ok(())
	}
}

/// The files of the flake in `dir`, with new texts in directories named
/// `stage`. A link in the flake can lead to files in two directories.
fn files(dir: &Path, stage: &std::ffi::OsStr, hashes: [[String; 2]; 2]) -> io::Result<[File; 2]> {
	let [source, lock] = hashes;
	let file = |name: &'static str, [before, after]: [String; 2]| {
		let target = fs::canonicalize(dir.join(name))?;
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

/// Remove the waiting files, and the journal last. Only files that this
/// module creates are removed.
fn discard(home: &Path, files: &[File; 2]) {
	for file in files {
		let _ = fs::remove_file(file.part());
		let _ = fs::remove_file(&file.staged);
		if let Some(stage) = file.staged.parent().filter(|stage| *stage != home) {
			let _ = fs::remove_dir(stage);
		}
	}
	let _ = fs::remove_file(home.join(JOURNAL));
	let _ = fs::remove_dir(home);
}

/// A path for a shell.
fn quoted(path: &Path) -> String {
	format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// What an edit that did not come to its end left in the files, or `None` if
/// both have it or neither does, and nothing else would be lost.
fn left(files: &[File; 2]) -> io::Result<Option<String>> {
	let mut lost = String::new();
	let mut states = Vec::new();
	for file in files {
		let state = file.state(&file.target)?;
		if file.state(&file.staged)? == State::Other {
			lost.push_str(&format!(
				"; {} has what {} said when it was replaced, which neither noxi nor the command wrote",
				quoted(&file.staged),
				file.name
			));
		}
		// One that does not change goes with either.
		if file.before != file.after {
			states.push((file, state));
		}
	}
	let of = |wanted: State| {
		states
			.iter()
			.find(|(_, state)| *state == wanted)
			.map(|(file, _)| *file)
	};
	let half = match (of(State::After), of(State::Before)) {
		(Some(done), Some(open)) => {
			let mut text = format!(
				"{} has the edit, but {} does not",
				done.target.display(),
				open.target.display()
			);
			let way =
				|file: &File| format!("mv -T {} {}", quoted(&file.staged), quoted(&file.target));
			if open.state(&open.staged)? == State::After {
				text.push_str(&format!("; to finish it, run: {}", way(open)));
			}
			if done.state(&done.staged)? == State::Before {
				text.push_str(&format!("; to undo it, run: {}", way(done)));
			}
			text
		}
		_ if lost.is_empty() => return Ok(None),
		_ => "an edit of someone else was replaced".into(),
	};
	Ok(Some(half + &lost))
}

/// Write `texts`, the old and the new one of flake.nix and of flake.lock, to
/// the flake in `dir`. `racing` runs before each of the exchanges.
pub(super) fn publish(
	dir: &Path,
	texts: [(&str, &str); 2],
	racing: &dyn Fn(usize),
) -> Result<(), String> {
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
			if file.state(&file.target).map_err(fail)? != State::Before
				&& hash(&fs::read(&file.target).map_err(fail)?) != file.before
			{
				return Err(changed(&file.target));
			}
		}
		for (index, file) in files.iter().enumerate() {
			file.replace(&|| racing(index))?;
			sync(file.target.parent());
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
			match left(&files).map_err(fail) {
				Ok(None) => Err(error),
				Ok(Some(left)) => {
					let _ = stage.keep();
					let why = failed.map_or(String::new(), |e| format!(" ({e})"));
					return Err(format!("{error}; it could not be undone{why}: {left}"));
				}
				Err(e) => {
					let _ = stage.keep();
					return Err(format!(
						"{error}; whether the files are as they were is unknown: {e}; {} has what is left",
						home.display()
					));
				}
			}
		}
	};
	discard(&home, &files);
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
	let Ok(target) = fs::canonicalize(dir.join(NAMES[0])) else {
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
		if !unfinished && let Some(left) = left(&files).map_err(fail)? {
			return Err(format!(
				"an earlier command was killed while it wrote an edit: {left}. {} is removed by the next command once the files agree",
				home.display()
			));
		}
		if matches!(lock, Lock::Held(_)) {
			let _hold = scratch::hold();
			discard(&home, &files);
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

	#[test]
	fn what_a_killed_process_left_is_removed_or_explained() {
		for linked in [false, true] {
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
					let found = read(dir);
					let result = recover(&flake);
					assert_eq!(read(dir), found);
					if found == OLD || found == NEW {
						result.unwrap();
						assert_eq!(beside(dir), [""; 0]);
						return;
					}
					let error = result.unwrap_err();
					assert!(
						error.contains("flake.nix has the edit, but"),
						"{found:?}: {error}"
					);
					// What it says to do is what helps, one way or the other.
					let turn = explained.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
					let (way, expected) =
						[("to finish it, run: ", NEW), ("to undo it, run: ", OLD)][turn % 2];
					let (_, command) = error.split_once(way).unwrap();
					// It has two quoted paths, and ends with the last quote.
					let end = command.match_indices('\'').nth(3).unwrap().0 + 1;
					let status = Command::new("sh").args(["-c", &command[..end]]).status();
					assert!(status.unwrap().success(), "{error}");
					recover(&flake).unwrap();
					assert_eq!(read(dir), expected);
					assert_eq!(beside(dir), [""; 0]);
				},
			);
			assert!(explained.into_inner() > 1, "it was never killed in between");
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
				error.contains("changed while the edit was tried"),
				"{error}"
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
		assert!(home.join("flake.nix").exists());
	}
}
