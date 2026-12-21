//! A record of what one command asks its stores and the network for, which
//! `noxi offline check` reads. Nothing is recorded, and no request is looked
//! at, unless [`start`] was called.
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
}

static RECORDER: OnceLock<Recorder> = OnceLock::new();

/// Record this process's requests in `file`, one JSON object a line.
pub fn start(file: File, offline: bool, prepare: bool) {
	let _ = RECORDER.set(Recorder {
		file: Mutex::new(file),
		offline,
		prepare,
	});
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

/// Record a source that was fetched and is at `root`, or the reason it was
/// not. `file` is for single files, `local` for sources of the user.
pub fn source(
	name: impl FnOnce() -> String,
	file: bool,
	local: impl FnOnce() -> bool,
	root: std::result::Result<&Path, String>,
) {
	event(|| {
		let (root, error) = match root {
			Ok(root) => (Some(root), None),
			Err(error) => (None, Some(error)),
		};
		json!({"event": "source", "name": name(), "file": file, "local": local(), "root": root, "error": error})
	});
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
		})
	});
	refusal.map_or(Ok(()), |message| Err(Error::Other(message)))
}
