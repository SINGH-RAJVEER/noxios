//! Reuse of an evaluation that selects derivations in a real store: that of
//! `nix-instantiate`, `nix-build` and `nix build`.
//!
//! The record has what the evaluation selected, not what the command printed:
//! the command queries, builds, links and prints as it does after evaluating.
//! It is used only if every file and variable gives the answer that it gave,
//! and if every path that the evaluation asked the store for or added to it is
//! there. Those paths get a temporary root before they are looked for, so none
//! can be collected in between.
//!
//! The inputs of a flake are resolved, locked and copied to the store by each
//! run. What the evaluation of the outputs gets from that is part of the
//! request, and only that evaluation is reused.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Instant;

use nix_compat::store_path::StorePath;
use noxi_eval::Value;
use noxi_eval::ambient;
use noxi_glue::EvaluatorStore;
use noxi_glue::fetch::flake::LockedFlake;
use noxi_store::Store;
use serde_json::json;

use super::{
	Directory, MAX_OUTPUT, MODE, Options, Path, Phase, RECORDER, Recorder, Request, log,
	recorder_of,
};
use crate::store::Closures;

/// An evaluation whose result may be reused.
pub(crate) struct Attempt {
	directory: Directory,
	/// The request, without what locking adds to it.
	text: String,
	search_path: Vec<String>,
	store: Rc<dyn Store>,
	closures: Closures,
	/// Records are made but not used.
	observe: bool,
	started: Instant,
	request: RefCell<Option<Request>>,
	reused: RefCell<Option<Vec<Value>>>,
	recording: Cell<bool>,
}

/// The settings and the machine that `options` can be reused with, or why
/// they cannot. The store is not opened for this.
fn covered(options: &Options) -> Result<Closures, String> {
	// All fields have a name here, so that a new one has to be thought of.
	let Options {
		write_to: None,
		json_display_paths: false,
		eval: false,
		parse: false,
		eval_store: None,
		dry_run: false,
		repair: false,
		json: false,
		xml: false,
		raw: false,
		find_file: false,
		errors: None,
		apply: None,
		in_nix_shell: false,
		base_dir: None,
		// These are looked at below.
		flake,
		modern_pure,
		store,
		settings,
		inputs,
		fragments,
		override_flakes,
		// The request has the values of these, also of arguments that came
		// from a file or from standard input.
		auto_args: _,
		attr_paths: _,
		from_args: _,
		include: _,
		installables: _,
		generated: _,
		// They change what is printed, or what happens to the result.
		quiet: _,
		strict: _,
		no_location: _,
		read_write_mode: _,
		gc_root: _,
		gc_warning: _,
		// It has the codes of errors, and an evaluation with one is not kept.
		error_codes: _,
		reuse: _,
	} = options
	else {
		return Err("only a selection of derivations is reused".into());
	};
	if inputs
		.iter()
		.any(|input| input == "-" || input.starts_with("file://"))
		|| !fragments.is_empty()
	{
		return Err("an input is neither a file nor an expression".into());
	}
	if !override_flakes.is_empty() {
		return Err("a registry is overridden".into());
	}
	match flake {
		None if *modern_pure || settings.get_bool("pure-eval", false) => {
			return Err("the evaluation is restricted".into());
		}
		None => {}
		Some(request) => {
			if !modern_pure {
				return Err("the evaluation of the flake is impure".into());
			}
			if inputs.len() != 1 {
				return Err("there is more than one flake output".into());
			}
			if request.operation != "outputs"
				|| request.project_lock.is_some()
				|| request.nixpkgs.is_some()
				|| request.search.is_some()
				|| !request.inputs_from.is_empty()
				|| !request.registry_overrides.is_empty()
			{
				return Err("the flake is used for something else".into());
			}
		}
	}
	if settings.get_bool("restrict-eval", false) {
		return Err("the evaluation is restricted".into());
	}
	// A result that is reused does not say what the evaluation did.
	if nix_compat::log::verbosity() > nix_compat::log::VerbosityLevel::Info as u64 {
		return Err("the evaluation is verbose".into());
	}
	let uri = crate::store::store_uri(store.as_deref(), settings);
	crate::store::closures(&uri)?.ok_or_else(|| "the store does not keep closures".into())
}

impl Attempt {
	/// Whether to try. `None` evaluates as usual.
	pub(crate) fn wanted(options: &Options) -> Option<Closures> {
		// What `--eval` prints has records of its own.
		if !options.reuse || options.eval {
			return None;
		}
		let mode = std::env::var_os(MODE)?;
		if mode != "on" && mode != "observe" {
			return None;
		}
		match covered(options).and_then(|closures| super::unobserved().map(|()| closures)) {
			Ok(closures) => Some(closures),
			Err(reason) => {
				log(json!({"outcome": "off", "reason": reason}));
				None
			}
		}
	}

	pub(crate) fn new(
		options: &Options,
		cwd: &Path,
		closures: Closures,
		store: Rc<dyn Store>,
		real_store_dir: Option<PathBuf>,
	) -> Option<Self> {
		let started = Instant::now();
		let uri = crate::store::store_uri(options.store.as_deref(), &options.settings);
		let place = store
			.local_store()
			.map(|local| (local.config().state_dir.clone(), local.config().human_uri()));
		let (text, search_path) = Request::describe(
			options,
			cwd,
			&format!("{uri:?} {closures:?} {real_store_dir:?} {place:?}"),
		);
		let directory = match Directory::open() {
			Ok(directory) => directory,
			Err(reason) => {
				log(json!({"outcome": "off", "reason": reason}));
				return None;
			}
		};
		Some(Self {
			directory,
			text,
			search_path,
			store,
			closures,
			observe: std::env::var_os(MODE).is_some_and(|mode| mode == "observe"),
			started,
			request: RefCell::default(),
			reused: RefCell::default(),
			recording: Cell::new(false),
		})
	}

	/// The results of the record for the request with `locked` in it, which
	/// is empty without a flake.
	fn find(&self, locked: &str) -> Option<Vec<Value>> {
		let request = match Request::keyed(
			&self.directory.secret,
			&format!("derivations\n{}\n{locked}", self.text),
			self.search_path.clone(),
		) {
			Ok(request) => request,
			Err(reason) => {
				log(json!({"outcome": "off", "reason": reason}));
				return None;
			}
		};
		let resolved = self.started.elapsed();
		let found = if self.observe {
			None
		} else {
			let found = self.directory.read(&request).and_then(|record| {
				let read = self.started.elapsed();
				let checked = record.check(&self.directory.secret, false)?;
				let files = self.started.elapsed();
				record.check_store(&self.directory.secret, self.store.as_ref())?;
				let results = decode(&record.output).ok_or("the record is damaged")?;
				Ok((results, record, checked, read, files))
			});
			match found {
				Ok((results, record, checked, read, files)) => {
					let done = self.started.elapsed();
					log(json!({
						"outcome": "hit",
						"inputs_us": resolved.as_micros() as u64,
						"read_us": (read - resolved).as_micros() as u64,
						"check_us": (files - read).as_micros() as u64,
						"store_us": (done - files).as_micros() as u64,
						"paths": checked.paths,
						"files": checked.files,
						"directories": checked.directories,
						"bytes": checked.bytes,
						"rooted": record.rooted.len(),
						"present": record.present.len(),
						"references": record.references.len(),
					}));
					Some(results)
				}
				Err(reason) => {
					log(json!({"outcome": "miss", "reason": reason}));
					None
				}
			}
		};
		*self.request.borrow_mut() = Some(request);
		found
	}

	/// Look for the result of an evaluation without a flake.
	pub(crate) fn look_up(&self) -> Option<Vec<Value>> {
		self.find("")
	}

	/// Hear the rest of the evaluation. That of a flake starts with locking.
	pub(crate) fn listen(&self, flake: bool, real_store_dir: Option<PathBuf>) {
		let mut stores: Vec<PathBuf> =
			std::iter::once(PathBuf::from(nix_compat::store_path::store_dir()))
				.chain(real_store_dir)
				.collect();
		// Its files are also named by where a link to it leads.
		let real: Vec<PathBuf> = stores
			.iter()
			.filter_map(|store| store.canonicalize().ok())
			.collect();
		stores.extend(real);
		let recorder = Recorder {
			secret: self.directory.secret,
			search_path: self.search_path.clone(),
			phase: if flake { Phase::Locking } else { Phase::Whole },
			stores,
			pure: flake,
			real_store: true,
			..Recorder::default()
		};
		if RECORDER.set(Mutex::new(recorder)).is_err()
			|| !ambient::observe_probes(Box::new(|event| recorder_of().event(event)))
		{
			log(json!({"outcome": "off", "reason": "something else observes this evaluation"}));
			return;
		}
		// The warnings of flake references do not go through the evaluator.
		noxi_flakeref::error::set_warning_handler(|message| {
			ambient::effect("warning");
			eprintln!("warning: {message}");
		});
		self.recording.set(true);
	}

	/// The inputs of `flake` are locked, and its outputs are evaluated next.
	/// Whether there is a result to use instead.
	pub(crate) fn locked(&self, store: &EvaluatorStore, flake: &LockedFlake) -> bool {
		if !self.recording.get() {
			return false;
		}
		if self.request.borrow().is_some() {
			recorder_of().refuse("a second flake was locked");
			return false;
		}
		let inputs = {
			let mut recorder = recorder_of();
			recorder.phase = Phase::Whole;
			match &recorder.refusal {
				Some(reason) => Err(reason.clone()),
				None => Ok(()),
			}
		}
		.and_then(|()| flake.evaluation_inputs(store));
		let found = match inputs {
			Ok(inputs) => self.find(&inputs),
			Err(reason) => {
				recorder_of().refuse(reason);
				None
			}
		};
		let hit = found.is_some();
		if hit {
			recorder_of().phase = Phase::Over;
			*self.reused.borrow_mut() = found;
		}
		hit
	}

	/// The results that [`Self::locked`] found.
	pub(crate) fn reused(&self) -> Option<Vec<Value>> {
		self.reused.take()
	}

	/// The evaluation is over, with these results unless it failed.
	pub(crate) fn finish(&self, results: Option<&[Value]>) {
		if !self.recording.get() {
			return;
		}
		let mut recorder = std::mem::replace(
			&mut *recorder_of(),
			Recorder {
				phase: Phase::Over,
				..Recorder::default()
			},
		);
		match recorder.phase {
			// The result came from a record, which has to stay: this run heard
			// only how the inputs were locked.
			Phase::Over => return,
			Phase::Locking => recorder.refuse("the outputs of the flake were not evaluated"),
			Phase::Whole => {}
		}
		let request = self.request.borrow();
		let output = match (results, &*request) {
			(None, _) => Err("the evaluation failed".to_owned()),
			(_, None) => Err("the request is not known".to_owned()),
			(Some(results), Some(request)) => encode(results).map(|encoded| (encoded, request)),
		};
		let summary = self.observe.then(|| recorder.summary());
		let stored = match (recorder.refusal.take(), output) {
			(Some(reason), _) | (None, Err(reason)) => Err(reason),
			(None, Ok(((output, selected), request))) => recorder
				.settle_store(self.store.as_ref(), self.closures, &selected)
				.and_then(|()| {
					self.directory
						.publish(request, &recorder, output.as_bytes())
				}),
		};
		if let (Some(summary), Some(request)) = (summary, &*request) {
			let _ = self.directory.write(
				&format!("{}.json", request.name()),
				serde_json::to_string_pretty(&summary)
					.unwrap_or_default()
					.as_bytes(),
			);
		}
		log(match stored {
			Ok(bytes) => json!({"outcome": "stored", "record_bytes": bytes}),
			Err(reason) => json!({"outcome": "refused", "reason": reason}),
		});
	}
}

/// The results as text, and the store paths that they name.
fn encode(results: &[Value]) -> Result<(String, BTreeSet<StorePath>), String> {
	fn plain(value: &Value) -> Result<serde_json::Value, String> {
		Ok(match value {
			Value::Null => serde_json::Value::Null,
			// A caller reads the text of a result, never its context.
			Value::String(text) => std::str::from_utf8(text.as_bytes())
				.map_err(|_| "a result is not text")?
				.into(),
			Value::List(values) => values
				.iter()
				.map(plain)
				.collect::<Result<Vec<_>, _>>()?
				.into(),
			Value::Thunk(thunk) if thunk.is_forced() => plain(&thunk.value())?,
			_ => return Err("a result is something else than text".into()),
		})
	}
	let results: Vec<serde_json::Value> = results.iter().map(plain).collect::<Result<_, _>>()?;
	let mut selected = BTreeSet::new();
	for result in &results {
		for entry in result.as_array().ok_or("a result is not a list")? {
			let path = entry
				.get(0)
				.and_then(serde_json::Value::as_str)
				.ok_or("a result names no path")?;
			// This leaves out the outputs of derivations that are still to be
			// built.
			selected.insert(
				StorePath::from_absolute_path(path.as_bytes())
					.map_err(|_| "a result is not a store path")?,
			);
		}
	}
	let text = serde_json::Value::from(results).to_string();
	if text.len() > MAX_OUTPUT {
		return Err("the output is too long".into());
	}
	Ok((text, selected))
}

fn decode(output: &[u8]) -> Option<Vec<Value>> {
	fn value(plain: serde_json::Value) -> Option<Value> {
		Some(match plain {
			serde_json::Value::Null => Value::Null,
			serde_json::Value::String(text) => Value::from(text),
			serde_json::Value::Array(values) => Value::List(
				values
					.into_iter()
					.map(value)
					.collect::<Option<Vec<_>>>()?
					.into(),
			),
			_ => return None,
		})
	}
	fn list(output: &[u8]) -> Option<Vec<serde_json::Value>> {
		serde_json::from_slice(output).ok()
	}
	list(output)?.into_iter().map(value).collect()
}
