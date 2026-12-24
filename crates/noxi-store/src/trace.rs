//! A record of what one command asks its stores and the network for, which
//! `noxi offline check` reads. Nothing is recorded, and no request is looked
//! at, unless [`start`] was called.
use std::collections::BTreeSet;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use nix_compat::store_path::StorePath;
use serde_json::{Value, json};

use crate::{DerivedPath, Error, Result, Store};

struct Recorder {
	file: Mutex<File>,
	/// Whether to fail requests that need something from the network.
	offline: bool,
	/// Whether to stop before replacing the process with a program.
	prepare: bool,
	paths: Mutex<Paths>,
}

/// The store paths this process has dealt with.
#[derive(Default)]
struct Paths {
	/// What it makes from what it has, and would make again.
	made: BTreeSet<StorePath>,
	/// What it found in the store and read.
	used: BTreeSet<StorePath>,
}

static RECORDER: OnceLock<Recorder> = OnceLock::new();

/// Record this process's requests in `file`, one JSON object a line.
pub fn start(file: File, offline: bool, prepare: bool) {
	let _ = RECORDER.set(Recorder {
		file: Mutex::new(file),
		offline,
		prepare,
		paths: Mutex::default(),
	});
}

/// Whether requests are recorded, for callers whose evidence takes work.
pub fn recording() -> bool {
	RECORDER.get().is_some()
}

/// Record what `value` returns.
pub fn event(value: impl FnOnce() -> Value) {
	if let Some(recorder) = RECORDER.get() {
		let line = format!("{}\n", value());
		if let Ok(mut file) = recorder.file.lock() {
			// A line that is lost is an event the reader misses, so say so.
			if let Err(error) = file.write_all(line.as_bytes()) {
				eprintln!("error: recording a request: {error}");
			}
		}
	}
}

/// A source that was fetched, or was not.
pub struct Source<'a> {
	pub name: String,
	/// Whether it is a single file.
	pub file: bool,
	/// Whether it was read from files of the user, which are still there.
	pub local: bool,
	/// Whether its address is a place on this host, which needs no network.
	pub on_host: bool,
	/// Whether it was there, but was not what was asked for.
	pub rejected: bool,
	/// Where it is, or why it is not there.
	pub root: std::result::Result<&'a Path, String>,
}

/// Record a source.
pub fn source<'a>(source: impl FnOnce() -> Source<'a>) {
	event(|| {
		let source = source();
		let (root, error) = match source.root {
			Ok(root) => (Some(root), None),
			Err(error) => (None, Some(error)),
		};
		json!({
			"event": "source",
			"name": source.name,
			"file": source.file,
			"local": source.local,
			"onHost": source.on_host,
			"rejected": source.rejected,
			"root": root,
			"error": error,
		})
	});
}

/// Note that this process made `path` from what it has: text of its own or a
/// copy of a source. Reading it later needs nothing that was there before.
pub fn made(path: &StorePath) {
	if let Some(recorder) = RECORDER.get()
		&& let Ok(mut paths) = recorder.paths.lock()
	{
		paths.made.insert(path.clone());
	}
}

/// Record that this process read `path`, which it found in the store.
pub fn used(path: &StorePath) {
	let Some(recorder) = RECORDER.get() else {
		return;
	};
	let new = recorder
		.paths
		.lock()
		.is_ok_and(|mut paths| !paths.made.contains(path) && paths.used.insert(path.clone()));
	if new {
		event(|| json!({"event": "used", "path": path.to_absolute_path()}));
	}
}

/// Record that this process read the file `path`, if that is in the store.
pub fn read(path: &Path) {
	if recording()
		&& let Ok((path, _)) = StorePath::from_absolute_path_full(path)
	{
		used(&path);
	}
}

/// Whether the command should stop here instead of starting a program.
pub fn stops_before_program() -> bool {
	RECORDER.get().is_some_and(|recorder| recorder.prepare)
}

/// Record that `paths` are to be realised. Without a network, fail if that
/// needs one: when a source is missing, or when a daemon, whose network this
/// process cannot take away, would have to do anything at all.
pub fn realising(store: &dyn Store, paths: &[DerivedPath]) -> Result<()> {
	let Some(recorder) = RECORDER.get() else {
		return Ok(());
	};
	let missing = store.query_missing(paths)?;
	let mut sources = Vec::new();
	for drv in &missing.will_build {
		if store.read_build_derivation(drv)?.is_fixed() {
			sources.push(drv);
		}
	}
	let here = store.local_store().is_some();
	let refusal = if !recorder.offline {
		None
	} else if !sources.is_empty() {
		Some(format!(
			"{} fixed-output derivations are not in the store and would have to be fetched",
			sources.len()
		))
	} else if !here && !(missing.will_build.is_empty() && missing.will_substitute.is_empty()) {
		Some(format!(
			"{} store paths are missing, and a daemon with its own network would provide them",
			missing.will_build.len() + missing.will_substitute.len()
		))
	} else {
		None
	};
	let absolute = |path: &StorePath| path.to_absolute_path();
	event(|| {
		json!({
			"event": "realise",
			"paths": paths.iter().map(|path| match path {
				DerivedPath::Opaque(path) => json!({"path": absolute(path)}),
				DerivedPath::Built { drv, outputs } => json!({"drvPath": absolute(drv), "outputs": outputs}),
			}).collect::<Vec<_>>(),
			"build": missing.will_build.iter().map(absolute).collect::<Vec<_>>(),
			"substitute": missing.will_substitute.iter().map(absolute).collect::<Vec<_>>(),
			"unknown": missing.unknown.iter().map(absolute).collect::<Vec<_>>(),
			"sources": sources.iter().map(|drv| absolute(drv)).collect::<Vec<_>>(),
			"refused": refusal.is_some(),
			// Whether this process builds, and so records each builder.
			"here": here,
		})
	});
	refusal.map_or(Ok(()), |message| Err(Error::Other(message)))
}
