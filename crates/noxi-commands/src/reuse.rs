//! Reuse of the complete output of `nix-instantiate --eval --strict --json`.
//!
//! An evaluation is a function of its request and of the answers it gets from
//! the machine. The observer of probes hears each question to the filesystem
//! and the environment where it is asked, so a later process that gets the
//! same answers to all of them has the same output, and can write it without
//! evaluating. Nothing is assumed of a path because of how it is spelled, and
//! whatever is not understood is evaluated as usual.
//!
//! It is off unless `NOXI_EVAL_REUSE` is set:
//!
//! - `observe` evaluates as usual, and writes what was observed and a summary;
//! - `check` never evaluates: it checks a record against the machine and
//!   writes its output, to measure what that costs;
//! - `check-store` does the same, but takes a store object that belongs to
//!   root and that nobody may write to be what it was;
//! - `on` writes the output of a record that passes the whole check, and
//!   otherwise evaluates and records.
//!
//! `NOXI_EVAL_REUSE_DIR` is where the records are, and a line about what
//! happened is added to the file `NOXI_EVAL_REUSE_LOG`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use nix_compat::store_path::StorePath;
use noxi_eval::FileType;
use noxi_eval::ambient::{self, Ambient, Probe, Stored};
use noxi_store::Store;
use serde_json::json;

use crate::instantiate::Options;
use crate::store::Closures;

pub(crate) mod derivations;

const MODE: &str = "NOXI_EVAL_REUSE";
const DIR: &str = "NOXI_EVAL_REUSE_DIR";
const LOG: &str = "NOXI_EVAL_REUSE_LOG";
const THREADS: &str = "NOXI_EVAL_REUSE_THREADS";

/// Changes with the format of a record and with what is recorded.
const MAGIC: &[u8] = b"noxi evaluation record 2\n";
/// A longer output is not kept.
const MAX_OUTPUT: usize = 8 << 20;
/// Neither is a larger record.
const MAX_RECORD: u64 = 32 << 20;
/// The records of a directory take no more than this together.
const MAX_TOTAL: u64 = 256 << 20;

type Digest = [u8; 32];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
	Observe,
	Check { trust_store: bool },
	On,
}

/// Run the command, or write the output that it would have.
pub(crate) fn run(
	options: &Options,
	cwd: &Path,
	stdout: &mut dyn Write,
	evaluate: impl FnOnce(&mut dyn Write) -> ExitCode,
) -> ExitCode {
	let mode = match std::env::var_os(MODE) {
		None => return evaluate(stdout),
		Some(mode) => match mode.as_bytes() {
			b"observe" => Mode::Observe,
			b"check" => Mode::Check { trust_store: false },
			b"check-store" => Mode::Check { trust_store: true },
			b"on" => Mode::On,
			_ => return evaluate(stdout),
		},
	};
	// The evaluation itself looks for a selection of derivations.
	if options.reuse && !options.eval {
		return evaluate(stdout);
	}
	let started = Instant::now();
	let prepared = Directory::open()
		.and_then(|directory| Ok((Request::new(options, cwd, &directory.secret)?, directory)));
	let (request, directory) = match prepared {
		Ok(prepared) => prepared,
		Err(reason) => {
			log(json!({"outcome": "off", "reason": reason}));
			if let Mode::Check { .. } = mode {
				eprintln!("error: no evaluation can be reused: {reason}");
				return ExitCode::FAILURE;
			}
			return evaluate(stdout);
		}
	};
	if mode != Mode::Observe {
		let trust_store = mode == Mode::Check { trust_store: true };
		let requested = started.elapsed();
		let checked = directory.read(&request).and_then(|record| {
			let read = started.elapsed();
			let checked = record.check(&directory.secret, trust_store)?;
			Ok((record, checked, read))
		});
		match checked {
			Ok((record, checked, read)) => {
				let done = started.elapsed();
				let written = stdout.write_all(&record.output);
				log(json!({
					"outcome": "hit",
					"request_us": requested.as_micros() as u64,
					"read_us": (read - requested).as_micros() as u64,
					"check_us": (done - read).as_micros() as u64,
					"paths": checked.paths,
					"trusted_paths": checked.trusted,
					"trusted_roots": checked.roots,
					"files": checked.files,
					"directories": checked.directories,
					"bytes": checked.bytes,
				}));
				return match written {
					Ok(()) => ExitCode::SUCCESS,
					Err(_) => ExitCode::FAILURE,
				};
			}
			Err(reason) => {
				log(json!({"outcome": "miss", "reason": reason}));
				if let Mode::Check { .. } = mode {
					eprintln!("error: the evaluation cannot be reused: {reason}");
					return ExitCode::FAILURE;
				}
			}
		}
	}

	let recorder = Recorder {
		secret: directory.secret,
		search_path: request.search_path.clone(),
		..Recorder::default()
	};
	if RECORDER.set(Mutex::new(recorder)).is_err()
		|| !ambient::observe_probes(Box::new(|event| recorder_of().event(event)))
	{
		log(json!({"outcome": "off", "reason": "something else observes this evaluation"}));
		return evaluate(stdout);
	}
	let mut output = Kept {
		to: stdout,
		kept: Vec::new(),
		complete: true,
	};
	let code = evaluate(&mut output);
	let Kept { kept, complete, .. } = output;
	let mut recorder = std::mem::take(&mut *recorder_of());
	if code != ExitCode::SUCCESS {
		recorder.refuse("the evaluation failed");
	}
	if !complete {
		recorder.refuse("the output is too long");
	}
	if mode == Mode::Observe {
		let _ = directory.write(
			&format!("{}.json", request.name()),
			serde_json::to_string_pretty(&recorder.summary())
				.unwrap_or_default()
				.as_bytes(),
		);
	}
	let stored = match &recorder.refusal {
		Some(reason) => Err(reason.clone()),
		None => directory.publish(&request, &recorder, &kept),
	};
	log(match stored {
		Ok(bytes) => json!({"outcome": "stored", "record_bytes": bytes}),
		Err(reason) => json!({"outcome": "refused", "reason": reason}),
	});
	code
}

fn log(line: serde_json::Value) {
	if let Some(path) = std::env::var_os(LOG)
		&& let Ok(mut file) = fs::OpenOptions::new()
			.create(true)
			.append(true)
			.mode(0o600)
			.open(path)
	{
		let _ = file.write_all(format!("{line}\n").as_bytes());
	}
}

/// Passes the output on and keeps a copy of it.
struct Kept<'a> {
	to: &'a mut dyn Write,
	kept: Vec<u8>,
	complete: bool,
}

impl Write for Kept<'_> {
	fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
		let written = self.to.write(bytes)?;
		if self.kept.len() + written > MAX_OUTPUT {
			self.complete = false;
		} else {
			self.kept.extend_from_slice(&bytes[..written]);
		}
		Ok(written)
	}

	fn flush(&mut self) -> io::Result<()> {
		self.to.flush()
	}
}

/// Whether nothing else needs this evaluation to take place.
fn unobserved() -> Result<(), String> {
	// These write reports of an evaluation that takes place.
	for name in ["NOXI_EVAL_DIAGNOSTICS", "NOXI_EVAL_OWNERSHIP_CENSUS"] {
		if std::env::var_os(name).is_some() {
			return Err(format!("{name} is set"));
		}
	}
	if ambient::observer().is_some() || noxi_store::trace::recording() {
		return Err("something else observes this evaluation".into());
	}
	Ok(())
}

/// What decides an evaluation before it asks for anything.
struct Request {
	key: Digest,
	/// The lookup path in the key, which has to be the one that is used.
	search_path: Vec<String>,
}

impl Request {
	/// The request of a command whose result could be reused.
	fn new(options: &Options, cwd: &Path, secret: &Digest) -> Result<Self, String> {
		let Options {
			flake: None,
			write_to: None,
			modern_pure: false,
			json_display_paths: false,
			eval: true,
			parse: false,
			eval_store: None,
			gc_root: None,
			read_write_mode: false,
			dry_run: false,
			repair: false,
			strict: true,
			json: true,
			xml: false,
			raw: false,
			find_file: false,
			errors: None,
			apply: None,
			installables: false,
			in_nix_shell: false,
			base_dir: None,
			generated: false,
			..
		} = options
		else {
			return Err("only a read-only strict evaluation to JSON is reused".into());
		};
		if options
			.inputs
			.iter()
			.any(|input| input == "-" || input.starts_with("file://"))
			|| !options.fragments.is_empty()
		{
			return Err("an input is neither a file nor an expression".into());
		}
		let settings = &options.settings;
		if settings.get_bool("pure-eval", false) || settings.get_bool("restrict-eval", false) {
			return Err("the evaluation is restricted".into());
		}
		let store = crate::store::store_uri(options.store.as_deref(), settings);
		// Another store answers questions that are not recorded.
		if !matches!(store.as_str(), "dummy" | "dummy://") {
			return Err("the store is not dummy://".into());
		}
		unobserved()?;
		let (text, search_path) = Self::describe(options, cwd, &format!("{store:?}"));
		Self::keyed(secret, &text, search_path)
	}

	/// Everything that decides the evaluation of `options` before it asks for
	/// anything, and its lookup path.
	fn describe(options: &Options, cwd: &Path, store: &str) -> (String, Vec<String>) {
		let search_path = crate::instantiate::search_path(options);
		// The whole of the options, so that a new one cannot be forgotten:
		// `Debug` quotes strings, so two requests do not read the same.
		let text = format!(
			"{options:?}\n{search_path:?}\n{cwd:?}\n{store}\n{:?}\n{}\n{}\n{}",
			nix_compat::store_path::store_dir(),
			nix_compat::log::verbosity(),
			std::env::consts::ARCH,
			// SAFETY: it has no preconditions.
			unsafe { libc::geteuid() },
		);
		(text, search_path)
	}

	fn keyed(secret: &Digest, request: &str, search_path: Vec<String>) -> Result<Self, String> {
		let build = match build_identity() {
			Some(build) => build,
			// It takes longer to read the whole program.
			None => {
				let program = fs::read("/proc/self/exe")
					.map_err(|error| format!("this program cannot be identified: {error}"))?;
				blake3::hash(&program).as_bytes().to_vec()
			}
		};
		let mut hasher = blake3::Hasher::new_keyed(secret);
		for part in [MAGIC, b"request", &build, request.as_bytes()] {
			hasher.update(&(part.len() as u64).to_le_bytes());
			hasher.update(part);
		}
		Ok(Self {
			key: hasher.finalize().into(),
			search_path,
		})
	}

	fn name(&self) -> String {
		self.key.iter().map(|byte| format!("{byte:02x}")).collect()
	}
}

/// The build ID that the linker gave this program, which is a digest of it.
fn build_identity() -> Option<Vec<u8>> {
	let file = fs::File::open("/proc/self/exe").ok()?;
	let mut header = [0; 64];
	file.read_exact_at(&mut header, 0).ok()?;
	// 64-bit and little-endian, as each supported platform is.
	if !header.starts_with(b"\x7fELF\x02\x01") {
		return None;
	}
	let number = |bytes: &[u8], at: usize, size: usize| {
		let mut number = [0; 8];
		number[..size].copy_from_slice(&bytes[at..at + size]);
		u64::from_le_bytes(number)
	};
	let (table, size, count) = (
		number(&header, 32, 8),
		number(&header, 54, 2) as usize,
		number(&header, 56, 2) as usize,
	);
	let mut segments = vec![0; size * count];
	file.read_exact_at(&mut segments, table).ok()?;
	for segment in segments.chunks_exact(size).filter(|s| s.len() >= 56) {
		const NOTE: u64 = 4;
		let length = number(segment, 32, 8) as usize;
		if number(segment, 0, 4) != NOTE || length > 1 << 16 {
			continue;
		}
		let mut notes = vec![0; length];
		file.read_exact_at(&mut notes, number(segment, 8, 8)).ok()?;
		let mut rest = notes.as_slice();
		while rest.len() >= 12 {
			let padded = |size: u64| (size as usize).next_multiple_of(4);
			let (name, value) = (number(rest, 0, 4), number(rest, 4, 4));
			let start = 12 + padded(name);
			let Some(body) = rest.get(start..start + value as usize) else {
				break;
			};
			const BUILD_ID: u64 = 3;
			if number(rest, 8, 4) == BUILD_ID
				&& rest[12..].starts_with(b"GNU\0")
				&& body.len() >= 16
			{
				return Some(body.to_vec());
			}
			rest = rest.get(start + padded(value)..).unwrap_or_default();
		}
	}
	None
}

/// The type of a file that is or is not there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
	/// The error of looking at it.
	Error(i32),
	Directory,
	Regular,
	Executable,
	Symlink,
	Other,
	/// It is there and is no link. The evaluation learned no more than that.
	Plain,
}

impl Kind {
	fn new(file_type: &FileType, executable: bool) -> Self {
		match file_type {
			FileType::Directory => Self::Directory,
			FileType::Regular if executable => Self::Executable,
			FileType::Regular => Self::Regular,
			FileType::Symlink => Self::Symlink,
			FileType::Unknown => Self::Other,
		}
	}

	fn of(path: &Path) -> Self {
		match fs::symlink_metadata(path) {
			Ok(metadata) => Self::new(
				&metadata.file_type().into(),
				metadata.permissions().mode() & 0o100 != 0,
			),
			Err(error) => Self::Error(errno(&error)),
		}
	}

	/// Whether a file of the type `now` gives the answer that this one gave.
	fn matches(self, now: Self) -> bool {
		self == now || self == Self::Plain && !matches!(now, Self::Error(_) | Self::Symlink)
	}
}

/// Whether `path` is a regular file or leads to one.
fn leads_to_file(path: &Path) -> bool {
	fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

fn errno(error: &io::Error) -> i32 {
	error.raw_os_error().unwrap_or(-1)
}

type Answer<T> = Result<T, i32>;

/// What the evaluation learned of one path, by how it was asked.
#[derive(Clone, Debug, Default, PartialEq)]
struct Facts {
	kind: Option<Kind>,
	/// Where it leads, if not to itself.
	real: Option<Answer<Vec<u8>>>,
	link: Option<Answer<Vec<u8>>>,
	contents: Option<Answer<(u64, Digest)>>,
	names: Option<Answer<Digest>>,
	/// The types of the entries, in the order of the names.
	types: Option<Digest>,
}

/// Keep the answer to a question, unless it had another one before.
fn learn<T: PartialEq>(slot: &mut Option<T>, answer: T) -> bool {
	match slot {
		Some(known) => *known == answer,
		None => {
			*slot = Some(answer);
			true
		}
	}
}

/// Digest names in the order of their bytes: no part of an evaluation sees
/// the order that the filesystem has them in.
fn digest_names<'a>(secret: &Digest, names: impl Iterator<Item = &'a [u8]>) -> Digest {
	let mut hasher = blake3::Hasher::new_keyed(secret);
	for name in names {
		hasher.update(name);
		// No name has one.
		hasher.update(b"\0");
	}
	hasher.finalize().into()
}

fn type_code(file_type: &FileType) -> u8 {
	match file_type {
		FileType::Directory => b'd',
		FileType::Regular => b'f',
		FileType::Symlink => b'l',
		FileType::Unknown => b'?',
	}
}

/// Digests of the names and of the types of the entries of a directory.
fn digest_entries<N: AsRef<[u8]>>(secret: &Digest, entries: &[(N, u8)]) -> (Digest, Digest) {
	let mut sorted: Vec<(&[u8], u8)> = entries.iter().map(|(n, t)| (n.as_ref(), *t)).collect();
	sorted.sort_unstable();
	let types: Vec<u8> = sorted.iter().map(|(_, code)| *code).collect();
	(
		digest_names(secret, sorted.iter().map(|(name, _)| *name)),
		blake3::keyed_hash(secret, &types).into(),
	)
}

/// The value of a variable is digested with its name, so that two that have
/// the same value do not show it.
fn digest_variable(secret: &Digest, name: &[u8], value: &OsStr) -> Digest {
	let mut hasher = blake3::Hasher::new_keyed(secret);
	hasher.update(b"variable\0");
	hasher.update(name);
	hasher.update(b"\0");
	hasher.update(value.as_bytes());
	hasher.finalize().into()
}

/// The object in the store that `path` is or is in.
fn store_root(path: &[u8]) -> Option<&[u8]> {
	let store = nix_compat::store_path::store_dir().as_bytes();
	let name = path.strip_prefix(store)?.strip_prefix(b"/")?;
	let length = name.iter().position(|b| *b == b'/').unwrap_or(name.len());
	(length > 0 && !name.starts_with(b".")).then(|| &path[..store.len() + 1 + length])
}

static RECORDER: OnceLock<Mutex<Recorder>> = OnceLock::new();

fn recorder_of() -> MutexGuard<'static, Recorder> {
	RECORDER
		.get()
		.expect("the recorder is set before it is used")
		.lock()
		.unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// How far an evaluation is.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
	/// The inputs of a flake are resolved, which each run does again. What
	/// comes of it is in the request, except for the code that it evaluates.
	Locking,
	#[default]
	Whole,
	/// What follows uses the result.
	Over,
}

#[derive(Default)]
struct Recorder {
	phase: Phase,
	/// Pure evaluation: no variable of the environment has a value.
	pure: bool,
	/// Whether what the store says is recorded.
	real_store: bool,
	/// Where the files of the store can be.
	stores: Vec<PathBuf>,
	/// Store paths that were asked for and are valid.
	valid: BTreeSet<String>,
	/// Store paths that the evaluation needs in the store.
	made: BTreeSet<String>,
	references: BTreeMap<String, Option<Digest>>,
	/// What a run that reuses the result gives a temporary root.
	rooted: BTreeSet<String>,
	/// What has to be valid too.
	present: BTreeSet<String>,
	secret: Digest,
	search_path: Vec<String>,
	paths: HashMap<Vec<u8>, Facts>,
	/// Directories in the store that are known to be where they seem to be.
	settled: BTreeSet<Vec<u8>>,
	variables: BTreeMap<Vec<u8>, Option<Digest>>,
	/// Why the result cannot be reused: the first reason.
	refusal: Option<String>,
	refusals: u64,
	effects: BTreeMap<&'static str, u64>,
	probes: BTreeMap<&'static str, u64>,
	lookups: u64,
	missing_lookups: u64,
	filters: u64,
}

impl Recorder {
	fn refuse(&mut self, reason: impl Into<String>) {
		self.refusals += 1;
		self.refusal.get_or_insert_with(|| reason.into());
	}

	/// An event while the inputs of a flake are resolved. The run that reuses
	/// the result does all of this too, with its messages and its fetches.
	/// The code of the flake is kept from then on, so what it read counts. It
	/// is all in the store: pure evaluation reads nothing else.
	fn locking(&mut self, event: Ambient<'_>) {
		match event {
			Ambient::Probe { path, probe } => {
				if self.stores.iter().any(|store| path.starts_with(store)) {
					self.probe(path, probe);
				}
			}
			Ambient::Effect(
				"warning" | "trace" | "store: a path that is not valid" | "store: an archive",
			)
			| Ambient::Stored { .. }
			| Ambient::File { .. }
			| Ambient::Registry { .. }
			| Ambient::Fetch { .. }
			| Ambient::Begins { what: "fetch", .. }
			| Ambient::Env { hidden: true, .. } => {}
			Ambient::Effect(what) | Ambient::Begins { what, .. } => {
				self.refuse(format!("effect while locking: {what}"));
			}
			// Pure evaluation starts without one.
			Ambient::LookupPath { entries: [] } => {}
			Ambient::LookupPath { .. } | Ambient::Lookup { .. } => {
				self.refuse("locking used the lookup path");
			}
			Ambient::Env { .. } => self.refuse("locking used the environment"),
			Ambient::Builtin { name, .. } => {
				self.refuse(format!("locking used builtins.{name}"));
			}
		}
	}

	fn event(&mut self, event: Ambient<'_>) {
		match self.phase {
			Phase::Locking => return self.locking(event),
			Phase::Over => return,
			Phase::Whole => {}
		}
		match event {
			Ambient::Stored { .. } if !self.real_store => {
				self.refuse("a store was asked");
			}
			Ambient::Stored { path, said } => match said {
				Stored::Valid => {
					self.valid.insert(path.to_owned());
				}
				Stored::Made => {
					self.made.insert(path.to_owned());
				}
				Stored::References(references) => {
					let references = references.map(|all| digest_references(&self.secret, all));
					let before = self.references.insert(path.to_owned(), references);
					if before.is_some_and(|before| before != references) {
						self.refuse("a store path changed during the evaluation");
					}
				}
			},
			Ambient::Env { hidden: true, .. } if self.pure => {}
			Ambient::Probe { path, probe } => self.probe(path, probe),
			Ambient::Effect(what) => {
				*self.effects.entry(what).or_default() += 1;
				self.refuse(format!("effect: {what}"));
			}
			Ambient::Env {
				name,
				value,
				hidden,
			} => {
				let digest =
					value.map(|value| digest_variable(&self.secret, name.as_bytes(), value));
				let before = self
					.variables
					.insert(name.as_bytes().to_vec(), digest)
					.is_some_and(|before| before != digest);
				if hidden || before {
					self.refuse("a variable of the environment is hidden or changed");
				}
			}
			// The probes say what these found.
			Ambient::Lookup { missing, .. } => {
				self.lookups += 1;
				self.missing_lookups += u64::from(missing);
			}
			Ambient::LookupPath { entries } => {
				if entries != self.search_path {
					self.refuse("the lookup path changed");
				}
			}
			Ambient::File { .. } => {}
			// The filter gets its arguments from probes.
			Ambient::Begins { what: "filter", .. } => self.filters += 1,
			Ambient::Begins { what, .. } => {
				*self.effects.entry(what).or_default() += 1;
				self.refuse(format!("effect: {what}"));
			}
			Ambient::Builtin { name, .. } => {
				self.refuse(format!("the value of builtins.{name} was used"))
			}
			Ambient::Registry { .. } => self.refuse("effect: registry"),
			// A fetch says that it begins. Without that, this was in the store.
			Ambient::Fetch { .. } if self.real_store => {}
			Ambient::Fetch { .. } => self.refuse("effect: fetch"),
		}
	}

	fn fact(&mut self, path: &Path, learn: impl FnOnce(&mut Facts) -> bool) {
		let facts = match self.paths.get_mut(path.as_os_str().as_bytes()) {
			Some(facts) => facts,
			None => self
				.paths
				.entry(path.as_os_str().as_bytes().to_vec())
				.or_default(),
		};
		if !learn(facts) {
			self.refuse("a file changed during the evaluation");
		}
	}

	fn kind(&mut self, path: &Path, kind: Kind) {
		self.fact(path, |facts| match facts.kind {
			None => {
				facts.kind = Some(kind);
				true
			}
			Some(known) if known == Kind::Plain && known.matches(kind) => {
				facts.kind = Some(kind);
				true
			}
			Some(known) => known == kind || kind == Kind::Plain && kind.matches(known),
		});
	}

	fn probe(&mut self, path: &Path, probe: Probe<'_>) {
		if !path.is_absolute() {
			return self.refuse("a file was named relative to the working directory");
		}
		let (name, error) = match &probe {
			Probe::Kind(answer) => ("kind", answer.as_ref().err()),
			Probe::Real(answer) => ("real", answer.as_ref().err()),
			Probe::Link(answer) => ("link", answer.as_ref().err()),
			Probe::Contents(answer) => ("contents", answer.as_ref().err()),
			Probe::Names(answer) => ("names", answer.as_ref().err()),
			Probe::Entries(answer) => ("entries", answer.as_ref().err()),
		};
		*self.probes.entry(name).or_default() += 1;
		if let Some(error) = error {
			let code = errno(error);
			let absent = matches!(code, libc::ENOENT | libc::ENOTDIR);
			// What is not a link says so like this.
			if !absent && !(name == "link" && code == libc::EINVAL) {
				self.refuse(format!("a file could not be read: {:?}", error.kind()));
			}
		}
		let secret = self.secret;
		let bytes = |path: &Path| path.as_os_str().as_bytes().to_vec();
		match probe {
			Probe::Kind(answer) => {
				let kind = match answer {
					Ok((file_type, executable)) => Kind::new(&file_type, executable),
					Err(error) => Kind::Error(errno(error)),
				};
				self.kind(path, kind);
			}
			Probe::Real(Ok(real)) if real.as_os_str() == path.as_os_str() => {
				self.itself(path);
				return;
			}
			Probe::Real(answer) => {
				let answer = answer.map(bytes).map_err(errno);
				self.fact(path, |facts| learn(&mut facts.real, answer));
			}
			Probe::Link(answer) => {
				let answer = answer.map(bytes).map_err(errno);
				self.fact(path, |facts| learn(&mut facts.link, answer));
			}
			Probe::Contents(answer) => {
				// A pipe gives its contents once, so a check of them would take
				// them from the evaluation that follows it.
				if answer.is_ok() && !leads_to_file(path) {
					self.refuse("something other than a regular file was read");
				}
				let answer = answer
					.map(|contents| {
						(
							contents.len() as u64,
							blake3::keyed_hash(&secret, contents).into(),
						)
					})
					.map_err(errno);
				self.fact(path, |facts| learn(&mut facts.contents, answer));
			}
			Probe::Names(answer) => {
				let answer = answer
					.map(|names| {
						let mut names: Vec<&[u8]> =
							names.iter().map(|name| name.as_bytes()).collect();
						names.sort_unstable();
						digest_names(&secret, names.into_iter())
					})
					.map_err(errno);
				self.fact(path, |facts| learn(&mut facts.names, answer));
			}
			Probe::Entries(answer) => {
				let answer = answer
					.map(|entries| {
						let entries: Vec<(&[u8], u8)> = entries
							.iter()
							.map(|(name, file_type)| (name.as_ref(), type_code(file_type)))
							.collect();
						digest_entries(&secret, &entries)
					})
					.map_err(errno);
				self.fact(path, |facts| {
					let types = answer.as_ref().ok().map(|(_, types)| *types);
					learn(&mut facts.names, answer.map(|(names, _)| names))
						&& types.is_none_or(|types| learn(&mut facts.types, types))
				});
			}
		}
		self.settle(path);
	}

	/// `path` leads to itself, so what is above it are directories.
	fn itself(&mut self, path: &Path) {
		self.kind(path, Kind::Plain);
		for above in path.ancestors().skip(1) {
			let known = self
				.paths
				.get(above.as_os_str().as_bytes())
				.is_some_and(|facts| facts.kind == Some(Kind::Directory));
			if known {
				break;
			}
			self.kind(above, Kind::Directory);
		}
	}

	/// Note where the directory of `path` leads if it is in the store: a link
	/// in an object that cannot change may lead to what can.
	fn settle(&mut self, path: &Path) {
		let Some(root) = store_root(path.as_os_str().as_bytes()).map(<[u8]>::to_vec) else {
			return;
		};
		for above in path.ancestors().skip(1) {
			let bytes = above.as_os_str().as_bytes();
			if !bytes.starts_with(&root) || self.settled.contains(bytes) {
				return;
			}
			self.settled.insert(bytes.to_vec());
			match fs::canonicalize(above) {
				Ok(real) if real == above => return self.itself(above),
				Ok(real) => {
					let real = real.as_os_str().as_bytes().to_vec();
					return self.fact(above, |facts| learn(&mut facts.real, Ok(real)));
				}
				Err(error) if Kind::of(above) == Kind::Symlink => {
					let error = errno(&error);
					return self.fact(above, |facts| learn(&mut facts.real, Err(error)));
				}
				// It is not there, so what is above it decides.
				Err(_) => {}
			}
		}
	}

	/// Work out which store paths have to be there for `selected` to be a
	/// result again: those it names, and those the evaluation asked for or
	/// added.
	fn settle_store(
		&mut self,
		store: &dyn Store,
		closures: Closures,
		selected: &BTreeSet<StorePath>,
	) -> Result<(), String> {
		let fail = |error: noxi_store::Error| format!("the store: {error}");
		// A valid path has valid references. Only those of a path that has
		// its contents in its name stay the same if it is made again.
		let mut closure = BTreeSet::new();
		let mut pending: Vec<StorePath> = selected.iter().cloned().collect();
		while let Some(path) = pending.pop() {
			if !closure.insert(path.to_absolute_path()) {
				continue;
			}
			let info = store
				.query_path_info(&path)
				.map_err(fail)?
				.ok_or("a path of the result is not valid")?;
			if info.ca.is_some() {
				pending.extend(info.references);
			}
		}
		let needed = std::mem::take(&mut self.valid)
			.into_iter()
			.chain(std::mem::take(&mut self.made));
		let (inside, outside): (BTreeSet<_>, BTreeSet<_>) =
			needed.partition(|path| closure.contains(path));
		self.rooted = outside;
		self.rooted
			.extend(selected.iter().map(StorePath::to_absolute_path));
		self.present = match closures {
			Closures::Local => BTreeSet::new(),
			// What this process cannot see is not relied on.
			Closures::Daemon => inside.difference(&self.rooted).cloned().collect(),
		};
		Ok(())
	}

	/// Counts for a person, without anything that could be a secret.
	fn summary(&self) -> serde_json::Value {
		#[derive(Default)]
		struct Class {
			roots: BTreeSet<Vec<u8>>,
			paths: u64,
			files: u64,
			bytes: u64,
			directories: u64,
			links: u64,
			missing: u64,
		}
		let (mut store, mut others) = (Class::default(), Class::default());
		for (path, facts) in &self.paths {
			let class = match store_root(path) {
				Some(root) => {
					store.roots.insert(root.to_vec());
					&mut store
				}
				None => &mut others,
			};
			class.paths += 1;
			if let Some(Ok((size, _))) = facts.contents {
				class.files += 1;
				class.bytes += size;
			}
			class.directories += u64::from(matches!(facts.names, Some(Ok(_))));
			class.links +=
				u64::from(matches!(facts.real, Some(Ok(_))) || facts.kind == Some(Kind::Symlink));
			class.missing += u64::from(matches!(facts.kind, Some(Kind::Error(_))));
		}
		let show = |class: Class| {
			json!({
				"roots": class.roots.len(),
				"paths": class.paths,
				"files_read": class.files,
				"bytes_read": class.bytes,
				"directories_listed": class.directories,
				"links": class.links,
				"missing": class.missing,
			})
		};
		json!({
			"reusable": self.refusal.is_none(),
			"first_refusal": self.refusal,
			"refusals": self.refusals,
			"effects": self.effects,
			"store_objects": show(store),
			"other_files": show(others),
			"environment": self.variables.iter().map(|(name, value)| {
				json!({"name": String::from_utf8_lossy(name), "set": value.is_some()})
			}).collect::<Vec<_>>(),
			"lookups": self.lookups,
			"lookups_without_file": self.missing_lookups,
			"filtered_copies": self.filters,
			"probes": self.probes,
			"store_paths_asked_for": self.valid.len(),
			"store_paths_made": self.made.len(),
			"store_paths_with_references": self.references.len(),
		})
	}
}

/// What was recorded of one evaluation.
#[derive(Debug, Default, PartialEq)]
struct Record {
	output: Vec<u8>,
	variables: Vec<(Vec<u8>, Option<Digest>)>,
	paths: Vec<(Vec<u8>, Facts)>,
	/// Store paths that need a temporary root and have to be valid.
	rooted: Vec<String>,
	/// Store paths that have to be valid.
	present: Vec<String>,
	references: Vec<(String, Option<Digest>)>,
}

/// What a check looked at.
#[derive(Default)]
struct Checked {
	paths: u64,
	/// Paths that were taken to be as they were, and the objects they are in.
	trusted: u64,
	roots: u64,
	files: u64,
	directories: u64,
	bytes: u64,
}

/// A digest of the references of a store path, which are in order.
fn digest_references(secret: &Digest, references: &[String]) -> Digest {
	digest_names(secret, references.iter().map(|path| path.as_bytes()))
}

fn store_path(path: &str) -> Result<StorePath, String> {
	StorePath::from_absolute_path(path.as_bytes()).map_err(|_| "the record is damaged".into())
}

impl Record {
	/// Give the store paths a root, and then see that they are there: in this
	/// order nothing can collect them in between.
	fn check_store(&self, secret: &Digest, store: &dyn Store) -> Result<(), String> {
		let fail = |error: noxi_store::Error| format!("the store: {error}");
		let mut needed = BTreeSet::new();
		for path in &self.rooted {
			let path = store_path(path)?;
			store.add_temp_root(&path).map_err(fail)?;
			needed.insert(path);
		}
		for path in &self.present {
			needed.insert(store_path(path)?);
		}
		let valid = store.query_valid_paths(&needed).map_err(fail)?;
		if let Some(path) = needed.difference(&valid).next() {
			return Err(format!("'{}' is not valid", path.to_absolute_path()));
		}
		for (path, known) in &self.references {
			let now = store
				.query_path_info(&store_path(path)?)
				.map_err(fail)?
				.map(|info| {
					let references: Vec<String> = info
						.references
						.iter()
						.map(StorePath::to_absolute_path)
						.collect();
					digest_references(secret, &references)
				});
			if now != *known {
				return Err(format!("the references of '{path}' changed"));
			}
		}
		Ok(())
	}

	fn check(&self, secret: &Digest, trust_store: bool) -> Result<Checked, String> {
		for (name, digest) in &self.variables {
			let now = std::env::var_os(OsStr::from_bytes(name))
				.map(|value| digest_variable(secret, name, &value));
			if now != *digest {
				return Err("a variable of the environment changed".into());
			}
		}
		let mut total = Checked::default();
		let trusted = if trust_store {
			self.trusted_roots()
		} else {
			BTreeSet::new()
		};
		total.roots = trusted.len() as u64;
		let remaining: Vec<&(Vec<u8>, Facts)> = self
			.paths
			.iter()
			.filter(|(path, _)| {
				let trusted = !trusted.is_empty()
					&& store_root(path).is_some_and(|root| trusted.contains(root));
				total.trusted += u64::from(trusted);
				!trusted
			})
			.collect();
		let threads = std::env::var(THREADS)
			.ok()
			.and_then(|threads| threads.parse().ok())
			.unwrap_or(1_usize)
			.clamp(1, 16);
		let part = remaining.len().div_ceil(threads * 8).max(1);
		let next = std::sync::atomic::AtomicUsize::new(0);
		let failed = std::sync::atomic::AtomicBool::new(false);
		let work = || {
			use std::sync::atomic::Ordering::Relaxed;
			let mut checked = Checked::default();
			let mut buffer = Vec::new();
			while !failed.load(Relaxed)
				&& let Some(part) = remaining.chunks(part).nth(next.fetch_add(1, Relaxed))
			{
				for (path, facts) in part {
					if let Err(what) = facts.check(secret, path, &mut buffer, &mut checked) {
						failed.store(true, Relaxed);
						return Err(format!(
							"{what} of '{}' changed",
							String::from_utf8_lossy(path)
						));
					}
				}
			}
			Ok(checked)
		};
		let parts = std::thread::scope(|scope| {
			let others: Vec<_> = (1..threads).map(|_| scope.spawn(work)).collect();
			let mut parts = vec![work()];
			parts.extend(others.into_iter().map(|other| {
				other
					.join()
					.unwrap_or_else(|_| Err("a check ended early".into()))
			}));
			parts
		});
		for part in parts {
			let part = part?;
			total.paths += part.paths;
			total.files += part.files;
			total.directories += part.directories;
			total.bytes += part.bytes;
		}
		Ok(total)
	}

	/// The store objects that nobody but root can have changed since, unless
	/// something in them leads out of them.
	fn trusted_roots(&self) -> BTreeSet<&[u8]> {
		let read_only = |metadata: &fs::Metadata| metadata.mode() & 0o222 == 0;
		let store = Path::new(nix_compat::store_path::store_dir());
		if !fs::symlink_metadata(store).is_ok_and(|metadata| {
			metadata.is_dir() && metadata.uid() == 0 && metadata.mode() & 0o002 == 0
		}) {
			return BTreeSet::new();
		}
		let mut roots = BTreeMap::new();
		for (path, facts) in &self.paths {
			let Some(root) = store_root(path) else {
				continue;
			};
			let inside = match &facts.real {
				None => true,
				Some(Ok(real)) => store_root(real) == Some(root),
				Some(Err(_)) => false,
			};
			let trusted = roots.entry(root).or_insert_with(|| {
				fs::symlink_metadata(OsStr::from_bytes(root)).is_ok_and(|metadata| {
					metadata.uid() == 0
						&& metadata.mtime() == 1
						&& !metadata.is_symlink()
						&& read_only(&metadata)
				})
			});
			*trusted &= inside;
		}
		roots
			.into_iter()
			.filter_map(|(root, trusted)| trusted.then_some(root))
			.collect()
	}
}

impl Facts {
	/// Ask the same questions again. An error names the first other answer.
	fn check(
		&self,
		secret: &Digest,
		path: &[u8],
		buffer: &mut Vec<u8>,
		checked: &mut Checked,
	) -> Result<(), &'static str> {
		let path = Path::new(OsStr::from_bytes(path));
		checked.paths += 1;
		let same = |same: bool, what| if same { Ok(()) } else { Err(what) };
		let mut contents = self.contents.as_ref();
		match (self.kind, contents) {
			(Some(kind @ (Kind::Plain | Kind::Regular | Kind::Executable)), Some(Ok(known))) => {
				// Before it is opened, which something else could notice.
				let now = Kind::of(path);
				same(
					kind.matches(now) && matches!(now, Kind::Regular | Kind::Executable),
					"the type",
				)?;
				let file = fs::OpenOptions::new()
					.read(true)
					.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
					.open(path)
					.map_err(|_| "the type")?;
				same(
					digest_file(secret, file, known.0, buffer) == Ok(*known),
					"the contents",
				)?;
				checked.files += 1;
				checked.bytes += known.0;
				contents = None;
			}
			(Some(kind), _) => same(kind.matches(Kind::of(path)), "the type")?,
			(None, _) => {}
		}
		if let Some(known) = &self.real {
			let now = fs::canonicalize(path);
			let now = now.as_ref().map(|real| real.as_os_str().as_bytes());
			same(
				now.map_err(errno) == known.as_deref().map_err(|e| *e),
				"the place",
			)?;
		}
		if let Some(known) = &self.link {
			let now = fs::read_link(path);
			let now = now.as_ref().map(|target| target.as_os_str().as_bytes());
			same(
				now.map_err(errno) == known.as_deref().map_err(|e| *e),
				"the target",
			)?;
		}
		if let Some(known) = contents {
			let size = known.map_or(0, |(size, _)| size);
			let now = fs::metadata(path)
				.map_err(|error| errno(&error))
				.and_then(|metadata| match metadata.is_file() {
					true => fs::File::open(path).map_err(|error| errno(&error)),
					// No record has this error.
					false => Err(-1),
				})
				.and_then(|file| digest_file(secret, file, size, buffer));
			same(now == *known, "the contents")?;
			checked.files += 1;
			checked.bytes += size;
		}
		if let Some(known) = &self.names {
			let now = fs::read_dir(path)
				.and_then(|entries| {
					entries
						.map(|entry| {
							let entry = entry?;
							// The type costs nothing where the directory has it.
							let code = match self.types {
								Some(_) => type_code(&entry.file_type()?.into()),
								None => 0,
							};
							Ok((entry.file_name(), code))
						})
						.collect::<io::Result<Vec<(OsString, u8)>>>()
				})
				.map(|entries| {
					let entries: Vec<(&[u8], u8)> =
						entries.iter().map(|(n, t)| (n.as_bytes(), *t)).collect();
					digest_entries(secret, &entries)
				})
				.map_err(|error| errno(&error));
			same(
				now.as_ref().map(|(names, _)| names).map_err(|e| *e)
					== known.as_ref().map_err(|e| *e),
				"the entries",
			)?;
			if let (Some(known), Ok((_, types))) = (&self.types, &now) {
				same(known == types, "the types of the entries")?;
			}
			checked.directories += 1;
		}
		Ok(())
	}
}

/// The size and the digest of a file that had `size` bytes. A file that grew
/// is read no further than it takes to see that.
fn digest_file(
	secret: &Digest,
	file: fs::File,
	size: u64,
	buffer: &mut Vec<u8>,
) -> Answer<(u64, Digest)> {
	buffer.clear();
	buffer.reserve(size as usize + 1);
	file.take(size + 1)
		.read_to_end(buffer)
		.map_err(|error| errno(&error))?;
	Ok((
		buffer.len() as u64,
		blake3::keyed_hash(secret, buffer).into(),
	))
}

/// Writes a record. Numbers take seven bits of each byte, and each path says
/// how much of the one before it starts with.
#[derive(Default)]
struct Encoder(Vec<u8>);

impl Encoder {
	fn number(&mut self, mut number: u64) {
		while number >= 0x80 {
			self.0.push(number as u8 | 0x80);
			number >>= 7;
		}
		self.0.push(number as u8);
	}

	fn bytes(&mut self, bytes: &[u8]) {
		self.number(bytes.len() as u64);
		self.0.extend_from_slice(bytes);
	}

	fn digest(&mut self, digest: &Option<Digest>) {
		self.0.push(u8::from(digest.is_some()));
		self.0
			.extend_from_slice(digest.as_ref().map_or(&[], |digest| digest));
	}

	fn answer<T>(&mut self, answer: &Answer<T>, put: impl FnOnce(&mut Self, &T)) {
		match answer {
			Ok(value) => {
				self.number(0);
				put(self, value);
			}
			// An error that has no number was refused.
			Err(code) => self.number(u64::from(code.unsigned_abs())),
		}
	}

	fn facts(&mut self, facts: &Facts) {
		let present = [
			facts.kind.is_some(),
			facts.real.is_some(),
			facts.link.is_some(),
			facts.contents.is_some(),
			facts.names.is_some(),
			facts.types.is_some(),
		];
		self.0.push(
			present
				.iter()
				.enumerate()
				.map(|(bit, present)| u8::from(*present) << bit)
				.sum(),
		);
		if let Some(kind) = facts.kind {
			self.number(match kind {
				Kind::Directory => 0,
				Kind::Regular => 1,
				Kind::Executable => 2,
				Kind::Symlink => 3,
				Kind::Other => 4,
				Kind::Plain => 5,
				Kind::Error(code) => 6 + u64::from(code.unsigned_abs()),
			});
		}
		for target in [&facts.real, &facts.link].into_iter().flatten() {
			self.answer(target, |to, target| to.bytes(target));
		}
		if let Some(contents) = &facts.contents {
			self.answer(contents, |to, (size, digest)| {
				to.number(*size);
				to.0.extend_from_slice(digest);
			});
		}
		if let Some(names) = &facts.names {
			self.answer(names, |to, digest| to.0.extend_from_slice(digest));
		}
		if let Some(types) = &facts.types {
			self.0.extend_from_slice(types);
		}
	}
}

/// Reads a record. Each part is `None` if the record does not have it.
struct Decoder<'a>(&'a [u8]);

impl<'a> Decoder<'a> {
	fn take(&mut self, size: usize) -> Option<&'a [u8]> {
		let (taken, rest) = self.0.split_at_checked(size)?;
		self.0 = rest;
		Some(taken)
	}

	fn number(&mut self) -> Option<u64> {
		let mut number = 0;
		for shift in (0..63).step_by(7) {
			let byte = self.take(1)?[0];
			number |= u64::from(byte & 0x7f) << shift;
			if byte < 0x80 {
				return Some(number);
			}
		}
		None
	}

	fn bytes(&mut self) -> Option<&'a [u8]> {
		let size = self.number()?;
		self.take(usize::try_from(size).ok()?)
	}

	fn digest(&mut self) -> Option<Digest> {
		self.take(32)?.try_into().ok()
	}

	fn optional_digest(&mut self) -> Option<Option<Digest>> {
		Some(match self.take(1)?[0] {
			0 => None,
			_ => Some(self.digest()?),
		})
	}

	fn text(&mut self) -> Option<String> {
		String::from_utf8(self.bytes()?.to_vec()).ok()
	}

	fn answer<T>(&mut self, get: impl FnOnce(&mut Self) -> Option<T>) -> Option<Answer<T>> {
		match self.number()? {
			0 => get(self).map(Ok),
			code => Some(Err(i32::try_from(code).ok()?)),
		}
	}

	fn facts(&mut self) -> Option<Facts> {
		let present = self.take(1)?[0];
		let mut facts = Facts::default();
		if present & 1 != 0 {
			facts.kind = Some(match self.number()? {
				0 => Kind::Directory,
				1 => Kind::Regular,
				2 => Kind::Executable,
				3 => Kind::Symlink,
				4 => Kind::Other,
				5 => Kind::Plain,
				code => Kind::Error(i32::try_from(code - 6).ok()?),
			});
		}
		if present & 2 != 0 {
			facts.real = Some(self.answer(|from| from.bytes().map(<[u8]>::to_vec))?);
		}
		if present & 4 != 0 {
			facts.link = Some(self.answer(|from| from.bytes().map(<[u8]>::to_vec))?);
		}
		if present & 8 != 0 {
			facts.contents = Some(self.answer(|from| Some((from.number()?, from.digest()?)))?);
		}
		if present & 16 != 0 {
			facts.names = Some(self.answer(Self::digest)?);
		}
		if present & 32 != 0 {
			facts.types = Some(self.digest()?);
		}
		Some(facts)
	}
}

impl Record {
	/// The record of what `recorder` heard, with a digest that only this user
	/// can make.
	fn encode(key: &Digest, recorder: &Recorder, output: &[u8]) -> Vec<u8> {
		let mut to = Encoder(MAGIC.to_vec());
		to.0.extend_from_slice(key);
		to.bytes(output);
		to.number(recorder.variables.len() as u64);
		for (name, digest) in &recorder.variables {
			to.bytes(name);
			to.digest(digest);
		}
		let mut paths: Vec<_> = recorder.paths.iter().collect();
		paths.sort_unstable_by_key(|(path, _)| *path);
		to.number(paths.len() as u64);
		let mut before: &[u8] = b"";
		for (path, facts) in paths {
			let shared = before.iter().zip(path).take_while(|(a, b)| a == b).count();
			to.number(shared as u64);
			to.bytes(&path[shared..]);
			to.facts(facts);
			before = path;
		}
		for paths in [&recorder.rooted, &recorder.present] {
			to.number(paths.len() as u64);
			for path in paths {
				to.bytes(path.as_bytes());
			}
		}
		to.number(recorder.references.len() as u64);
		for (path, digest) in &recorder.references {
			to.bytes(path.as_bytes());
			to.digest(digest);
		}
		let digest = blake3::keyed_hash(&recorder.secret, &to.0);
		to.0.extend_from_slice(digest.as_bytes());
		to.0
	}

	fn decode(secret: &Digest, key: &Digest, bytes: &[u8]) -> Option<Self> {
		let (body, digest) = bytes.split_last_chunk::<32>()?;
		// The comparison of two `Hash` takes the same time for each digest.
		if blake3::keyed_hash(secret, body) != *digest {
			return None;
		}
		let mut from = Decoder(body.strip_prefix(MAGIC)?.strip_prefix(key)?);
		let mut record = Record {
			output: from.bytes()?.to_vec(),
			..Record::default()
		};
		for _ in 0..from.number()? {
			let name = from.bytes()?.to_vec();
			let digest = from.optional_digest()?;
			record.variables.push((name, digest));
		}
		for _ in 0..from.number()? {
			let shared = usize::try_from(from.number()?).ok()?;
			let mut path = match record.paths.last() {
				Some((before, _)) => before.get(..shared)?.to_vec(),
				None => Vec::new(),
			};
			path.extend_from_slice(from.bytes()?);
			let facts = from.facts()?;
			record.paths.push((path, facts));
		}
		for _ in 0..from.number()? {
			record.rooted.push(from.text()?);
		}
		for _ in 0..from.number()? {
			record.present.push(from.text()?);
		}
		for _ in 0..from.number()? {
			let path = from.text()?;
			record.references.push((path, from.optional_digest()?));
		}
		from.0.is_empty().then_some(record)
	}
}

/// Where the records of this user are.
struct Directory {
	path: PathBuf,
	/// Without it the digests in a record say nothing, and none can be made.
	secret: Digest,
}

/// Whether only this user can have written the file.
fn private(metadata: &fs::Metadata) -> bool {
	// SAFETY: it has no preconditions.
	metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o022 == 0
}

fn read_private(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
	let file = fs::OpenOptions::new()
		.read(true)
		.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
		.open(path)?;
	let metadata = file.metadata()?;
	if !metadata.is_file() || !private(&metadata) || metadata.len() > limit {
		return Err(io::Error::other("it is not a file of this user's own"));
	}
	let mut bytes = Vec::with_capacity(metadata.len() as usize + 1);
	file.take(limit).read_to_end(&mut bytes)?;
	Ok(bytes)
}

impl Directory {
	fn open() -> Result<Self, String> {
		let variable = |name| {
			std::env::var_os(name)
				.map(PathBuf::from)
				.filter(|path| path.is_absolute())
		};
		let path = variable(DIR)
			.or_else(|| {
				variable("XDG_CACHE_HOME")
					.or_else(|| Some(variable("HOME")?.join(".cache")))
					.map(|cache| cache.join("noxi/evaluations"))
			})
			.ok_or("there is no directory for the records")?;
		let fail = |error: io::Error| format!("the directory of the records: {error}");
		if fs::symlink_metadata(&path).is_err() {
			fs::DirBuilder::new()
				.recursive(true)
				.mode(0o700)
				.create(&path)
				.map_err(fail)?;
		}
		let metadata = fs::symlink_metadata(&path).map_err(fail)?;
		if !metadata.is_dir() || !private(&metadata) {
			return Err("others can write to the directory of the records".into());
		}
		let mut directory = Self {
			path,
			secret: Digest::default(),
		};
		let key = directory.path.join("key");
		let read = || {
			read_private(&key, 64)
				.ok()
				.and_then(|secret| Digest::try_from(secret).ok())
		};
		directory.secret = match read() {
			Some(secret) => secret,
			None => {
				let mut secret = Digest::default();
				fs::File::open("/dev/urandom")
					.and_then(|mut random| random.read_exact(&mut secret))
					.map_err(fail)?;
				directory.write("key", &secret).map_err(fail)?;
				// Another process may have written its own after that.
				read().ok_or("the key of the records cannot be read")?
			}
		};
		Ok(directory)
	}

	/// Write a file that others see whole or not at all.
	fn write(&self, name: &str, contents: &[u8]) -> io::Result<()> {
		let mut file = tempfile::Builder::new()
			.prefix(".new-")
			.tempfile_in(&self.path)?;
		file.write_all(contents)?;
		file.persist(self.path.join(name))
			.map_err(|error| error.error)?;
		Ok(())
	}

	fn read(&self, request: &Request) -> Result<Record, String> {
		let bytes = read_private(
			&self.path.join(format!("{}.record", request.name())),
			MAX_RECORD,
		)
		.map_err(|error| format!("there is no record: {:?}", error.kind()))?;
		Record::decode(&self.secret, &request.key, &bytes)
			.ok_or_else(|| "the record is damaged".into())
	}

	fn publish(
		&self,
		request: &Request,
		recorder: &Recorder,
		output: &[u8],
	) -> Result<u64, String> {
		let record = Record::encode(&request.key, recorder, output);
		let size = record.len() as u64;
		if size > MAX_RECORD {
			return Err("the record is too large".into());
		}
		self.make_room(size);
		self.write(&format!("{}.record", request.name()), &record)
			.map_err(|error| format!("the record cannot be written: {error}"))?;
		Ok(size)
	}

	/// Remove the oldest records until one of `size` bytes fits.
	fn make_room(&self, size: u64) {
		let Ok(entries) = fs::read_dir(&self.path) else {
			return;
		};
		let mut records: Vec<_> = entries
			.flatten()
			.filter(|entry| {
				Path::new(&entry.file_name())
					.extension()
					.is_some_and(|extension| extension == "record")
			})
			.filter_map(|entry| {
				let metadata = entry.metadata().ok()?;
				Some((metadata.modified().ok()?, metadata.len(), entry.path()))
			})
			.collect();
		records.sort_unstable();
		let mut total: u64 = records.iter().map(|(_, size, _)| size).sum();
		for (_, length, path) in records {
			if total + size <= MAX_TOTAL {
				break;
			}
			if fs::remove_file(path).is_ok() {
				total -= length;
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A record reads back as it was written, and not at all if a byte of it
	/// is another, a part is missing or it is for another request.
	#[test]
	fn records_are_whole_or_nothing() {
		let mut recorder = Recorder {
			secret: [7; 32],
			..Recorder::default()
		};
		let facts = Facts {
			kind: Some(Kind::Executable),
			real: Some(Ok(b"/b".to_vec())),
			link: Some(Err(libc::EINVAL)),
			contents: Some(Ok((300, [1; 32]))),
			names: Some(Err(libc::ENOTDIR)),
			types: Some([2; 32]),
		};
		let missing = Facts {
			kind: Some(Kind::Error(libc::ENOENT)),
			..Facts::default()
		};
		recorder.paths.insert(b"/a/b".to_vec(), facts.clone());
		recorder.paths.insert(b"/a/\xff".to_vec(), missing.clone());
		recorder.variables.insert(b"SET".to_vec(), Some([3; 32]));
		recorder.variables.insert(b"UNSET".to_vec(), None);
		recorder.rooted.insert("/nix/store/a".into());
		recorder.present.insert("/nix/store/b".into());
		recorder
			.references
			.insert("/nix/store/c".into(), Some([4; 32]));
		recorder.references.insert("/nix/store/d".into(), None);
		let bytes = Record::encode(&[9; 32], &recorder, b"[]\n");
		assert_eq!(
			Record::decode(&[7; 32], &[9; 32], &bytes),
			Some(Record {
				output: b"[]\n".to_vec(),
				variables: vec![(b"SET".to_vec(), Some([3; 32])), (b"UNSET".to_vec(), None),],
				paths: vec![(b"/a/b".to_vec(), facts), (b"/a/\xff".to_vec(), missing)],
				rooted: vec!["/nix/store/a".into()],
				present: vec!["/nix/store/b".into()],
				references: vec![
					("/nix/store/c".into(), Some([4; 32])),
					("/nix/store/d".into(), None),
				],
			})
		);
		assert_eq!(Record::decode(&[7; 32], &[8; 32], &bytes), None);
		assert_eq!(Record::decode(&[6; 32], &[9; 32], &bytes), None);
		for at in 0..bytes.len() {
			assert_eq!(Record::decode(&[7; 32], &[9; 32], &bytes[..at]), None);
			let mut damaged = bytes.clone();
			damaged[at] ^= 1;
			assert_eq!(Record::decode(&[7; 32], &[9; 32], &damaged), None);
		}
	}
}
