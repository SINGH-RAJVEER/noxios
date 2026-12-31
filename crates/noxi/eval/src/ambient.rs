//! Reports what an evaluation takes from the machine it runs on rather than
//! from its own sources: lookup path entries, environment variables, the
//! current system and time, registry lookups, unlocked fetches and files
//! outside the store. `noxi inputs ambient` installs the observer in a child
//! process. Without one, each hook is a load of an unset cell: what an event
//! says is worked out only for an observer, and the evaluator's own values
//! stay as they are.

use std::cell::Cell;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::OnceLock;

use crate::FileType;

/// What the evaluation saw of a file.
#[derive(Debug)]
pub enum Seen<'a> {
	/// There is no such file, as far as the evaluation can tell.
	Missing,
	/// Looking at it failed for another reason, such as its permissions.
	Failed,
	/// It exists.
	Exists,
	/// It is of this type.
	Type(&'a FileType),
	/// Its contents were read, and were these, unless reading them failed.
	Contents(Option<&'a [u8]>),
	/// A directory with these entries.
	Entries(&'a [(bytes::Bytes, FileType)]),
	/// It was copied to this store path, which its contents determine.
	Copied(&'a Path),
	/// It is a link or is reached through one, and this is where it led.
	Link(&'a Path),
}

impl Seen<'_> {
	/// What an error says about the file.
	pub fn error(error: &std::io::Error) -> Self {
		if error.kind() == std::io::ErrorKind::NotFound {
			Self::Missing
		} else {
			Self::Failed
		}
	}
}

thread_local! {
	static SEARCHING: Cell<bool> = const { Cell::new(false) };
}

/// Whether a lookup is searching its entries. The files it looks at are not
/// uses of their own: the event of the lookup says what came of them.
pub fn searching() -> bool {
	SEARCHING.get()
}

/// Run the search of a lookup that is being observed.
pub(crate) fn search<T>(search: impl FnOnce() -> T) -> T {
	let before = SEARCHING.replace(true);
	let result = search();
	SEARCHING.set(before);
	result
}

/// One use of something ambient.
#[derive(Debug)]
pub enum Ambient<'a> {
	/// `<path>` or `builtins.findFile` searched the lookup path. `tried` are
	/// the entries whose prefix matched, in order; `found` is the entry that
	/// had the file, and `resolved` where it was. `tree` is the file or
	/// directory of that entry that `path` is in.
	Lookup {
		path: &'a str,
		tried: &'a [String],
		found: Option<&'a str>,
		tree: Option<&'a Path>,
		resolved: Result<&'a Path, &'a str>,
		/// Whether the lookup failed only because no entry has the file.
		missing: bool,
	},
	/// The entries of the lookup path that the evaluation started with.
	LookupPath { entries: &'a [String] },
	/// An environment variable was asked for. `hidden` means the
	/// evaluation's rules answered without looking at the environment.
	Env {
		name: &'a OsStr,
		value: Option<&'a OsStr>,
		hidden: bool,
	},
	/// A builtin whose value comes from the host was forced.
	Builtin { name: &'a str, value: &'a str },
	/// An indirect flake reference was rewritten through the registries. The
	/// texts of this and of a fetch are as they were given, so they can hold
	/// credentials.
	Registry {
		original: &'a str,
		resolved: &'a str,
		/// The registry whose entry matched first, such as `user`.
		registry: Option<&'a str>,
		/// The directory of the flake, if the entry names one.
		dir: Option<&'a str>,
	},
	/// A source was fetched. `locked` says whether the request pinned it,
	/// and `local` is where it is on this machine, if it is.
	Fetch {
		what: &'a str,
		input: &'a str,
		local: Option<&'a Path>,
		locked: bool,
		result: Option<&'a str>,
		/// The store path that the evaluation reads it at.
		tree: &'a Path,
		/// What else the evaluation can learn of it, such as its revision
		/// and the time of the last change, as JSON.
		facts: &'a str,
	},
	/// Something starts that can bring in what is not in the sources, before
	/// the event that says what came of it, or without one if it fails:
	/// `fetch`, of `local` if that is on this machine, `build`, or `filter`,
	/// which gives the names below a directory to a function.
	Begins {
		what: &'static str,
		local: Option<&'a Path>,
	},
	/// A file was looked at. `real` is where it is on this machine, which is
	/// another path for the files of a store with another root and for
	/// fetched sources.
	File {
		op: &'static str,
		path: &'a Path,
		real: &'a Path,
		seen: Seen<'a>,
	},
	/// One question to the filesystem and its answer, below what the other
	/// events say. Only an observer of [`observe_probes`] gets these.
	Probe { path: &'a Path, probe: Probe<'a> },
	/// The store said something of this store path, or was given it. Only an
	/// observer of [`observe_probes`] gets these.
	Stored { path: &'a str, said: Stored<'a> },
	/// Something that a stored result could not repeat, such as a message.
	/// Only an observer of [`observe_probes`] gets these.
	Effect(&'static str),
}

/// Tell the observer about a file that a part of noxi reads for the
/// evaluation, but not through its input and output. `path` is absolute.
pub fn reads(op: &'static str, path: &Path, result: &std::io::Result<Vec<u8>>) {
	if let Some(observer) = observer() {
		observer(Ambient::File {
			op,
			path,
			real: path,
			seen: match result {
				Ok(contents) => Seen::Contents(Some(contents)),
				Err(error) => Seen::error(error),
			},
		});
	}
}

/// One question to the filesystem and what it said. An evaluation that gets
/// the same answers to all of them, and to the environment, has the same
/// result.
#[derive(Debug)]
pub enum Probe<'a> {
	/// `lstat`: the type, and whether the owner may execute it.
	Kind(Result<(FileType, bool), &'a std::io::Error>),
	/// `realpath`.
	Real(Result<&'a Path, &'a std::io::Error>),
	/// `readlink`.
	Link(Result<&'a Path, &'a std::io::Error>),
	/// The whole contents, with links followed.
	Contents(Result<&'a [u8], &'a std::io::Error>),
	/// The names in a directory.
	Names(Result<&'a [std::ffi::OsString], &'a std::io::Error>),
	/// The names in a directory with their types.
	Entries(Result<&'a [(bytes::Bytes, FileType)], &'a std::io::Error>),
}

/// What an evaluation and its store have to do with a store path.
#[derive(Clone, Copy, Debug)]
pub enum Stored<'a> {
	/// The path was asked for, and is valid.
	Valid,
	/// The references of the path were asked for: these, or none if it is not
	/// valid.
	References(Option<&'a [String]>),
	/// The evaluation made sure that the path is there: it has what the path
	/// says, so another evaluation would add it if it were not.
	Made,
}

pub type Observer = Box<dyn Fn(Ambient<'_>) + Send + Sync>;

static OBSERVER: OnceLock<Observer> = OnceLock::new();
static PROBES: OnceLock<()> = OnceLock::new();

/// Tell the observer that `what` starts.
pub fn begins(what: &'static str, local: impl FnOnce() -> Option<std::path::PathBuf>) {
	if let Some(observer) = observer() {
		observer(Ambient::Begins {
			what,
			local: local().as_deref(),
		});
	}
}

/// Report this process's ambient uses to `observer`. Only the first call has
/// an effect.
pub fn observe(observer: Observer) {
	let _ = OBSERVER.set(observer);
}

/// Report this process's ambient uses to `observer`, with each question to the
/// filesystem and each effect. Says whether this was the first observer.
pub fn observe_probes(observer: Observer) -> bool {
	let first = OBSERVER.set(observer).is_ok();
	if first {
		let _ = PROBES.set(());
	}
	first
}

/// The observer, if it asked for probes and effects.
#[inline]
pub fn prober() -> Option<&'static Observer> {
	PROBES.get().and_then(|()| OBSERVER.get())
}

/// Tell the observer of probes about an effect.
#[inline]
pub fn effect(what: &'static str) {
	if let Some(observer) = prober() {
		observer(Ambient::Effect(what));
	}
}

/// Tell the observer of probes about a store path.
#[inline]
pub fn stored(path: impl FnOnce() -> String, said: Stored<'_>) {
	if let Some(observer) = prober() {
		observer(Ambient::Stored {
			path: &path(),
			said,
		});
	}
}

/// The observer, if this process records.
#[inline]
pub fn observer() -> Option<&'static Observer> {
	OBSERVER.get()
}

/// Questions to the filesystem that the observer of probes hears of. Without
/// one they are the calls they are named after.
#[cfg(feature = "impure")]
pub mod probed {
	use std::ffi::OsString;
	use std::fs::Metadata;
	use std::io::{self, Read};
	use std::os::unix::fs::PermissionsExt;
	use std::path::{Path, PathBuf};

	use super::{Ambient, Probe, prober};

	/// Say what the answer to a question about `path` was.
	pub fn tell(path: &Path, probe: Probe<'_>) {
		if let Some(observer) = prober() {
			observer(Ambient::Probe { path, probe });
		}
	}

	#[inline]
	pub fn symlink_metadata(path: &Path) -> io::Result<Metadata> {
		let result = std::fs::symlink_metadata(path);
		if prober().is_some() {
			tell(
				path,
				Probe::Kind(result.as_ref().map(|metadata| {
					(
						metadata.file_type().into(),
						metadata.permissions().mode() & 0o100 != 0,
					)
				})),
			);
		}
		result
	}

	#[inline]
	pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
		let result = std::fs::canonicalize(path);
		if prober().is_some() {
			tell(path, Probe::Real(result.as_ref().map(PathBuf::as_path)));
		}
		result
	}

	#[inline]
	pub fn read_link(path: &Path) -> io::Result<PathBuf> {
		let result = std::fs::read_link(path);
		if prober().is_some() {
			tell(path, Probe::Link(result.as_ref().map(PathBuf::as_path)));
		}
		result
	}

	/// The names in the directory `path`.
	pub fn names(path: &Path) -> io::Result<Vec<OsString>> {
		let result = std::fs::read_dir(path).and_then(|entries| {
			entries
				.map(|entry| entry.map(|entry| entry.file_name()))
				.collect::<io::Result<Vec<_>>>()
		});
		if prober().is_some() {
			tell(path, Probe::Names(result.as_deref()));
		}
		result
	}

	/// The whole file, if there is an observer of probes: reading it in parts
	/// could not say what the reader got.
	pub fn read(path: &Path) -> Option<io::Result<Vec<u8>>> {
		prober()?;
		let mut bytes = Vec::new();
		let result = std::fs::File::open(path)
			.and_then(|mut file| file.read_to_end(&mut bytes))
			.map(|_| bytes);
		tell(path, Probe::Contents(result.as_deref()));
		Some(result)
	}
}
