//! A record of what one command asks its stores and the network for, which
//! `noxi offline check` reads. Nothing is recorded, and no request is looked
//! at, unless [`start`] was called.
use std::collections::BTreeSet;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use nix_compat::store_path::StorePath;
use serde_json::{Value, json};

use crate::{BuildMode, DerivedPath, Error, Result, Store};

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
	/// What a store was asked about and had.
	looked: BTreeSet<StorePath>,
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
	let Some(recorder) = RECORDER.get() else {
		return;
	};
	// It may have looked whether the path is there first.
	let looked = recorder
		.paths
		.lock()
		.is_ok_and(|mut paths| paths.made.insert(path.clone()) && paths.looked.contains(path));
	if looked {
		event(|| json!({"event": "made", "path": path.to_absolute_path()}));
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

/// Note that a store of this process was asked about `path` and has it. What
/// a command was seen to look at and nothing else accounts for is taken for
/// something it used.
pub fn looked(path: &StorePath) {
	let Some(recorder) = RECORDER.get() else {
		return;
	};
	let new = recorder.paths.lock().is_ok_and(|mut paths| {
		!paths.made.contains(path)
			&& !paths.used.contains(path)
			&& paths.looked.insert(path.clone())
	});
	if new {
		event(|| json!({"event": "looked", "path": path.to_absolute_path()}));
	}
}

/// A request to realise paths that is recorded. How it ended is too: as a
/// failure, if it is dropped before [`Request::ended`].
#[must_use]
pub struct Request {
	id: Option<usize>,
	paths: Vec<DerivedPath>,
}

impl Request {
	/// Record the end of the request, with the paths of the outputs in `store`
	/// that it was for.
	pub fn ended(mut self, store: &dyn Store, succeeded: bool) {
		let Some(id) = self.id.take() else {
			return;
		};
		let mut outputs = serde_json::Map::new();
		for path in &self.paths {
			let DerivedPath::Built {
				drv,
				outputs: names,
			} = path
			else {
				continue;
			};
			// The outputs of an impure derivation are others each time.
			if !succeeded
				|| store
					.read_build_derivation(drv)
					.is_ok_and(|drv| drv.is_impure())
			{
				continue;
			}
			let known = store
				.deep_query_partial_derivation_output_map(drv)
				.unwrap_or_default();
			let mut names: Vec<String> = names.iter().cloned().collect();
			if names.is_empty() {
				names.extend(known.keys().cloned());
			}
			// Something was made, and nobody can say what.
			if names.is_empty() {
				names.push("*".into());
			}
			for name in names {
				let path = known.get(&name).cloned().flatten();
				outputs.insert(
					format!("{}^{name}", drv.to_absolute_path()),
					json!(path.map(|path| path.to_absolute_path())),
				);
			}
		}
		event(
			|| json!({"event": "realised", "id": id, "succeeded": succeeded, "outputs": outputs}),
		);
	}
}

impl Drop for Request {
	fn drop(&mut self) {
		if let Some(id) = self.id {
			event(|| json!({"event": "realised", "id": id, "succeeded": false}));
		}
	}
}

static REQUESTS: AtomicUsize = AtomicUsize::new(0);

/// Record that `paths` are to be realised in `mode`. Without a network, fail
/// if that needs one: when a source is missing, or when a daemon, whose
/// network this process cannot take away, would have to do anything at all.
pub fn realising(store: &dyn Store, paths: &[DerivedPath], mode: BuildMode) -> Result<Request> {
	let Some(recorder) = RECORDER.get() else {
		return Ok(Request {
			id: None,
			paths: Vec::new(),
		});
	};
	let mut missing = store.query_missing(paths)?;
	// A check builds derivations again whose outputs are there, and so needs
	// what they are built from. The plan above does not have that.
	let mut inputs = Vec::new();
	if mode == BuildMode::Check {
		for path in paths {
			let DerivedPath::Built { drv, .. } = path else {
				continue;
			};
			let drv = store.read_build_derivation(drv)?.basic;
			inputs.extend(drv.input_derivations().iter().map(|(input, outputs)| {
				DerivedPath::Built {
					drv: input.clone(),
					outputs: outputs.iter().map(ToString::to_string).collect(),
				}
			}));
			inputs.extend(drv.input_sources().iter().cloned().map(DerivedPath::Opaque));
		}
		let more = store.query_missing(&inputs)?;
		missing.will_build.extend(more.will_build);
		missing.will_substitute.extend(more.will_substitute);
		missing.unknown.extend(more.unknown);
	}
	let mut sources = Vec::new();
	for drv in &missing.will_build {
		if store.read_build_derivation(drv)?.is_fixed() {
			sources.push(drv);
		}
	}
	let here = store.local_store().is_some();
	// Whether that works without a network is not found out by refusing it.
	let unprovable = recorder.offline && !here && mode != BuildMode::Normal;
	let refusal = if !recorder.offline {
		None
	} else if !sources.is_empty() {
		Some(format!(
			"{} fixed-output derivations are not in the store and would have to be fetched",
			sources.len()
		))
	} else if unprovable {
		Some(
			"a daemon, which has a network of its own, would build or check what is in the store again"
				.into(),
		)
	} else if !here && !(missing.will_build.is_empty() && missing.will_substitute.is_empty()) {
		Some(format!(
			"{} store paths are missing, and a daemon with its own network would provide them",
			missing.will_build.len() + missing.will_substitute.len()
		))
	} else {
		None
	};
	let absolute = |path: &StorePath| path.to_absolute_path();
	let requests = |paths: &[DerivedPath]| {
		paths
			.iter()
			.map(|path| match path {
				DerivedPath::Opaque(path) => json!({"path": absolute(path)}),
				DerivedPath::Built { drv, outputs } => {
					json!({"drvPath": absolute(drv), "outputs": outputs})
				}
			})
			.collect::<Vec<_>>()
	};
	let id = REQUESTS.fetch_add(1, Ordering::Relaxed);
	event(|| {
		json!({
			"event": "realise",
			"id": id,
			"mode": mode_name(mode),
			"paths": requests(paths),
			// What a check has to have besides the paths themselves.
			"inputs": requests(&inputs),
			"build": missing.will_build.iter().map(absolute).collect::<Vec<_>>(),
			"substitute": missing.will_substitute.iter().map(absolute).collect::<Vec<_>>(),
			"unknown": missing.unknown.iter().map(absolute).collect::<Vec<_>>(),
			"sources": sources.iter().map(|drv| absolute(drv)).collect::<Vec<_>>(),
			"refused": refusal.is_some(),
			"unprovable": refusal.as_ref().filter(|_| unprovable && sources.is_empty()),
			// Whether this process builds, and so records each builder.
			"here": here,
		})
	});
	match refusal {
		Some(message) => Err(Error::Other(message)),
		None => Ok(Request {
			id: Some(id),
			paths: paths.to_vec(),
		}),
	}
}

pub fn mode_name(mode: BuildMode) -> &'static str {
	match mode {
		BuildMode::Normal => "normal",
		BuildMode::Repair => "repair",
		BuildMode::Check => "check",
	}
}
