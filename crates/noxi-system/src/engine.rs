//! Evaluating and building a system through the in-process engine.
//!
//! Evaluation and build are two steps for flakes as well as for files, so a
//! failure names the one it happened in, and the expected work is known
//! before it starts. Both run on one thread with the evaluator's stack; the
//! caller's [`Console`] renders their events meanwhile.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Write as _};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nix_compat::store_path::StorePath;
pub use noxi_commands::nix::target::Overrides;
use noxi_commands::nix::target::{self, Source};
use noxi_events::status::plural;
use noxi_events::{Emitter, Kind, Severity, codes, format_bytes};
use noxi_store::{DerivedPath, Missing, Store};

use crate::explain::{self, Explanation};
use crate::flake;
use crate::origin::{self, Trace};
use crate::progress::{Console, EngineLogging, EngineSink, short_name};
use crate::rebuild::{BuildError, BuildRequest, failure_message, load_settings};
use crate::snapshot::{Phase, SourceKind};

/// How many causes the plan names on the terminal.
const EXPLAINED: usize = 8;

/// How to realise a system.
#[derive(Clone, Debug, Default)]
pub struct RealiseOptions {
	pub overrides: Overrides,
	/// Fail unless evaluation produces this derivation.
	pub expect_derivation: Option<String>,
	/// Stop once the plan is known.
	pub plan_only: bool,
	/// Stop once the derivation is known and checked.
	pub evaluate_only: bool,
	/// Explain the expected builds against this running system.
	pub explain: Option<PathBuf>,
	/// Find out what changed them, too.
	pub trace: Option<Trace>,
	/// Turn everything written to standard error meanwhile into events. For
	/// a process whose standard error is an event stream.
	pub capture_stderr: bool,
}

/// A system that was evaluated, and built unless only its plan was asked
/// for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Realised {
	pub closure: Option<PathBuf>,
	/// The derivation it was built from, when it is known.
	pub derivation: Option<String>,
	pub plan: Option<Plan>,
}

/// The work an evaluated system needs, and why.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
	pub missing: Missing,
	/// The derivations among [`Missing::will_build`] that download sources.
	pub fetches: usize,
	pub explanation: Explanation,
}

impl Realised {
	pub fn built(closure: PathBuf) -> Self {
		Realised {
			closure: Some(closure),
			derivation: None,
			plan: None,
		}
	}
}

/// The evaluated toplevel.
pub(crate) struct Target {
	pub store: Rc<dyn Store>,
	pub drv: StorePath,
	pub output: String,
}

pub(crate) fn source(request: &BuildRequest) -> Source {
	match request.kind {
		SourceKind::Flake => Source::Flake(request.installable()),
		SourceKind::File => Source::File {
			path: request.source.clone(),
			attribute: request.attribute.clone(),
		},
	}
}

/// Evaluate `request` on this thread.
pub(crate) fn evaluate(
	request: &BuildRequest,
	overrides: &Overrides,
) -> Result<Target, BuildError> {
	let error = |message: String| BuildError::new(Phase::Evaluate, message);
	let flakes = request.kind == SourceKind::Flake;
	let settings = load_settings(flakes).map_err(error)?;
	let failed = || {
		error(format!(
			"evaluating '{}' failed; the cause is reported above",
			request.installable()
		))
	};
	let not_one = |count: usize| {
		error(format!(
			"'{}' evaluated to {count} derivations, not one system toplevel",
			request.installable()
		))
	};
	if flakes {
		let targets = target::evaluate(settings, &source(request), overrides)
			.map_err(|failure| error(failure_message(failure)))?
			.map_err(|_| failed())?;
		let [DerivedPath::Built { drv, outputs }] = &targets.paths[..] else {
			return Err(not_one(targets.paths.len()));
		};
		return Ok(Target {
			drv: drv.clone(),
			output: outputs.first().cloned().unwrap_or_else(|| "out".to_owned()),
			store: targets.store,
		});
	}
	// `nix-build FILE --attr ATTR`.
	let mut args = vec![
		request.source.clone(),
		"--attr".to_owned(),
		request.attribute.clone(),
	];
	for entry in &overrides.include {
		args.extend(["-I".to_owned(), entry.clone()]);
	}
	let mut options =
		noxi_commands::instantiate::parse_args_with(args, settings, |_, _| None).map_err(error)?;
	options.reuse = true;
	let cwd = std::env::current_dir()
		.map_err(|e| error(format!("cannot read the current directory: {e}")))?;
	let evaluated = noxi_commands::instantiate::evaluate(&options, &cwd).map_err(|_| failed())?;
	let derivations = noxi_commands::instantiate::derivations(&evaluated.results).map_err(error)?;
	let [(drv, output)] = &derivations[..] else {
		return Err(not_one(derivations.len()));
	};
	Ok(Target {
		drv: drv.clone(),
		output: output.clone(),
		store: evaluated.store.ok_or_else(|| {
			BuildError::new(
				Phase::Build,
				"the selected store cannot build derivations".to_owned(),
			)
		})?,
	})
}

/// Where `target` differs from the derivation `expected`, as the end of a
/// sentence; empty when the store does not have that.
pub(crate) fn differing(target: &Target, expected: &str) -> String {
	let Ok(expected) = StorePath::from_absolute_path(expected.as_bytes()) else {
		return String::new();
	};
	let found = explain::differing(target.store.as_ref(), &target.drv, &expected);
	if found.is_empty() {
		String::new()
	} else {
		format!("; what differs: {}", found.join(", "))
	}
}

/// The derivations among `missing` that download a source: their output is
/// fixed by a hash.
fn source_fetches(store: &dyn Store, missing: &Missing) -> BTreeSet<String> {
	missing
		.will_build
		.iter()
		.filter(|drv| {
			store
				.read_build_derivation(drv)
				.is_ok_and(|derivation| derivation.is_fixed())
		})
		.map(StorePath::to_absolute_path)
		.collect()
}

/// The derivations between `failed` and `top`, from the one that needs it
/// up to the system.
fn required_by(
	store: &dyn Store,
	top: &StorePath,
	failed: &str,
	will_build: &BTreeSet<StorePath>,
) -> Vec<String> {
	let mut parents: BTreeMap<StorePath, StorePath> = BTreeMap::new();
	let mut queue = VecDeque::from([top.clone()]);
	while let Some(drv) = queue.pop_front() {
		if drv.to_absolute_path() == failed {
			let mut chain = Vec::new();
			let mut current = &drv;
			while let Some(parent) = parents.get(current) {
				chain.push(short_name(&parent.to_absolute_path()));
				current = parent;
			}
			return chain;
		}
		let Ok(derivation) = store.read_build_derivation(&drv) else {
			continue;
		};
		for input in derivation.basic.input_derivations().keys() {
			if will_build.contains(input) && input != top && !parents.contains_key(input) {
				parents.insert(input.clone(), drv.clone());
				queue.push_back(input.clone());
			}
		}
	}
	Vec::new()
}

/// Where the store keeps the log of `drv`.
fn log_path(store: &dyn Store, drv: &str) -> Option<String> {
	let base = drv.rsplit('/').next()?;
	let dir = store.local_store()?.config().log_dir.join("drvs");
	let plain = dir.join(base.get(..2)?).join(base.get(2..)?);
	let compressed = PathBuf::from(format!("{}.bz2", plain.display()));
	[plain, compressed]
		.into_iter()
		.find(|path| path.is_file())
		.map(|path| path.display().to_string())
}

/// The plan, in one line.
pub(crate) fn plan_text(missing: &Missing, fetches: usize) -> String {
	let mut parts = Vec::new();
	let builds = missing.will_build.len() - fetches;
	if builds > 0 {
		parts.push(format!(
			"{} to build",
			plural(builds, "derivation", "derivations")
		));
	}
	if fetches > 0 {
		parts.push(format!("{} to fetch", plural(fetches, "source", "sources")));
	}
	if !missing.will_substitute.is_empty() {
		parts.push(format!(
			"{} to download ({}, {} unpacked)",
			plural(missing.will_substitute.len(), "path", "paths"),
			format_bytes(missing.download_size),
			format_bytes(missing.nar_size)
		));
	}
	if !missing.unknown.is_empty() {
		parts.push(format!(
			"{} that nothing provides",
			plural(missing.unknown.len(), "path", "paths")
		));
	}
	if parts.is_empty() {
		"nothing to build or download".to_owned()
	} else {
		parts.join(", ")
	}
}

/// Evaluate, plan and build `request` on this thread.
fn realise_here(
	request: &BuildRequest,
	options: &RealiseOptions,
	emitter: &Emitter,
	sink: &EngineSink,
) -> Result<Realised, BuildError> {
	let target = evaluate(request, &options.overrides);
	// What failed during the evaluation and was not recovered from.
	noxi_glue::fetch::settle_failed_fetches();
	let target = target?;
	let derivation = target.drv.to_absolute_path();
	emitter.info(Kind::PhaseFinished {
		phase: "evaluate".to_owned(),
		text: short_name(&derivation),
	});
	if let Some(expected) = &options.expect_derivation
		&& *expected != derivation
	{
		return Err(BuildError::new(
			Phase::Evaluate,
			format!(
				"the configuration evaluates to {derivation}, not to the expected {expected}{}",
				differing(&target, expected)
			),
		)
		.with_code(codes::DERIVATION_MISMATCH));
	}
	if options.evaluate_only {
		// Where it is, or would be, once it is built.
		let output = target
			.store
			.deep_query_partial_derivation_output_map(&target.drv)
			.ok()
			.and_then(|mut outputs| outputs.remove(&target.output).flatten());
		return Ok(Realised {
			closure: output.map(|output| PathBuf::from(output.to_absolute_path())),
			derivation: Some(derivation),
			plan: None,
		});
	}
	let build = |message: String| BuildError::new(Phase::Build, message);
	let store = target.store.as_ref();
	let paths = [DerivedPath::Built {
		drv: target.drv.clone(),
		outputs: BTreeSet::from([target.output.clone()]),
	}];
	let mut missing = store
		.query_missing(&paths)
		.map_err(|e| build(e.to_string()))?;
	let explanation = match &options.explain {
		Some(running) => {
			let settings = load_settings(request.kind == SourceKind::Flake).map_err(build)?;
			let mut explanation = explain::explain(
				store,
				&settings,
				&target.drv,
				&target.output,
				&mut missing,
				running_system(running),
			);
			if let Some(trace) = &options.trace {
				let include = &options.overrides.include;
				origin::trace(
					request,
					include,
					&settings,
					trace,
					&target,
					&mut explanation,
				);
			}
			explanation
		}
		None => Explanation::default(),
	};
	let fetches = source_fetches(store, &missing);
	emitter.info(Kind::Plan {
		builds: missing.will_build.len() - fetches.len(),
		fetches: fetches.len(),
		downloads: missing.will_substitute.len(),
		download_size: missing.download_size,
		unpacked_size: missing.nar_size,
		text: plan_text(&missing, fetches.len()),
		details: explanation.lines(EXPLAINED),
		explanation: explanation.json(),
	});
	let plan = Plan {
		missing,
		fetches: fetches.len(),
		explanation,
	};
	sink.fetch_derivations(fetches);
	if options.plan_only {
		return Ok(Realised {
			closure: None,
			derivation: Some(derivation),
			plan: Some(plan),
		});
	}
	if let Err(e) = store.build_paths(&paths) {
		sink.settle();
		let mut error = build(e.to_string());
		if let Some(failed) = sink.failed_derivation() {
			error.required_by = required_by(store, &target.drv, &failed, &plan.missing.will_build);
			error.log = log_path(store, &failed);
		}
		return Err(error);
	}
	let out = store
		.query_derivation_outputs(&target.drv)
		.map_err(|e| build(e.to_string()))?
		.remove(&target.output)
		.ok_or_else(|| {
			build(format!(
				"derivation '{derivation}' does not have an output named '{}'",
				target.output
			))
		})?;
	store
		.add_perm_root(&out, &request.link)
		.map_err(|e| build(e.to_string()).with_code(codes::BUILD_RESULT))?;
	Ok(Realised {
		closure: Some(PathBuf::from(out.to_absolute_path())),
		derivation: Some(derivation),
		plan: Some(plan),
	})
}

/// The store path a running-system link leads to.
fn running_system(link: &Path) -> Result<StorePath, String> {
	let target = std::fs::read_link(link).unwrap_or_else(|_| link.to_owned());
	if !link.exists() && link == target {
		return Err(format!("{} does not exist", link.display()));
	}
	StorePath::from_absolute_path(target.as_os_str().as_encoded_bytes())
		.map_err(|_| format!("{} is not a system in the store", target.display()))
}

/// Run `work` without showing what it writes to standard error, when that
/// is this process's own, and return the text.
pub(crate) fn quietly<T>(hide: bool, work: impl FnOnce() -> T) -> (T, String) {
	let capture = hide
		.then(|| Capture::new(Arc::new(Emitter::null())))
		.and_then(Result::ok);
	let result = work();
	(result, capture.map(Capture::finish).unwrap_or_default())
}

/// Run `work` with the engine reporting to `console`. One engine operation
/// runs at a time in a process, since its logging and fetching state is
/// global.
pub(crate) fn with_engine<T: Send + 'static>(
	console: &mut Console<'_>,
	capture_stderr: bool,
	work: impl FnOnce(&Emitter, &EngineSink) -> T + Send + 'static,
) -> Result<(T, Option<String>), String> {
	console.run(move |emitter| {
		let _guard = flake::LOCK
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner());
		let capture = capture_stderr
			.then(|| Capture::new(emitter.clone()))
			.and_then(Result::ok);
		let sink = EngineSink::new(emitter.clone());
		let result = {
			let _logging = EngineLogging::new(sink.clone());
			work(&emitter, &sink)
		};
		(result, capture.map(Capture::finish))
	})
}

/// Evaluate and build `request`, reporting to `console`.
pub fn realise(
	request: &BuildRequest,
	options: &RealiseOptions,
	console: &mut Console<'_>,
) -> Result<Realised, BuildError> {
	let (request, capture) = (request.clone(), options.capture_stderr);
	let options = options.clone();
	let (result, output) = with_engine(console, capture, move |emitter, sink| {
		realise_here(&request, &options, emitter, sink)
	})
	.map_err(|message| BuildError::new(Phase::Build, message))?;
	result.map_err(|mut error| {
		if error.phase == Phase::Evaluate {
			error.detail = output.filter(|text| !text.is_empty());
			let fetch = |text: &str| console.is_fetch_error(text);
			if error.code.is_none()
				&& (fetch(&error.message) || error.detail.as_deref().is_some_and(fetch))
			{
				error.code = Some(codes::FETCH_SOURCE);
			}
		}
		error
	})
}

// Standard error as events.

/// Standard error, redirected into the event stream line by line.
struct Capture {
	saved: OwnedFd,
	ended: Receiver<()>,
	text: Arc<Mutex<String>>,
}

impl Capture {
	fn new(emitter: Arc<Emitter>) -> std::io::Result<Self> {
		let (reader, writer) = std::io::pipe()?;
		std::io::stderr().flush()?;
		// SAFETY: duplicating a descriptor this process owns.
		let saved = unsafe { libc::fcntl(libc::STDERR_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
		if saved < 0 {
			return Err(std::io::Error::last_os_error());
		}
		// SAFETY: `fcntl` returned a new descriptor that nothing else owns.
		let saved = unsafe { OwnedFd::from_raw_fd(saved) };
		// SAFETY: both descriptors are open.
		if unsafe { libc::dup2(writer.as_raw_fd(), libc::STDERR_FILENO) } < 0 {
			return Err(std::io::Error::last_os_error());
		}
		drop(writer);
		let (sender, ended) = channel();
		let text = Arc::new(Mutex::new(String::new()));
		let kept = text.clone();
		std::thread::spawn(move || {
			let mut reader = BufReader::new(reader);
			let mut line = Vec::new();
			while let Ok(1..) = reader.read_until(b'\n', &mut line) {
				let text = nix_compat::log::filter_ansi_escapes(
					line.strip_suffix(b"\n").unwrap_or(&line),
					true,
				);
				let text = String::from_utf8_lossy(&text).into_owned();
				if let Ok(mut kept) = kept.lock() {
					kept.push_str(&text);
					kept.push('\n');
				}
				emitter.emit(Severity::Notice, None, Kind::Message { text });
				line.clear();
			}
			let _ = sender.send(());
		});
		Ok(Capture { saved, ended, text })
	}

	/// Restore standard error and return what was written to it.
	fn finish(self) -> String {
		let _ = std::io::stderr().flush();
		// SAFETY: both descriptors are open.
		unsafe { libc::dup2(self.saved.as_raw_fd(), libc::STDERR_FILENO) };
		// A child process may still hold the pipe.
		let _ = self.ended.recv_timeout(Duration::from_secs(1));
		self.text
			.lock()
			.map(|text| text.trim_end().to_owned())
			.unwrap_or_default()
	}
}
