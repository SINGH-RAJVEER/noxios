//! Writes that leave a file with its old text or its new one, never with less,
//! and that never cost an edit somebody else makes at the same moment.
//!
//! Everything that changes a file of the user goes through [`write`],
//! [`remove`] or [`Backup::restore`]. The new text is written and synced
//! beside the file and then takes its name in one step, so a full disk or a
//! kill at any point costs nothing. A change to several files takes a
//! [`Backup`] of each first. Putting one back is a rename as well, which needs
//! no disk space.
//!
//! # The rule for replacing and removing files
//!
//! Someone can save a file at any moment. So everything that replaces or
//! removes one does this:
//!
//! 1. It looks whether the file still holds what the caller read when it
//!    worked out the change. If not, the file stays and the change fails.
//! 2. It moves the file in one step to a name that nobody edits, in exchange
//!    for the new text, and looks again. Whatever was there at that moment is
//!    now at that name.
//! 3. It deletes it there only if it is what the caller read. An edit goes
//!    back, and the change fails.
//!
//! A change that is undone looks for what this process wrote instead, which
//! [`write`] and [`remove`] record. The names in step 2 carry digests of the
//! old and the new text, so the next write in the directory gives back an edit
//! that a killed process held, and [`notices`] says so.
//!
//! What this cannot cover is a program that keeps a file open and writes to it
//! after step 3 looked, a change of the mode or the access lists alone, and
//! step 2 on a file system without `renameat2`, where the file is looked at
//! right before the rename.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{ErrorKind, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Context as _, Result, anyhow, bail};
use sha2::{Digest as _, Sha256};
use tempfile::{NamedTempFile, TempPath};

mod access;

/// Starts the name of every file that only exists during a write. The process
/// id follows, so that what a killed process left can be told apart. The name
/// has no `.nix` at its end, so nothing imports it.
const PREFIX: &str = ".noxios-settings-write-";
/// Starts the name that a whole new text has before it is exchanged with the
/// file, and that the old one has after. It ends with `~`, because of `.nix`
/// files a directory can import all. See [`Swap`].
const SWAP: &str = ".noxios-settings-swap-";
/// Ends the name of a backup that could not be put back.
const BEFORE: &str = ".noxios-settings-before";
/// Ends the name of an edit that a later edit replaced.
const EDIT: &str = ".noxios-settings-edit";

/// Why a file was not written.
enum Fault {
	/// It cannot be replaced by this user, whatever the text is.
	Refused(anyhow::Error),
	Failed(anyhow::Error),
}

impl From<Fault> for anyhow::Error {
	fn from(fault: Fault) -> Self {
		match fault {
			Fault::Refused(error) | Fault::Failed(error) => error,
		}
	}
}

/// An I/O error, sorted by whether a retry with other text could help.
fn fault(error: std::io::Error, doing: &str, path: &Path) -> Fault {
	let refused = matches!(
		error.kind(),
		ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
	);
	let error = anyhow::Error::new(error).context(format!("{doing} {}", path.display()));
	if refused {
		Fault::Refused(error)
	} else {
		Fault::Failed(error)
	}
}

/// When a file was changed, and what it was left with.
type Written = (u64, Option<Vec<u8>>);

/// What this process last left in the files it changed.
static WRITTEN: Mutex<BTreeMap<PathBuf, Written>> = Mutex::new(BTreeMap::new());
/// Counts the changes in [`WRITTEN`], and tells names apart.
static CHANGES: AtomicU64 = AtomicU64::new(1);
static NOTICES: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
	mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A moment, to ask [`written_since`] about later.
#[must_use]
pub fn moment() -> u64 {
	CHANGES.fetch_add(1, Ordering::Relaxed)
}

fn record(target: &Path, bytes: Option<&[u8]>) {
	let bytes = bytes.map(<[u8]>::to_vec);
	EXPECTED.with_borrow_mut(|expected| {
		if let Some(expected) = expected.get_mut(target) {
			expected.clone_from(&bytes);
		}
	});
	locked(&WRITTEN).insert(target.to_path_buf(), (moment(), bytes));
}

/// Files and what they held, or `None` for those that did not exist.
pub type Texts = BTreeMap<PathBuf, Option<Vec<u8>>>;

thread_local! {
	static EXPECTED: RefCell<Texts> = const { RefCell::new(BTreeMap::new()) };
}

/// Runs `work`, whose changes follow from `seen`, what files held when they
/// were loaded. Every change to one of them fails if it holds something else
/// by then, even if whoever makes the change read it again. `seen` has what
/// `work` wrote afterwards.
pub fn expecting<T>(seen: &mut Texts, work: impl FnOnce() -> T) -> T {
	let paths: Vec<(PathBuf, PathBuf)> = seen
		.keys()
		.map(|path| (path.clone(), resolved(path)))
		.collect();
	// What an outer call saw is older, and has what was written since.
	let added: Vec<&PathBuf> = EXPECTED.with_borrow_mut(|expected| {
		paths
			.iter()
			.filter(|(path, target)| {
				let new = !expected.contains_key(target);
				if new {
					expected.insert(target.clone(), seen.get(path).cloned().flatten());
				}
				new
			})
			.map(|(_, target)| target)
			.collect()
	});
	let result = work();
	EXPECTED.with_borrow_mut(|expected| {
		for (path, target) in &paths {
			if let Some(now) = expected.get(target) {
				seen.insert(path.clone(), now.clone());
			}
		}
		for target in added {
			expected.remove(target);
		}
	});
	result
}

/// Fails when `target`, the file that `path` names, was loaded with another
/// text than `before`.
fn expected(path: &Path, target: &Path, before: Option<&[u8]>) -> Result<()> {
	EXPECTED.with_borrow(|expected| match expected.get(target) {
		Some(seen) if seen.as_deref() != before => Err(changed(path)),
		_ => Ok(()),
	})
}

/// What this process last left in `path` since `moment`: a text, or no file.
/// `None` when it did not change it, so that a different text there is
/// somebody else's edit.
#[must_use]
pub fn written_since(path: &Path, moment: u64) -> Option<Option<Vec<u8>>> {
	let written = locked(&WRITTEN);
	let (when, bytes) = written.get(&resolved(path))?;
	(*when > moment).then(|| bytes.clone())
}

/// Counts what `paths` hold now as written by this process. For a program that
/// was run to write them, and right after it ended: an edit made while it ran
/// cannot be told from what it wrote.
pub fn adopt<'a>(paths: impl IntoIterator<Item = &'a Path>) {
	for path in paths {
		if let Ok(now) = read(path) {
			record(&resolved(path), now.as_deref());
		}
	}
}

/// What the user has to know about files that were written, once.
#[must_use]
pub fn notices() -> Vec<String> {
	std::mem::take(&mut locked(&NOTICES))
}

fn notice(text: String) {
	let mut notices = locked(&NOTICES);
	if !notices.contains(&text) {
		notices.push(text);
	}
}

/// The bytes of `path`, or `None` when there is no file.
///
/// # Errors
///
/// Fails when there is one that cannot be read.
pub fn read(path: &Path) -> Result<Option<Vec<u8>>> {
	match fs::read(path) {
		Ok(bytes) => Ok(Some(bytes)),
		Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
		Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
	}
}

/// Replaces the text of `path`, which held `before` when the caller worked out
/// `bytes`, or did not exist. A link keeps pointing at the file it names, and a
/// file that exists keeps its owner, mode, and access lists, as far as this user
/// can give them to it; [`notices`] has what was lost. Missing directories are
/// created.
///
/// # Errors
///
/// `path` is as it was, or as somebody else changed it meanwhile. [`check`]
/// says which files are refused.
pub fn write(path: &Path, before: Option<&[u8]>, bytes: impl AsRef<[u8]>) -> Result<()> {
	replace(path, before, bytes.as_ref(), 0o666)
}

/// [`write`] for a file that only its owner reads, unless it exists already.
///
/// # Errors
///
/// As for [`write`].
pub fn write_private(path: &Path, before: Option<&[u8]>, bytes: impl AsRef<[u8]>) -> Result<()> {
	replace(path, before, bytes.as_ref(), 0o600)
}

/// [`write`] for a file that is only Settings' own, such as a journal. What it
/// holds is replaced whatever it is.
///
/// # Errors
///
/// `path` is as it was.
pub fn write_own(path: &Path, bytes: impl AsRef<[u8]>) -> Result<()> {
	let target = resolved(path);
	let old = replaceable(path, &target)?;
	let dir = parent(&target)?;
	let created = Created::make(dir)?;
	let (file, _) = whole(dir, &target, bytes.as_ref(), old.as_ref(), 0o666)?;
	file.persist(&target)
		.map_err(|error| error.error)
		.with_context(|| format!("replacing {}", target.display()))?;
	created.keep();
	sync(dir);
	Ok(())
}

/// Removes `path`, which held `before` when the caller decided to. A link is
/// removed itself, and the file it names stays.
///
/// # Errors
///
/// `path` is as it was, or as somebody else changed it meanwhile.
pub fn remove(path: &Path, before: &[u8]) -> Result<()> {
	let dir = parent(path)?;
	if path.symlink_metadata().is_ok()
		&& let Some(obstacle) = access::obstacle(path, dir)
	{
		bail!("{} {obstacle}", path.display());
	}
	sweep(dir);
	expected(path, &resolved(path), Some(before))?;
	step("look");
	if read(path)?.as_deref() != Some(before) {
		return Err(changed(path));
	}
	let linked = path.is_symlink();
	let swap = Swap::new(path, Some(before), None);
	let away = swap.at(dir);
	step("move");
	fs::rename(path, &away).with_context(|| format!("removing {}", path.display()))?;
	step("moved");
	let held = Held::of(&away);
	if held.is(before) || linked && fs::read(&away).is_ok_and(|now| now == before) {
		record(path, None);
		fs::remove_file(&away).with_context(|| format!("removing {}", away.display()))?;
		sync(dir);
		return Ok(());
	}
	let error = changed(path);
	Err(match give_back(&away, path, &digest(None)) {
		Ok(()) => error,
		Err(problem) => error.context(format!("{problem:#}")),
	})
}

/// Somebody edited the file meanwhile, so the change was not made. Making it
/// again takes the edit into account.
#[derive(Debug)]
pub struct Edited(PathBuf);

impl std::fmt::Display for Edited {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(
			f,
			"{} changed while this change was made and keeps that edit; run it again",
			self.0.display()
		)
	}
}

impl std::error::Error for Edited {}

fn changed(path: &Path) -> anyhow::Error {
	Edited(path.to_path_buf()).into()
}

fn replace(path: &Path, before: Option<&[u8]>, bytes: &[u8], mode: u32) -> Result<()> {
	let target = resolved(path);
	let old = replaceable(path, &target)?;
	expected(path, &target, before)?;
	let dir = parent(&target)?;
	let created = Created::make(dir)?;
	let (file, changed) = whole(dir, &target, bytes, old.as_ref(), mode)?;
	exchange(path, &target, before, file.into_temp_path(), bytes).map_err(|(_, error)| error)?;
	if let Some(changed) = changed {
		notice(changed);
	}
	created.keep();
	Ok(())
}

/// Lets `new`, which holds `after`, take the place of `target`, the file that
/// `path` names, if that still holds `before`. Hands `new` back if it did not
/// take the place.
fn exchange(
	path: &Path,
	target: &Path,
	before: Option<&[u8]>,
	new: TempPath,
	after: &[u8],
) -> Result<(), (Option<TempPath>, anyhow::Error)> {
	let replacing = |error: std::io::Error| {
		anyhow::Error::new(error).context(format!("replacing {}", target.display()))
	};
	let dir = match parent(target) {
		Ok(dir) => dir,
		Err(error) => return Err((Some(new), error)),
	};
	step("look");
	match read(target) {
		Ok(now) if now.as_deref() == before => {}
		Ok(_) => return Err((Some(new), changed(path))),
		Err(error) => return Err((Some(new), error)),
	}
	let Some(before) = before else {
		step("move");
		return match new.persist_noclobber(target) {
			Ok(()) => {
				step("moved");
				record(target, Some(after));
				sync(dir);
				Ok(())
			}
			Err(failed) if failed.error.kind() == ErrorKind::AlreadyExists => {
				Err((Some(failed.path), changed(path)))
			}
			Err(failed) => Err((Some(failed.path), replacing(failed.error))),
		};
	};
	let swap = Swap::new(target, Some(before), Some(after)).at(dir);
	if let Err(failed) = new.persist_noclobber(&swap) {
		return Err((Some(failed.path), replacing(failed.error)));
	}
	let back = |error| Err((TempPath::try_from_path(&swap).ok(), error));
	step("move");
	match rename_with(&swap, target, libc::RENAME_EXCHANGE) {
		Ok(()) => {}
		Err(error) if unsupported(&error) => {
			// Nothing to exchange with here, so this look is the last one.
			if read(target).ok().flatten().as_deref() != Some(before) {
				return back(changed(path));
			}
			if let Err(error) = fs::rename(&swap, target) {
				return back(replacing(error));
			}
			record(target, Some(after));
			sync(dir);
			return Ok(());
		}
		Err(error) if error.kind() == ErrorKind::NotFound => return back(changed(path)),
		Err(error) => return back(replacing(error)),
	}
	step("moved");
	// A link that names another file now is an edit too.
	if Held::of(&swap).is(before) && resolved(path) == target {
		record(target, Some(after));
		let _ = fs::remove_file(&swap);
		sync(dir);
		return Ok(());
	}
	let error = changed(path);
	Err((
		None,
		match give_back(&swap, target, &digest(Some(after))) {
			Ok(()) => error,
			Err(problem) => error.context(format!("{problem:#}")),
		},
	))
}

/// Puts the edit at `swap` back in `target`, where there is a text of `ours`.
/// An edit made in between is newer and wins, and the older one is kept.
fn give_back(swap: &Path, target: &Path, ours: &str) -> Result<()> {
	let mut put = ours.to_owned();
	for _ in 0..8 {
		let held = Held::of(swap).digest();
		step("give back");
		let done = if put == digest(None) {
			rename_with(swap, target, libc::RENAME_NOREPLACE)
				.or_else(|error| no_clobber(error, swap, target))
				.map(|()| true)
		} else {
			rename_with(swap, target, libc::RENAME_EXCHANGE).map(|()| false)
		};
		match done {
			Ok(true) => {
				sync(parent(target)?);
				return Ok(());
			}
			Ok(false) => {}
			// Saved again, so there is something to exchange with now.
			Err(error) if error.kind() == ErrorKind::AlreadyExists => {
				put = "an edit".into();
				continue;
			}
			Err(error) if error.kind() == ErrorKind::NotFound => {
				put = digest(None);
				continue;
			}
			Err(error) => {
				let kept = keep(swap, target, EDIT)?;
				bail!(
					"{} could not be put back ({error}); the edit is in {}",
					target.display(),
					kept.display()
				);
			}
		}
		let out = Held::of(swap).digest();
		if out == put {
			if put == ours {
				let _ = fs::remove_file(swap);
			} else {
				kept(swap, target)?;
			}
			sync(parent(target)?);
			return Ok(());
		}
		// What came out is newer than what went in.
		put = held;
	}
	kept(swap, target)
}

/// Keeps the edit at `swap`, which a later one replaced, and says where.
fn kept(swap: &Path, target: &Path) -> Result<()> {
	let kept = keep(swap, target, EDIT)?;
	notice(format!(
		"{} was edited more than once while Settings changed it. It has the last edit, and the one before is in {}.",
		target.display(),
		kept.display()
	));
	Ok(())
}

/// `renameat2`, which moves in one step and with `flags` never replaces.
fn rename_with(from: &Path, to: &Path, flags: libc::c_uint) -> std::io::Result<()> {
	let name = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes());
	let (from, to) = (name(from)?, name(to)?);
	// SAFETY: both names end with a zero byte.
	let done = unsafe {
		libc::syscall(
			libc::SYS_renameat2,
			libc::AT_FDCWD,
			from.as_ptr(),
			libc::AT_FDCWD,
			to.as_ptr(),
			flags,
		)
	};
	if done == 0 {
		Ok(())
	} else {
		Err(std::io::Error::last_os_error())
	}
}

fn unsupported(error: &std::io::Error) -> bool {
	matches!(
		error.raw_os_error(),
		Some(libc::EINVAL | libc::ENOSYS | libc::ENOTSUP)
	)
}

/// Moves `from` to `to`, where nothing may be, after `renameat2` failed with
/// `error`.
fn no_clobber(error: std::io::Error, from: &Path, to: &Path) -> std::io::Result<()> {
	if !unsupported(&error) {
		return Err(error);
	}
	fs::hard_link(from, to)?;
	fs::remove_file(from)
}

/// What is at a name now, as far as it can be read. A link is not a text.
struct Held(Option<Vec<u8>>);

impl Held {
	fn of(path: &Path) -> Self {
		let plain = fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file());
		Self(plain.then(|| fs::read(path).ok()).flatten())
	}

	fn is(&self, bytes: &[u8]) -> bool {
		self.0.as_deref() == Some(bytes)
	}

	/// Unlike [`digest`], nothing readable is no missing file.
	fn digest(&self) -> String {
		self.0
			.as_deref()
			.map_or_else(|| "unread".into(), |bytes| digest(Some(bytes)))
	}
}

/// Tells texts apart in a name; `none` for no file.
fn digest(bytes: Option<&[u8]>) -> String {
	bytes.map_or_else(
		|| "none".into(),
		|bytes| {
			Sha256::digest(bytes)
				.iter()
				.take(16)
				.map(|byte| format!("{byte:02x}"))
				.collect()
		},
	)
}

/// The name a file has while it is exchanged. It says which process does it,
/// what the file held and gets, and what it is called, so that [`sweep`] can
/// finish the work of a killed process.
struct Swap {
	before: String,
	after: String,
	name: std::ffi::OsString,
}

impl Swap {
	fn new(target: &Path, before: Option<&[u8]>, after: Option<&[u8]>) -> Self {
		Self {
			before: digest(before),
			after: digest(after),
			name: target.file_name().unwrap_or_default().to_os_string(),
		}
	}

	/// The process of a file with such a name, and the rest of it.
	fn parse(name: &std::ffi::OsStr) -> Option<(libc::pid_t, Self)> {
		let rest = name.as_bytes().strip_prefix(SWAP.as_bytes())?;
		let rest = rest.strip_suffix(b"~")?;
		let mut parts = rest.splitn(5, |byte| *byte == b'-');
		let mut text = || std::str::from_utf8(parts.next()?).ok();
		let process = text()?.parse().ok()?;
		text()?;
		let (before, after) = (text()?.to_owned(), text()?.to_owned());
		let name = std::ffi::OsStr::from_bytes(parts.next()?).to_os_string();
		Some((
			process,
			Self {
				before,
				after,
				name,
			},
		))
	}

	/// A name in `dir` that nothing has.
	fn at(&self, dir: &Path) -> PathBuf {
		let mut name = std::ffi::OsString::from(format!(
			"{SWAP}{}-{}-{}-{}-",
			process(),
			moment(),
			self.before,
			self.after
		));
		// A name has 255 bytes at most. Without the file's name an edit is
		// kept, but does not find its way back by itself.
		if name.len() + self.name.len() < 255 {
			name.push(&self.name);
		}
		name.push("~");
		dir.join(name)
	}

	/// Finishes what a killed process did with `left`, a file in `dir`.
	fn settle(&self, left: &Path, dir: &Path) -> Result<()> {
		// Another process may be here for the same file.
		let mine = self.at(dir);
		if rename_with(left, &mine, libc::RENAME_NOREPLACE)
			.or_else(|error| no_clobber(error, left, &mine))
			.is_err()
		{
			return Ok(());
		}
		let held = Held::of(&mine).digest();
		if held == self.before || held == self.after {
			let _ = fs::remove_file(&mine);
			return Ok(());
		}
		let target = dir.join(&self.name);
		let now = match fs::symlink_metadata(&target) {
			Err(error) if error.kind() == ErrorKind::NotFound => digest(None),
			_ => Held::of(&target).digest(),
		};
		if !self.name.is_empty() && now == self.after {
			give_back(&mine, &target, &self.after)?;
			notice(format!(
				"An edit of {} that an interrupted change held is back in it.",
				target.display()
			));
		} else {
			let kept = keep(&mine, &target, EDIT)?;
			notice(format!(
				"An edit of {} that an interrupted change held is in {}.",
				target.display(),
				kept.display()
			));
		}
		Ok(())
	}
}

/// The file `path` names, through links whose last target may not exist yet.
#[must_use]
pub fn resolved(path: &Path) -> PathBuf {
	let mut path = path.to_path_buf();
	// The kernel gives up after 40 links too.
	for _ in 0..40 {
		let Ok(target) = fs::read_link(&path) else {
			break;
		};
		path = path.parent().unwrap_or(Path::new("/")).join(target);
	}
	path
}

fn parent(path: &Path) -> Result<&Path> {
	path.parent()
		.map(|dir| {
			if dir.as_os_str().is_empty() {
				Path::new(".")
			} else {
				dir
			}
		})
		.with_context(|| format!("{} has no parent directory", path.display()))
}

/// Fails when [`write`] would refuse `path` whatever the text is, with what the
/// user can do about it.
///
/// # Errors
///
/// `path` is a read-only file, another user's that this one may not write, a
/// mount point, or one of several hard links, or its directory takes no files.
pub fn check(path: &Path) -> Result<()> {
	let target = resolved(path);
	if replaceable(path, &target)?.is_none() {
		let dir = parent(&target)?;
		if dir.is_dir()
			&& let Some(obstacle) = access::obstacle(&target, dir)
		{
			bail!("{} {obstacle}", target.display());
		}
	}
	Ok(())
}

/// What is at `target`, the file that `path` names, when a new file may take
/// its place. Writing to the file itself has to be allowed too, so a read-only
/// file stays one.
fn replaceable(path: &Path, target: &Path) -> Result<Option<File>, Fault> {
	let refuse = |why: &str| {
		let name = if path == target {
			path.display().to_string()
		} else {
			format!("{}, which {} links to,", target.display(), path.display())
		};
		Err(Fault::Refused(anyhow!("{name} {why}")))
	};
	let metadata = match fs::metadata(target) {
		Ok(metadata) => metadata,
		Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
		Err(error) => return Err(fault(error, "reading", target)),
	};
	if !metadata.is_file() {
		return refuse("is not a regular file");
	}
	if target
		.canonicalize()
		.is_ok_and(|target| target.starts_with("/nix/store"))
	{
		return refuse(
			"is in the Nix store, where nothing can be changed; change what it was made from, or put a file of your own in its place",
		);
	}
	if metadata.nlink() > 1 {
		return refuse(
			"has another hard link, and replacing it would separate the two; make the other name a symbolic link to this one, or change the file yourself",
		);
	}
	let dir = parent(target).map_err(Fault::Refused)?;
	if let Some(obstacle) = access::obstacle(target, dir) {
		return refuse(&obstacle);
	}
	match OpenOptions::new().read(true).write(true).open(target) {
		Ok(file) => Ok(Some(file)),
		Err(error) if error.kind() == ErrorKind::ReadOnlyFilesystem => {
			refuse("is on a read-only file system")
		}
		Err(error) if error.kind() == ErrorKind::PermissionDenied => {
			if metadata.uid() == access::user() {
				refuse("is read-only; make it writable first, with `chmod u+w`")
			} else {
				refuse(&format!(
					"belongs to user {}, and you may not write it; make this change as that user, or let a group that you are in write it",
					metadata.uid()
				))
			}
		}
		Err(error) => Err(fault(error, "writing", target)),
	}
}

/// The process id that names carry.
fn process() -> u32 {
	#[cfg(test)]
	if let Some(process) = tests::KILLED.get() {
		return process;
	}
	std::process::id()
}

/// Where tests edit a file or stop.
#[cfg(not(test))]
const fn step(_: &str) {}
#[cfg(test)]
use tests::step;

/// Writes `bytes` to a new file in `dir`, as the replacement of `target`, and
/// says when it could not keep the owner or the group.
fn whole(
	dir: &Path,
	target: &Path,
	bytes: &[u8],
	old: Option<&File>,
	mode: u32,
) -> Result<(NamedTempFile, Option<String>), Fault> {
	sweep(dir);
	let mut file = tempfile::Builder::new()
		.prefix(&format!("{PREFIX}{}-", process()))
		// A private file must not be readable while it is written.
		.permissions(Permissions::from_mode(if old.is_some() {
			0o600
		} else {
			mode
		}))
		.tempfile_in(dir)
		.map_err(|error| fault(error, "writing in", dir))?;
	file.write_all(bytes)
		.map_err(|error| fault(error, "writing", target))?;
	let changed = match old {
		Some(old) => access::like(old, file.as_file(), target)?,
		None => None,
	};
	file.as_file()
		.sync_all()
		.map_err(|error| fault(error, "writing", target))?;
	Ok((file, changed))
}

/// Makes the rename itself survive a power failure. The file is whole either
/// way, so a filesystem that cannot do this is no error.
fn sync(dir: &Path) {
	let _ = File::open(dir).and_then(|dir| dir.sync_all());
}

/// Removes what processes that were killed left in `dir`, but not what
/// [`keep`] made read-only, and gives an edit that one held back.
fn sweep(dir: &Path) {
	for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
		let name = entry.file_name();
		if let Some((process, swap)) = Swap::parse(&name) {
			if gone(process)
				&& let Err(problem) = swap.settle(&entry.path(), dir)
			{
				notice(format!("{problem:#}"));
			}
			continue;
		}
		let process = name
			.to_str()
			.and_then(|name| name.strip_prefix(PREFIX)?.split('-').next())
			.and_then(|process| process.parse().ok());
		if process.is_some_and(gone)
			&& entry
				.metadata()
				.is_ok_and(|metadata| metadata.mode() & 0o200 != 0)
		{
			let _ = fs::remove_file(entry.path());
		}
	}
}

fn gone(process: libc::pid_t) -> bool {
	// SAFETY: signal 0 only asks whether the process exists.
	process > 0
		&& unsafe { libc::kill(process, 0) } != 0
		&& std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Directories that did not exist, outermost first.
fn missing(dir: &Path) -> Vec<PathBuf> {
	let mut missing: Vec<PathBuf> = dir
		.ancestors()
		.take_while(|dir| !dir.as_os_str().is_empty() && !dir.exists())
		.map(Path::to_path_buf)
		.collect();
	missing.reverse();
	missing
}

fn remove_empty(dirs: &[PathBuf]) {
	for dir in dirs.iter().rev() {
		let _ = fs::remove_dir(dir);
	}
}

/// Directories made for one file, removed again when it is not written.
struct Created(Vec<PathBuf>);

impl Created {
	fn make(dir: &Path) -> Result<Self> {
		let created = Self(missing(dir));
		fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
		Ok(created)
	}

	fn keep(mut self) {
		self.0.clear();
	}
}

impl Drop for Created {
	fn drop(&mut self) {
		remove_empty(&self.0);
	}
}

/// What a file held before a change to several files.
#[derive(Debug)]
pub struct Backup {
	path: PathBuf,
	target: PathBuf,
	before: Before,
	/// When it was taken, for [`written_since`].
	moment: u64,
}

#[derive(Debug)]
enum Before {
	/// There was no file, nor these directories.
	Missing(Vec<PathBuf>),
	Text(TempPath),
	/// [`write`] refuses this file, so it stays as it is.
	Fixed,
}

impl Backup {
	/// Copies `path` beside itself. The copy goes away with this value.
	///
	/// # Errors
	///
	/// Fails when there is no room for it or `path` cannot be replaced, so
	/// that the change can be refused before it starts.
	pub fn take(path: &Path) -> Result<Self> {
		Self::copy(path, None).map_err(Into::into)
	}

	/// [`Self::take`] for a file that may turn out not to be changed. One that
	/// [`write`] would refuse needs no copy.
	///
	/// # Errors
	///
	/// Fails when there is no room for the copy.
	pub fn take_if_writable(path: &Path) -> Result<Self> {
		match Self::copy(path, None) {
			Err(Fault::Refused(_)) => Ok(Self {
				path: path.to_path_buf(),
				target: resolved(path),
				before: Before::Fixed,
				moment: moment(),
			}),
			other => other.map_err(Into::into),
		}
	}

	/// [`Self::take`] with the copy in `dir`, for a file whose directory is
	/// read while the change runs.
	///
	/// # Errors
	///
	/// As for [`Self::take`].
	pub fn take_in(path: &Path, dir: &Path) -> Result<Self> {
		fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
		Self::copy(path, Some(dir)).map_err(Into::into)
	}

	fn copy(path: &Path, dir: Option<&Path>) -> Result<Self, Fault> {
		let target = resolved(path);
		let beside = parent(&target).map_err(Fault::Refused)?;
		let moment = moment();
		let before = match replaceable(path, &target)? {
			None => Before::Missing(missing(beside)),
			Some(old) => {
				let bytes = fs::read(&target).map_err(|error| fault(error, "reading", &target))?;
				let (copy, _) = whole(dir.unwrap_or(beside), &target, &bytes, Some(&old), 0o600)?;
				Before::Text(copy.into_temp_path())
			}
		};
		Ok(Self {
			path: path.to_path_buf(),
			target,
			before,
			moment,
		})
	}

	/// Puts the file back as it was, if this process changed it since and
	/// nobody else did after that. An edit stays, and is reported.
	///
	/// # Errors
	///
	/// The message says where the old text is.
	pub fn restore(self) -> Result<()> {
		let target = &self.target;
		// Without a change of ours, a different text is somebody's edit.
		let Some(ours) = written_since(target, self.moment) else {
			return Ok(());
		};
		let edited = || {
			anyhow!(
				"{} was changed by something else meanwhile and keeps that edit",
				self.path.display()
			)
		};
		let copy = match self.before {
			Before::Fixed => return Ok(()),
			Before::Missing(dirs) => {
				if let Some(ours) = ours
					&& read(target)?.is_some()
				{
					remove(target, &ours).with_context(|| {
						format!(
							"{}, which this change created, could not be removed",
							target.display()
						)
					})?;
				}
				remove_empty(&dirs);
				return Ok(());
			}
			Before::Text(copy) => copy,
		};
		let before = fs::read(&copy).with_context(|| format!("reading {}", copy.display()))?;
		let now = match read(target) {
			Ok(now) => now,
			Err(error) => return Err(Self::unrestored(copy, target, &error)),
		};
		if now.as_deref() == Some(&before) {
			return Ok(());
		}
		let (copy, error) = if now == ours {
			let new = match beside(copy, target) {
				Ok(new) => new,
				Err((copy, error)) => return Err(Self::unrestored(copy, target, &error)),
			};
			match exchange(&self.path, target, ours.as_deref(), new, &before) {
				Ok(()) => return Ok(()),
				Err((Some(copy), error)) => (copy, error),
				// An edit came between, and the copy took its way back.
				Err((None, _)) => match again(target, &before) {
					Ok(copy) => (copy, edited()),
					Err(error) => return Err(error.context(format!("{}", edited()))),
				},
			}
		} else {
			(copy, edited())
		};
		Err(Self::unrestored(copy, target, &error))
	}

	/// Says where the text of `copy` is, which did not get back to `target`.
	fn unrestored(copy: TempPath, target: &Path, error: &anyhow::Error) -> anyhow::Error {
		match copy
			.keep()
			.map_err(Into::into)
			.and_then(|copy| keep(&copy, target, BEFORE))
		{
			Ok(kept) => anyhow!(
				"{} could not be put back ({error:#}); its text from before this change is in {}",
				target.display(),
				kept.display()
			),
			Err(problem) => problem.context(format!(
				"{} could not be put back ({error:#})",
				target.display()
			)),
		}
	}
}

/// Brings `copy` into the directory of `target`, which may be on another file
/// system.
fn beside(copy: TempPath, target: &Path) -> Result<TempPath, (TempPath, anyhow::Error)> {
	let dir = parent(target).unwrap_or(Path::new("."));
	if copy.parent() == Some(dir) {
		return Ok(copy);
	}
	let new = dir.join(format!("{PREFIX}{}-{}", process(), moment()));
	let placed = match TempPath::try_from_path(&new) {
		Ok(placed) => placed,
		Err(error) => return Err((copy, error.into())),
	};
	let failed = match copy.persist_noclobber(&new) {
		Ok(()) => return Ok(placed),
		Err(failed) => failed,
	};
	let _ = placed.keep();
	if failed.error.kind() != ErrorKind::CrossesDevices {
		return Err((failed.path, failed.error.into()));
	}
	let written = File::open(&failed.path)
		.map_err(anyhow::Error::from)
		.and_then(|old| {
			let bytes = fs::read(&failed.path)?;
			Ok(whole(dir, target, &bytes, Some(&old), 0o600)?
				.0
				.into_temp_path())
		});
	written.map_err(|error| (failed.path, error))
}

/// A new file with `bytes` beside `target`.
fn again(target: &Path, bytes: &[u8]) -> Result<TempPath> {
	Ok(whole(parent(target)?, target, bytes, None, 0o600)?
		.0
		.into_temp_path())
}

/// Keeps `file`, the only one left of a text of `target`, under a name that
/// ends in `suffix` and that nothing cleans up. Where no file can be renamed
/// it keeps the name it has, and is made read-only so that [`sweep`] leaves it
/// alone.
fn keep(file: &Path, target: &Path, suffix: &str) -> Result<PathBuf> {
	let name = target.file_name().unwrap_or_default();
	let dir = file.parent().unwrap_or(Path::new("."));
	for number in 1..100 {
		let mut name = name.to_os_string();
		name.push(suffix);
		if number > 1 {
			name.push(format!("-{number}"));
		}
		let kept = dir.join(name);
		match rename_with(file, &kept, libc::RENAME_NOREPLACE)
			.or_else(|error| no_clobber(error, file, &kept))
		{
			Ok(()) => return Ok(kept),
			Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
			Err(_) => break,
		}
	}
	let mode = fs::metadata(file)?.mode() & 0o555;
	fs::set_permissions(file, Permissions::from_mode(mode))
		.with_context(|| format!("keeping {}", file.display()))?;
	Ok(file.to_path_buf())
}

/// Writes `bytes` to a new file at `path`, or beside it if that name is taken,
/// and returns where they are.
///
/// # Errors
///
/// Fails when they cannot be written.
pub fn aside(path: &Path, bytes: &[u8]) -> Result<PathBuf> {
	for number in 1..100 {
		let mut name = path.as_os_str().to_os_string();
		if number > 1 {
			name.push(format!("-{number}"));
		}
		let path = PathBuf::from(name);
		if read(&path)?.is_none_or(|now| now == bytes) {
			write_own(&path, bytes)?;
			return Ok(path);
		}
	}
	bail!("{} and every name like it is taken", path.display())
}

/// Finishes what a killed process did to files in the directory of `path`, so
/// that an edit it held is there before the file is read. See [`notices`].
pub fn settle(path: &Path) {
	if let Ok(dir) = parent(&resolved(path)) {
		sweep(dir);
	}
}

/// Runs `write`, which may change `paths` and no other file, and puts all of
/// them back when it fails.
///
/// # Errors
///
/// The error of `write`, with the files that could not be put back.
pub fn together<T>(paths: &[PathBuf], write: impl FnOnce() -> Result<T>) -> Result<T> {
	let backups = paths
		.iter()
		.map(|path| Backup::take_if_writable(path))
		.collect::<Result<Vec<_>>>()?;
	write().map_err(|error| restored(backups, error))
}

/// Puts `backups` back, the last one first, and adds to `error` which ones
/// could not be.
#[must_use]
pub fn restored(backups: Vec<Backup>, error: anyhow::Error) -> anyhow::Error {
	let problems: Vec<String> = backups
		.into_iter()
		.rev()
		.filter_map(|backup| backup.restore().err())
		.map(|error| format!("{error:#}"))
		.collect();
	if problems.is_empty() {
		error
	} else {
		error.context(problems.join("\n"))
	}
}

#[cfg(test)]
mod tests {
	use std::cell::Cell;
	use std::os::fd::AsRawFd as _;
	use std::os::unix::fs::symlink;

	use super::*;

	type Hook = Box<dyn FnMut(&str)>;

	thread_local! {
		/// A process that does not run, which names carry instead of this one.
		pub(super) static KILLED: Cell<Option<u32>> = const { Cell::new(None) };
		static AT: RefCell<Option<Hook>> = const { RefCell::new(None) };
	}

	pub(super) fn step(moment: &str) {
		AT.with_borrow_mut(|at| {
			if let Some(at) = at {
				at(moment);
			}
		});
	}

	/// Runs `work` with `at` called at every moment of it.
	fn racing<T>(at: impl FnMut(&str) + 'static, work: impl FnOnce() -> T) -> T {
		AT.set(Some(Box::new(at)));
		let result = work();
		AT.set(None);
		result
	}

	fn entries(dir: &Path) -> Vec<String> {
		let mut names: Vec<String> = fs::read_dir(dir)
			.unwrap()
			.map(|entry| entry.unwrap().file_name().into_string().unwrap())
			.collect();
		names.sort();
		names
	}

	fn dead() -> u32 {
		let mut child = std::process::Command::new("true").spawn().unwrap();
		child.wait().unwrap();
		child.id()
	}

	/// The ways to save a file.
	#[derive(Debug, Clone, Copy)]
	enum Editor {
		InPlace,
		Renames,
		Links,
	}

	impl Editor {
		const ALL: [Self; 3] = [Self::InPlace, Self::Renames, Self::Links];

		fn save(self, file: &Path, text: &str) {
			let other = file.with_file_name(format!("other-{text}"));
			match self {
				Self::InPlace => fs::write(file, text).unwrap(),
				Self::Renames => {
					fs::write(&other, text).unwrap();
					fs::rename(&other, file).unwrap();
				}
				Self::Links => {
					let _ = fs::remove_file(file);
					fs::write(&other, text).unwrap();
					symlink(&other, file).unwrap();
				}
			}
		}
	}

	#[derive(Debug, Clone, Copy)]
	enum Work {
		Write,
		Create,
		Remove,
		Undo,
		UndoCreated,
	}

	impl Work {
		const ALL: [Self; 5] = [
			Self::Write,
			Self::Create,
			Self::Remove,
			Self::Undo,
			Self::UndoCreated,
		];

		/// Gets `file` ready, and returns what is to be raced.
		fn start(self, file: &Path) -> Box<dyn FnOnce() -> Result<()>> {
			let path = file.to_path_buf();
			if !matches!(self, Self::Create | Self::UndoCreated) {
				fs::write(file, "old").unwrap();
			}
			match self {
				Self::Write => Box::new(move || write(&path, Some(b"old"), "new")),
				Self::Create => Box::new(move || write(&path, None, "new")),
				Self::Remove => Box::new(move || remove(&path, b"old")),
				Self::Undo => {
					let backup = Backup::take(file).unwrap();
					write(file, Some(b"old"), "new").unwrap();
					Box::new(move || backup.restore())
				}
				Self::UndoCreated => {
					let backup = Backup::take(file).unwrap();
					write(file, None, "new").unwrap();
					Box::new(move || backup.restore())
				}
			}
		}
	}

	/// `text` is what the file holds, or in a file that `said` names. Nothing
	/// is left under a name that is hidden.
	fn is_kept(dir: &Path, text: &str, said: &str, context: &str) {
		let names = entries(dir);
		assert!(
			!names.iter().any(|name| name.starts_with('.')),
			"{context}: {names:?}"
		);
		let found = names.iter().any(|name| {
			let file = dir.join(name);
			!name.starts_with("other-")
				&& fs::read_to_string(&file).is_ok_and(|now| now == text)
				&& (name == "home.nix" || said.contains(&file.display().to_string()))
		});
		assert!(found, "{context}: {text} is lost; {names:?}; {said}");
	}

	#[test]
	fn an_edit_at_any_moment_of_any_change_is_kept() {
		for work in Work::ALL {
			for editor in Editor::ALL {
				for moment in ["look", "move", "moved", "give back"] {
					let context = format!("{work:?}, {editor:?}, {moment}");
					let dir = tempfile::tempdir().unwrap();
					let file = dir.path().join("home.nix");
					let run = work.start(&file);
					let edited = std::rc::Rc::new(Cell::new(false));
					let (seen, at) = (edited.clone(), file.clone());
					// To have something to give back, an edit comes before it.
					let first = moment == "give back";
					let mut one = !first;
					let result = racing(
						move |now| {
							if !one && now == "move" {
								one = true;
								editor.save(&at, "earlier");
							} else if one && !seen.get() && now == moment {
								seen.set(true);
								editor.save(&at, "edit");
							}
						},
						run,
					);
					let mut said = notices().join("\n");
					let failed = result.is_err();
					if let Err(error) = result {
						said.push_str(&format!("{error:#}"));
					}
					let created = matches!(work, Work::Create);
					assert!(edited.get() || first && created, "{context}");
					if edited.get() {
						is_kept(dir.path(), "edit", &said, &context);
						assert_eq!(fs::read_to_string(&file).unwrap(), "edit", "{context}");
					}
					if first {
						is_kept(dir.path(), "earlier", &said, &context);
					}
					// An edit after the exchange is one of the new text.
					assert!(failed || moment == "moved", "{context}: {said}");
				}
			}
		}
	}

	#[test]
	fn an_edit_that_a_killed_change_held_comes_back() {
		let dead = dead();
		for work in Work::ALL {
			for editor in Editor::ALL {
				for (edit, kill) in [
					("", "look"),
					("", "move"),
					("", "moved"),
					("move", "moved"),
					("move", "give back"),
				] {
					let context =
						format!("{work:?}, {editor:?}, edit at {edit:?}, killed at {kill}");
					let dir = tempfile::tempdir().unwrap();
					let file = dir.path().join("home.nix");
					let run = work.start(&file);
					let at = file.clone();
					let mut edited = false;
					KILLED.set(Some(dead));
					// The panic is the kill: nothing after it runs, but for what
					// `TempPath` drops, which is no edit.
					let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
						racing(
							move |now| {
								if now == edit && !edited {
									edited = true;
									editor.save(&at, "edit");
								}
								assert_ne!(now, kill);
							},
							run,
						)
					}));
					AT.set(None);
					KILLED.set(None);
					let created = matches!(work, Work::Create);
					// One that finds the edit first has nothing to give back.
					assert!(killed.is_err() || created && !edit.is_empty(), "{context}");
					// The next change in the directory cleans up.
					write(&dir.path().join("other.nix"), None, "text").unwrap();
					let said = notices().join("\n");
					if edit.is_empty() {
						let now = read(&file).unwrap();
						assert!(
							matches!(now.as_deref(), None | Some(b"old" | b"new")),
							"{context}"
						);
						assert!(said.is_empty(), "{context}: {said}");
					}
					if !edit.is_empty() {
						is_kept(dir.path(), "edit", &said, &context);
					}
				}
			}
		}
	}

	#[test]
	fn an_edit_after_a_killed_change_wins_and_the_one_it_held_is_named() {
		let dir = tempfile::tempdir().unwrap();
		let file = dir.path().join("home.nix");
		let held = Swap::new(&file, Some(b"old"), Some(b"new"));
		KILLED.set(Some(dead()));
		fs::write(held.at(dir.path()), "edit").unwrap();
		KILLED.set(None);
		fs::write(&file, "later").unwrap();
		write(&dir.path().join("other.nix"), None, "text").unwrap();
		let said = notices().join("\n");
		is_kept(dir.path(), "edit", &said, "held");
		assert_eq!(fs::read_to_string(&file).unwrap(), "later");
	}

	#[test]
	fn a_text_that_is_not_what_the_caller_read_stays() {
		let dir = tempfile::tempdir().unwrap();
		let file = dir.path().join("home.nix");
		for (now, before) in [
			(Some("edit"), Some("old")),
			(Some("edit"), None),
			(None, Some("old")),
		] {
			let _ = fs::remove_file(&file);
			if let Some(now) = now {
				fs::write(&file, now).unwrap();
			}
			let said = write(&file, before.map(str::as_bytes), "new")
				.unwrap_err()
				.to_string();
			assert!(said.contains("run it again"), "{said}");
			assert_eq!(read(&file).unwrap().as_deref(), now.map(str::as_bytes));
			assert_eq!(entries(dir.path()).len(), usize::from(now.is_some()));
		}
	}

	#[test]
	fn undoing_leaves_what_this_process_did_not_change() {
		let dir = tempfile::tempdir().unwrap();
		let file = dir.path().join("home.nix");
		fs::write(&file, "old").unwrap();
		let backup = Backup::take(&file).unwrap();
		fs::write(&file, "edit").unwrap();
		backup.restore().unwrap();
		assert_eq!(fs::read_to_string(&file).unwrap(), "edit");
		// A program that was run to write it counts as this process.
		let backup = Backup::take(&file).unwrap();
		fs::write(&file, "program").unwrap();
		adopt([file.as_path()]);
		backup.restore().unwrap();
		assert_eq!(fs::read_to_string(&file).unwrap(), "edit");
		assert_eq!(entries(dir.path()), ["home.nix"]);
	}

	#[test]
	fn a_link_is_removed_and_the_file_it_names_stays() {
		let dir = tempfile::tempdir().unwrap();
		let [file, link] = ["file", "link"].map(|name| dir.path().join(name));
		fs::write(&file, "text").unwrap();
		symlink("file", &link).unwrap();
		remove(&link, b"text").unwrap();
		assert_eq!(entries(dir.path()), ["file"]);
	}

	/// An access list, without its version, with `entries` as tag and rights.
	fn list(entries: &[(u16, u8, u32)]) -> Vec<u8> {
		let mut list = 2_u32.to_le_bytes().to_vec();
		for (tag, rights, id) in entries {
			list.extend(tag.to_le_bytes());
			list.extend([*rights, 0]);
			list.extend(id.to_le_bytes());
		}
		list
	}

	#[test]
	fn a_replacement_in_another_group_lets_nobody_do_more() {
		for (mode, narrow) in [
			(0o664, 0o644),
			(0o640, 0o600),
			// Members of the old group are everyone now.
			(0o604, 0o600),
			(0o2775, 0o755),
		] {
			assert_eq!(access::narrowed(mode, None), Some(narrow), "{mode:o}");
		}
		const NOBODY: u32 = u32::MAX;
		let mut now = list(&[
			(1, 6, NOBODY),
			(2, 6, 12),
			(4, 6, NOBODY),
			(8, 0, 34),
			(0x10, 6, NOBODY),
			(0x20, 4, NOBODY),
		]);
		assert_eq!(access::narrowed(0o664, Some(&mut now)), Some(0o664));
		// The named user keeps the rights, and so does the mask.
		assert_eq!(
			now,
			list(&[
				(1, 6, NOBODY),
				(2, 6, 12),
				(4, 0, NOBODY),
				(8, 0, 34),
				(0x10, 6, NOBODY),
				(0x20, 4, NOBODY),
			])
		);
		assert_eq!(access::narrowed(0o664, Some(&mut vec![9; 12])), None);
	}

	#[test]
	fn a_replacement_does_not_take_the_access_list_of_its_directory() {
		const NOBODY: u32 = u32::MAX;
		let dir = tempfile::tempdir().unwrap();
		let file = dir.path().join("home.nix");
		fs::write(&file, "old").unwrap();
		fs::set_permissions(&file, Permissions::from_mode(0o664)).unwrap();
		let default = list(&[
			(1, 7, NOBODY),
			(2, 7, 12),
			(4, 5, NOBODY),
			(0x10, 7, NOBODY),
			(0x20, 5, NOBODY),
		]);
		let handle = File::open(dir.path()).unwrap();
		// SAFETY: the descriptor is open, the name ends with a zero byte, and
		// the value has the length given.
		let set = unsafe {
			libc::fsetxattr(
				handle.as_raw_fd(),
				c"system.posix_acl_default".as_ptr(),
				default.as_ptr().cast(),
				default.len(),
				0,
			)
		};
		if set != 0 {
			return;
		}
		write(&file, Some(b"old"), "new").unwrap();
		let handle = File::open(&file).unwrap();
		assert_eq!(
			access::attribute(&handle, access::LIST).unwrap(),
			None,
			"the directory's list is on the file"
		);
		assert_eq!(handle.metadata().unwrap().mode() & 0o7777, 0o664);
	}

	#[test]
	fn a_directory_that_takes_no_new_file_is_named() {
		let dir = tempfile::tempdir().unwrap();
		let file = dir.path().join("home.nix");
		fs::write(&file, "old").unwrap();
		fs::set_permissions(dir.path(), Permissions::from_mode(0o555)).unwrap();
		let result = write(&file, Some(b"old"), "new");
		fs::set_permissions(dir.path(), Permissions::from_mode(0o755)).unwrap();
		// Root may write there.
		if let Err(error) = result {
			let said = format!("{error:#}");
			assert!(said.contains("may not create files in"), "{said}");
			assert_eq!(said.matches("home.nix").count(), 1, "{said}");
		}
	}

	#[test]
	fn a_replaced_file_keeps_its_links_mode_and_attributes() {
		let dir = tempfile::tempdir().unwrap();
		let at = |name: &str| dir.path().join(name);
		fs::create_dir(at("real")).unwrap();
		fs::write(at("real/home.nix"), "old").unwrap();
		fs::set_permissions(at("real/home.nix"), Permissions::from_mode(0o640)).unwrap();
		symlink("real/home.nix", at("inner")).unwrap();
		symlink(at("inner"), at("home.nix")).unwrap();
		let file = File::open(at("real/home.nix")).unwrap();
		// SAFETY: the descriptor is open and both strings end with a zero byte.
		let marked = unsafe {
			libc::fsetxattr(
				file.as_raw_fd(),
				c"user.note".as_ptr(),
				c"kept".as_ptr().cast(),
				4,
				0,
			)
		} == 0;
		write(&at("home.nix"), Some(b"old"), "new").unwrap();
		assert_eq!(fs::read_to_string(at("real/home.nix")).unwrap(), "new");
		assert!(at("home.nix").symlink_metadata().unwrap().is_symlink());
		assert!(at("inner").symlink_metadata().unwrap().is_symlink());
		let metadata = fs::metadata(at("home.nix")).unwrap();
		assert_eq!(metadata.mode() & 0o7777, 0o640);
		if marked {
			let mut value = [0_u8; 8];
			let file = File::open(at("home.nix")).unwrap();
			// SAFETY: as above, and the buffer has the length given.
			let size = unsafe {
				libc::fgetxattr(
					file.as_raw_fd(),
					c"user.note".as_ptr(),
					value.as_mut_ptr().cast(),
					value.len(),
				)
			};
			assert_eq!((size, &value[..4]), (4, &b"kept"[..]));
		}

		// A link to a file that does not exist yet creates that file.
		symlink("real/later.nix", at("later.nix")).unwrap();
		write(&at("later.nix"), None, "made").unwrap();
		assert_eq!(fs::read_to_string(at("real/later.nix")).unwrap(), "made");
		assert_eq!(entries(&at("real")), ["home.nix", "later.nix"]);
	}

	#[test]
	fn what_cannot_be_replaced_safely_is_refused() {
		let dir = tempfile::tempdir().unwrap();
		let at = |name: &str| dir.path().join(name);
		fs::write(at("one"), "old").unwrap();
		fs::hard_link(at("one"), at("two")).unwrap();
		let said = format!("{:#}", write(&at("one"), Some(b"old"), "new").unwrap_err());
		assert!(said.contains("hard link"), "{said}");
		fs::remove_file(at("two")).unwrap();
		fs::set_permissions(at("one"), Permissions::from_mode(0o444)).unwrap();
		// Root may write to a read-only file.
		if OpenOptions::new().write(true).open(at("one")).is_err() {
			let said = format!("{:#}", write(&at("one"), Some(b"old"), "new").unwrap_err());
			assert!(said.contains("chmod u+w"), "{said}");
			assert_eq!(fs::read_to_string(at("one")).unwrap(), "old");
			// It cannot change, so a change around it needs no copy.
			assert!(Backup::take(&at("one")).is_err());
			Backup::take_if_writable(&at("one"))
				.unwrap()
				.restore()
				.unwrap();
		}
		assert_eq!(entries(dir.path()), ["one"]);
	}

	#[test]
	fn a_refusal_names_the_file_that_the_user_knows_and_what_to_do() {
		if access::user() == 0 {
			return;
		}
		let dir = tempfile::tempdir().unwrap();
		let at = |name: &str| dir.path().join(name);
		fs::create_dir(at("closed")).unwrap();
		fs::write(at("closed/real.nix"), "old").unwrap();
		symlink("closed/real.nix", at("home.nix")).unwrap();
		assert!(check(&at("home.nix")).is_ok());
		let mode = |mode| {
			fs::set_permissions(at("closed"), Permissions::from_mode(mode)).unwrap();
		};
		mode(0o555);
		for said in [
			check(&at("home.nix")),
			write(&at("home.nix"), Some(b"old"), "new"),
		] {
			let said = format!("{:#}", said.unwrap_err());
			assert!(
				said.contains(&at("home.nix").display().to_string()),
				"{said}"
			);
			assert!(
				said.contains("write permission on that directory"),
				"{said}"
			);
		}
		// Neither can a new file be made there, nor one be removed.
		assert!(check(&at("closed/flake.lock")).is_err());
		assert!(remove(&at("closed/real.nix"), b"old").is_err());
		mode(0o755);
		assert_eq!(fs::read(at("closed/real.nix")).unwrap(), b"old");
		assert!(check(&at("closed/flake.lock")).is_ok());

		let program = fs::read_dir("/nix/store").ok().and_then(|mut store| {
			store.find_map(|entry| {
				let path = entry.ok()?.path();
				(path.is_file() && fs::metadata(&path).ok()?.nlink() == 1).then_some(path)
			})
		});
		if let Some(program) = program {
			symlink(program, at("stored.nix")).unwrap();
			let said = format!("{:#}", check(&at("stored.nix")).unwrap_err());
			assert!(said.contains("in the Nix store"), "{said}");
			assert!(said.contains("stored.nix"), "{said}");
		}
	}

	#[test]
	fn a_file_of_another_user_becomes_the_one_of_who_changes_it() {
		let user = access::user();
		if user == 0 {
			return;
		}
		let dir = tempfile::tempdir().unwrap();
		let at = |name: &str| dir.path().join(name);
		let group = fs::metadata(dir.path()).unwrap().gid();
		for (mode, wanted) in [(0o664, 0o664), (0o4464, 0o664), (0o066, 0o666)] {
			fs::write(at("old"), "old").unwrap();
			let old = File::open(at("old")).unwrap();
			let new = File::create(at("new")).unwrap();
			fs::set_permissions(at("old"), Permissions::from_mode(mode)).unwrap();
			let Ok(Some(said)) = access::like_of(user + 1, &old, &new, &at("old")) else {
				panic!("nothing was said");
			};
			assert!(
				said.contains(&format!("belongs to user {user} now")),
				"{said}"
			);
			assert!(said.contains(&format!("User {}", user + 1)), "{said}");
			let metadata = new.metadata().unwrap();
			assert_eq!(metadata.mode() & 0o7777, wanted, "{mode:o}");
			assert_eq!((metadata.uid(), metadata.gid()), (user, group));
			fs::remove_file(at("old")).unwrap();
		}
	}

	#[test]
	fn an_edit_is_told_from_other_errors() {
		let dir = tempfile::tempdir().unwrap();
		let main = dir.path().join("home.nix");
		fs::write(&main, "edited").unwrap();
		let error = write(&main, Some(b"old"), "new").unwrap_err();
		assert!(error.context("around it").is::<Edited>());
	}

	#[test]
	fn a_failed_change_leaves_no_file_or_directory_behind() {
		let dir = tempfile::tempdir().unwrap();
		let at = |name: &str| dir.path().join(name);
		fs::write(at("main"), "old").unwrap();
		let paths = [at("main"), at("new/deep/module")];
		let error = together(&paths, || -> Result<()> {
			write(&paths[0], Some(b"old"), "new")?;
			write(&paths[1], None, "new")?;
			bail!("the last step")
		})
		.unwrap_err();
		assert_eq!(format!("{error:#}"), "the last step");
		assert_eq!(fs::read_to_string(at("main")).unwrap(), "old");
		assert_eq!(entries(dir.path()), ["main"]);

		// A write that fails takes its own directories back.
		fs::write(at("file"), "").unwrap();
		assert!(write(&at("file/below"), None, "x").is_err());
		assert_eq!(entries(dir.path()), ["file", "main"]);
	}

	#[test]
	fn a_text_that_cannot_be_put_back_is_kept_and_named() {
		let dir = tempfile::tempdir().unwrap();
		let main = dir.path().join("home.nix");
		// The second time, the name of the first is taken.
		for (text, name) in [("old", "before"), ("older", "before-2")] {
			fs::write(&main, text).unwrap();
			let backup = Backup::take(&main).unwrap();
			remove(&main, text.as_bytes()).unwrap();
			// A directory in its place cannot be replaced by a file.
			fs::create_dir(&main).unwrap();
			let said = format!("{:#}", backup.restore().unwrap_err());
			fs::remove_dir(&main).unwrap();
			let kept = dir.path().join(format!("home.nix.noxios-settings-{name}"));
			assert!(
				said.ends_with(&format!("is in {}", kept.display())),
				"{said}"
			);
			assert_eq!(fs::read_to_string(kept).unwrap(), text);
		}
	}

	#[test]
	fn what_a_killed_process_left_is_removed_by_the_next_write() {
		let dir = tempfile::tempdir().unwrap();
		let dead = format!("{PREFIX}{}-abc", dead());
		let alive = format!("{PREFIX}{}-abc", std::process::id());
		for name in [&dead, &alive] {
			fs::write(dir.path().join(name), "").unwrap();
		}
		// One that was kept because it could not be renamed is no leftover.
		let kept = format!("{dead}-kept");
		fs::write(dir.path().join(&kept), "old").unwrap();
		fs::set_permissions(dir.path().join(&kept), Permissions::from_mode(0o444)).unwrap();
		write(&dir.path().join("home.nix"), None, "new").unwrap();
		let mut left = [alive.as_str(), kept.as_str(), "home.nix"];
		left.sort_unstable();
		assert_eq!(entries(dir.path()), left);
	}
}
