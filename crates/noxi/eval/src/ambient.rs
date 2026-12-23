//! Reports what an evaluation takes from the machine it runs on rather than
//! from its own sources: lookup path entries, environment variables, the
//! current system and time, registry lookups, unlocked fetches and files
//! outside the store. `noxi inputs ambient` installs the observer in a child
//! process. Without one, each hook is a single load of an unset cell, and the
//! evaluator's own values stay as they are.

use std::ffi::OsStr;
use std::path::Path;
use std::sync::OnceLock;

/// One use of something ambient.
#[derive(Debug)]
pub enum Ambient<'a> {
	/// `<path>` or `builtins.findFile` searched the lookup path. `tried` are
	/// the entries whose prefix matched, in order; `found` is the entry that
	/// had the file, and `resolved` where it was.
	Lookup {
		path: &'a str,
		tried: &'a [String],
		found: Option<&'a str>,
		resolved: Result<&'a Path, &'a str>,
	},
	/// An environment variable was asked for. `hidden` means the
	/// evaluation's rules answered without looking at the environment.
	Env {
		name: &'a OsStr,
		value: Option<&'a OsStr>,
		hidden: bool,
	},
	/// A builtin whose value comes from the host was forced.
	Builtin { name: &'a str, value: &'a str },
	/// An indirect flake reference was rewritten through the registries.
	Registry {
		original: &'a str,
		resolved: &'a str,
		/// The registry whose entry matched first, such as `user`.
		registry: Option<&'a str>,
	},
	/// A source was fetched. `locked` says whether the request pinned it,
	/// and `local` is where it is on this machine, if it is.
	Fetch {
		what: &'a str,
		input: &'a str,
		local: Option<&'a Path>,
		locked: bool,
		result: Option<&'a str>,
	},
	/// A file outside the store was looked at. `found` is whether it existed.
	File {
		op: &'static str,
		path: &'a Path,
		found: bool,
	},
}

pub type Observer = Box<dyn Fn(Ambient<'_>) + Send + Sync>;

static OBSERVER: OnceLock<Observer> = OnceLock::new();

/// Report this process's ambient uses to `observer`. Only the first call has
/// an effect.
pub fn observe(observer: Observer) {
	let _ = OBSERVER.set(observer);
}

/// The observer, if this process records.
#[inline]
pub fn observer() -> Option<&'static Observer> {
	OBSERVER.get()
}
