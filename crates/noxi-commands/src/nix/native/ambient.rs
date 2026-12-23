//! `noxi inputs ambient`: what one command's evaluation took from the
//! machine rather than from its sources, found out by running it with the
//! evaluator's ambient observer. [`super::compare`] compares two of its
//! reports.
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Mutex;

use nix_compat::nixcpp::settings::{SettingInfo, Settings};
use nix_compat::nixhash::{HashAlgo, NixHashDigester};
use nix_compat::store_path::{StorePath, store_dir};
use noxi_eval::ambient::{self, Ambient, Seen};
use serde_json::{Value, json};

use super::super::args;
use super::super::command_store::{self, print_json};
use super::scratch::{self, Ended, Scratch};
use super::seal::{self, Origin, Secrets, Shown};
use super::{Arguments, plural, trial};
use crate::cli::Failure;

pub(super) const USAGE: &str = "Usage: noxi inputs ambient [--json] [--key-file FILE] [--show-values] [--project DIR] -- COMMAND [ARG...]

Run a command of noxi and report what its evaluation took from this machine
instead of from its sources: lookup path entries (NIX_PATH, -I, channels),
registry lookups of indirect flake references, environment variables,
builtins.currentSystem and builtins.currentTime, fetches that were not
locked, and files outside the project and the store. COMMAND is one of eval,
build, env show, flake show, flake check and flake metadata, written as it is
after `noxi`. build runs with --dry-run, flake check with --no-build, and no
lock files are written.

Values of environment variables are never shown unless --show-values is
given. A text that could hold a value or a credential is left out as a whole:
error messages once the evaluation read a variable or an outside file, code
and arguments of the command, user names, passwords and unknown parameters of
URLs, and paths that the evaluation made of something else than its sources.
--json says why each was left out. With --key-file, each value, outside file
and left out text gets a keyed digest (HMAC-SHA-256), so that reports made
with the same key on two machines can be compared without showing them.

  --json          print the report as JSON, for `noxi inputs compare`
  --key-file F    the secret key for digests; use the same file on both machines
  --show-values   show the values of environment variables, error messages and
                  the arguments of the command
  --project DIR   files below DIR are part of the project (default: the Git
                  work tree of the current directory, or the directory)

The exit status is 0 if the command succeeded, 1 if it failed (the report then
covers what was evaluated before the failure).";

/// The hidden command that runs a command with the observer:
/// `RECORD KEYFILE|- PROJECT ARG...`.
pub(super) const WORKFLOW: &str = "__noxi_ambient_workflow";

const COMMANDS: &[&[&str]] = &[
	&["build"],
	&["env", "show"],
	&["eval"],
	&["flake", "check"],
	&["flake", "metadata"],
	&["flake", "show"],
];

/// Settings that change what an evaluation sees. Settings that can hold
/// secrets, such as `access-tokens` and `impure-env`, are not listed.
pub(super) const SETTINGS: &[&str] = &[
	"system",
	"eval-system",
	"pure-eval",
	"restrict-eval",
	"nix-path",
	"flake-registry",
	"use-registries",
	"allow-import-from-derivation",
	"allowed-uris",
	"accept-flake-config",
	"experimental-features",
	"tarball-ttl",
];

/// Flags of the command whose values are paths.
const PATH_FLAGS: &[&str] = &[
	"file",
	"out-link",
	"output-lock-file",
	"profile",
	"reference-lock-file",
	"write-to",
];

/// Flags whose values are flake references or names of inputs.
const REFERENCE_FLAGS: &[&str] = &[
	"inputs-from",
	"override-flake",
	"override-input",
	"update-input",
];

/// Flags whose values are Nix code of the user, which is a source, but can
/// have any literal in it.
const CODE_FLAGS: &[&str] = &["apply", "expr"];

/// The report's format version.
pub(super) const VERSION: u64 = 2;

/// The version of the evaluator.
const NOXI: &str = env!("CARGO_PKG_VERSION");

/// What an evaluation can use that is not in a report.
const NOT_TRACED: &[&str] = &[
	"what builders and import-from-derivation builds read",
	"settings that are not listed",
	"what fetchers use besides the sources, such as Git's configuration, credentials and proxies",
	"files whose contents the command line passes on, as with --arg-from-file",
];

/// How many entries a list has without `--json`.
const SHORT: usize = 20;

fn hex(bytes: &[u8]) -> String {
	bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sha256(parts: &[&[u8]]) -> [u8; 32] {
	let mut digester = NixHashDigester::new(HashAlgo::Sha256);
	for part in parts {
		digester.update(part);
	}
	digester
		.finalize()
		.digest_as_bytes()
		.try_into()
		.expect("a SHA-256 digest")
}

/// HMAC-SHA-256 (RFC 2104).
fn hmac(key: &[u8], message: &[u8]) -> [u8; 32] {
	let mut block = [0u8; 64];
	if key.len() > 64 {
		block[..32].copy_from_slice(&sha256(&[key]));
	} else {
		block[..key.len()].copy_from_slice(key);
	}
	let inner: Vec<u8> = block.iter().map(|byte| byte ^ 0x36).collect();
	let outer: Vec<u8> = block.iter().map(|byte| byte ^ 0x5c).collect();
	let inner = sha256(&[&inner, message]);
	sha256(&[&outer, &inner])
}

/// The secret for digests, and the name a report gives it.
struct Key {
	secret: Vec<u8>,
}

impl Key {
	fn read(path: &Path) -> Result<Self, Failure> {
		let secret = fs::read(path).map_err(|e| {
			Failure::Error(format!("reading the key file '{}': {e}", path.display()))
		})?;
		if secret.len() < 16 {
			return Err(Failure::Error(format!(
				"the key file '{}' holds {} bytes; use at least 16 random bytes, for example from `head -c 32 /dev/urandom`",
				path.display(),
				secret.len()
			)));
		}
		Ok(Self { secret })
	}

	/// An identifier of the key that does not reveal it, so that reports can
	/// tell whether they used the same one.
	fn id(&self) -> String {
		hex(&hmac(&self.secret, b"noxi ambient key id")[..8])
	}

	/// A digest of `value` in the role `role`, such as `env:HOME`.
	fn digest(&self, role: &str, value: &[u8]) -> String {
		let mut message = role.as_bytes().to_vec();
		message.push(0);
		message.extend_from_slice(value);
		format!("hmac-sha256:{}", hex(&hmac(&self.secret, &message)))
	}
}

struct Recorder {
	file: Mutex<Record>,
	key: Option<Key>,
	project: PathBuf,
}

struct Record {
	file: fs::File,
	/// The events so far: many repeat.
	written: HashSet<String>,
}

fn lossy(path: &Path) -> String {
	path.to_string_lossy().into_owned()
}

impl Recorder {
	fn write(&self, value: Value) {
		let line = value.to_string();
		if let Ok(mut record) = self.file.lock()
			&& !record.written.contains(&line)
		{
			if let Err(error) = writeln!(record.file, "{line}") {
				eprintln!("error: recording an ambient input: {error}");
			}
			record.written.insert(line);
		}
	}

	fn digest(&self, role: &str, value: &[u8]) -> Option<String> {
		self.key.as_ref().map(|key| key.digest(role, value))
	}

	/// The path to report for a file, unless it is in the project or the
	/// store. A link in the project can lead out of it.
	fn outside(&self, path: &Path, real: &Path) -> Option<PathBuf> {
		if path.starts_with(store_dir()) {
			return None;
		}
		if !path.starts_with(&self.project) {
			return Some(path.to_owned());
		}
		fs::canonicalize(real)
			.ok()
			.filter(|target| !target.starts_with(&self.project) && !target.starts_with(store_dir()))
	}

	fn file(&self, op: &str, given: &Path, real: &Path, seen: &Seen<'_>) {
		let Some(path) = self.outside(given, real) else {
			// The words of the sources tell which texts are made of them.
			if matches!(seen, Seen::Contents | Seen::Entries(_)) {
				self.write(json!({"event": "source", "path": lossy(given), "real": lossy(real)}));
			}
			return;
		};
		let (state, digest) = match seen {
			Seen::Missing => ("missing".to_owned(), None),
			Seen::Failed => ("failed".into(), None),
			Seen::Exists => ("exists".into(), None),
			Seen::Type(kind) => (kind.to_string(), None),
			Seen::Contents => (
				"contents".into(),
				// Anything else, such as a pipe, cannot be read again.
				(self.key.is_some() && real.metadata().is_ok_and(|real| real.is_file()))
					.then(|| fs::read(real).ok())
					.flatten()
					.and_then(|contents| self.digest("file", &contents)),
			),
			Seen::Entries(entries) => {
				let mut listing: Vec<Vec<u8>> = entries
					.iter()
					.map(|(name, kind)| {
						[name.as_ref(), b"\0", kind.to_string().as_bytes(), b"\0"].concat()
					})
					.collect();
				listing.sort();
				(
					"entries".into(),
					self.digest("directory", &listing.concat()),
				)
			}
			Seen::Copied(copy) => (
				"copied".into(),
				self.digest("copy", copy.as_os_str().as_bytes()),
			),
		};
		self.write(json!({
			"event": "file",
			"op": op,
			// The link in the project that led there.
			"link": (path != given).then(|| lossy(given)),
			"path": lossy(&path),
			"state": state,
			"digest": digest,
		}));
	}

	fn event(&self, event: Ambient<'_>) {
		let value = match event {
			Ambient::Lookup {
				path,
				tried,
				found,
				tree,
				resolved,
				missing,
			} => json!({
				"event": "lookup",
				"path": path,
				"tried": tried,
				"entry": found,
				"tree": tree.map(lossy),
				"resolved": resolved.ok().map(lossy),
				"error": resolved.err(),
				"missing": missing,
				"builtin": resolved
					.ok()
					.and_then(noxi_glue::store::corepkg_source)
					.map(|source| hex(&sha256(&[source.as_bytes()]))),
			}),
			Ambient::LookupPath { entries } => {
				json!({"event": "lookup path", "entries": entries})
			}
			Ambient::Env {
				name,
				value,
				hidden,
			} => {
				let shown = String::from_utf8_lossy(name.as_bytes());
				json!({
					"event": "env",
					"name": shown,
					"hidden": hidden,
					"set": value.is_some(),
					"digest": value.and_then(|value| {
						self.digest(&format!("env:{shown}"), value.as_bytes())
					}),
				})
			}
			Ambient::Builtin { name, value } => {
				json!({"event": "builtin", "name": name, "value": value})
			}
			Ambient::Registry {
				original,
				resolved,
				registry,
			} => json!({
				"event": "registry",
				"original": original,
				"resolved": resolved,
				"registry": registry,
			}),
			Ambient::Fetch {
				what,
				input,
				local,
				locked,
				result,
			} => json!({
				"event": "fetch",
				"what": what,
				"input": input,
				"local": local.map(lossy),
				"locked": locked,
				"result": result,
			}),
			Ambient::File {
				op,
				path,
				real,
				seen,
			} => return self.file(op, path, real, &seen),
		};
		self.write(value);
	}
}

static RECORDER: std::sync::OnceLock<Recorder> = std::sync::OnceLock::new();

pub(super) fn workflow(settings: Settings, args: Vec<String>) -> Result<ExitCode, Failure> {
	let [_, record, key, project, rest @ ..] = args.as_slice() else {
		return Err(Failure::Usage("an incomplete ambient workflow".into()));
	};
	let recorder = Recorder {
		file: Mutex::new(Record {
			file: fs::OpenOptions::new().append(true).open(record)?,
			written: HashSet::new(),
		}),
		key: match key.as_str() {
			"-" => None,
			path => Some(Key::read(Path::new(path))?),
		},
		project: PathBuf::from(project),
	};
	if RECORDER.set(recorder).is_err() {
		return Err(Failure::Error(
			"the ambient recorder was started twice".into(),
		));
	}
	// Recorded again with the flags of the command, if it has any.
	record_settings(&settings);
	ambient::observe(Box::new(|event| {
		if let Some(recorder) = RECORDER.get() {
			recorder.event(event);
		}
	}));
	super::super::main(settings, rest.to_vec())
}

/// Record the settings a command runs with, once its flags are read.
pub(in super::super) fn record_settings(settings: &Settings) {
	let Some(recorder) = RECORDER.get() else {
		return;
	};
	let mut set: BTreeMap<&str, Option<String>> = SETTINGS
		.iter()
		.map(|name| (*name, settings.get(name).map(str::to_owned)))
		.collect();
	// It selects the outputs of a flake even if nothing asks for it.
	set.entry("system")
		.or_default()
		.get_or_insert_with(|| format!("{}-linux", std::env::consts::ARCH));
	recorder.write(json!({"event": "settings", "settings": set}));
}

/// The command to run for the one that was given: with the store of the
/// report, without cached evaluations and without effects on the project.
fn prepare(args: &Arguments) -> Result<Vec<String>, Failure> {
	let given = &args.parsed.operands;
	let words = COMMANDS
		.iter()
		.find(|words| given.len() >= words.len() && words.iter().zip(given).all(|(a, b)| a == b))
		.ok_or_else(|| {
			Failure::Usage(format!(
				"give one of these commands after '--': {}",
				COMMANDS
					.iter()
					.map(|words| words.join(" "))
					.collect::<Vec<_>>()
					.join(", ")
			))
		})?;
	let has = |flags: &[&str]| given.iter().any(|arg| flags.contains(&arg.as_str()));
	if has(&["--store"]) {
		return Err(Failure::Usage("give --store before the '--'".into()));
	}
	if *words == ["env", "show"] {
		// It has no flags and writes nothing.
		if given.len() > words.len() || !args.globals.is_empty() {
			return Err(Failure::Usage(
				"env show takes no flags; choose the store and settings with NIX_REMOTE and NIX_CONFIG"
					.into(),
			));
		}
		return Ok(given.clone());
	}
	let mut command = given[..words.len()].to_vec();
	let mut add = |items: &[&str]| command.extend(items.iter().map(|item| (*item).to_owned()));
	add(&["--option", "eval-cache", "false"]);
	for flag in &args.globals {
		add(&[flag.as_str()]);
	}
	match *words {
		["build"] => {
			if !has(&["--dry-run"]) {
				add(&["--dry-run"]);
			}
			if !has(&["--no-link", "--out-link", "-o", "--profile"]) {
				add(&["--no-link"]);
			}
		}
		["flake", "check"] if !has(&["--no-build"]) => add(&["--no-build"]),
		_ => {}
	}
	if !has(&["--no-write-lock-file", "--output-lock-file"]) {
		add(&["--no-write-lock-file"]);
	}
	command.extend_from_slice(&given[words.len()..]);
	Ok(command)
}

/// The directory whose files belong to the project.
fn project_root(given: Option<&str>) -> Result<PathBuf, Failure> {
	let start = match given {
		Some(dir) => fs::canonicalize(dir)
			.map_err(|e| Failure::Error(format!("the project directory '{dir}': {e}")))?,
		None => fs::canonicalize(std::env::current_dir()?)?,
	};
	if given.is_some() {
		return Ok(start);
	}
	Ok(start
		.ancestors()
		.find(|dir| dir.join(".git").exists() || dir.join(".jj").exists())
		.unwrap_or(&start)
		.to_owned())
}

/// `path` with the home directory written as `~`, so that reports of two
/// users compare.
fn portable(path: &str) -> String {
	let home = std::env::var_os("HOME")
		.filter(|home| !home.is_empty())
		.map(PathBuf::from)
		.filter(|home| *home != Path::new("/"));
	match home.and_then(|home| Path::new(path).strip_prefix(&home).ok().map(lossy)) {
		Some(rest) if rest.is_empty() => "~".into(),
		Some(rest) => format!("~/{rest}"),
		None => path.to_owned(),
	}
}

/// The same for the path in a lookup path entry.
fn portable_entry(entry: &str) -> String {
	match entry.split_once('=') {
		Some((prefix, path)) => format!("{prefix}={}", portable(path)),
		None => portable(entry),
	}
}

/// What a setting that shapes an evaluation says.
fn show_setting(name: &str, value: &str) -> Shown {
	let parts: Vec<Shown> = match name {
		"nix-path" => seal::entries(
			&value
				.split_whitespace()
				.flat_map(noxi_eval::parse_nix_path)
				.map(|entry| portable_entry(&entry))
				.collect::<Vec<_>>(),
		),
		"allowed-uris" | "flake-registry" => {
			value.split_whitespace().map(seal::reference).collect()
		}
		_ => vec![if value
			.chars()
			.all(|c| c.is_ascii_alphanumeric() || " _.,-".contains(c))
		{
			Shown::whole(value)
		} else {
			Shown::withheld("it is not a value this setting is known to have")
		}],
	};
	Shown::join(&parts, " ")
}

/// The words of a command line, taken apart.
#[derive(Default)]
struct Words {
	/// Each word as it was given and as it is shown.
	words: Vec<(String, Shown)>,
	/// Values that the evaluation gets, by the flag that gives them.
	values: Vec<(String, String)>,
	/// Nix code.
	code: Vec<String>,
}

/// What a report shows of the command: its own words, flags that are known,
/// and values whose meaning says that they are no secrets.
fn command_words(given: &[String]) -> Words {
	const ARGUMENT: &str = "arguments of the command can be secrets";
	const CODE: &str = "code can have secrets in it";
	let mut result = Words::default();
	let length = COMMANDS
		.iter()
		.find(|words| given.len() >= words.len() && words.iter().zip(given).all(|(a, b)| a == b))
		.map_or(0, |words| words.len());
	let flags = args::Command::find(&given[..length].join(" ")).map_or(&[][..], |c| c.flags);
	let mut only_operands = false;
	let mut rest = given.iter();
	for word in rest.by_ref().take(length) {
		result.words.push((word.clone(), Shown::whole(word)));
	}
	while let Some(word) = rest.next() {
		let mut add = |word: &str, shown: Shown| result.words.push((word.to_owned(), shown));
		if only_operands || !word.starts_with('-') || word == "-" {
			let shown = seal::reference(word);
			let whole = shown.is_whole();
			add(word, shown);
			if !whole {
				result.values.push(("an argument".into(), word.clone()));
			}
			continue;
		}
		if word == "--" {
			only_operands = true;
			add(word, Shown::whole(word));
			continue;
		}
		let flag = args::lookup_flag::<()>(&[], word)
			.map(|(flag, _)| flag)
			.or_else(|| args::find_flag(flags, word));
		let group = !word.starts_with("--")
			&& word[1..].chars().all(|c| {
				args::lookup_flag::<()>(&[], &format!("-{c}"))
					.is_some_and(|(flag, _)| flag.arity == Some(0))
			});
		let Some(flag) = flag else {
			if group {
				add(word, Shown::whole(word));
				continue;
			}
			// What follows an unknown flag can be its value.
			for word in std::iter::once(word).chain(rest.by_ref()) {
				add(word, Shown::withheld(ARGUMENT));
				result.values.push(("an argument".into(), word.clone()));
			}
			break;
		};
		add(word, Shown::whole(word));
		let values: Vec<&String> = rest
			.by_ref()
			.take(flag.arity.unwrap_or(usize::MAX))
			.collect();
		let setting = |name: &str| {
			SettingInfo::find(name.strip_prefix("extra-").unwrap_or(name))
				.map(|info| info.name)
				.filter(|name| SETTINGS.contains(name))
		};
		for (index, value) in values.iter().enumerate() {
			let shown = match flag.name {
				name if PATH_FLAGS.contains(&name) => {
					if value.contains("://") {
						seal::reference(value)
					} else {
						Shown::whole(portable(value))
					}
				}
				name if REFERENCE_FLAGS.contains(&name) => seal::reference(value),
				"include" => seal::entries(&[portable_entry(value)]).remove(0),
				name if CODE_FLAGS.contains(&name) => {
					result.code.push((*value).clone());
					add(value, Shown::withheld(CODE));
					continue;
				}
				"option" if index == 0 && SettingInfo::find(value).is_some() => {
					Shown::whole(value.as_str())
				}
				"option" if index == 1 && setting(values[0]).is_some() => {
					show_setting(setting(values[0]).unwrap_or_default(), value)
				}
				// The name of an argument.
				"arg" | "argstr" | "arg-from-file" | "arg-from-stdin" if index == 0 => {
					Shown::whole(value.as_str())
				}
				"arg-from-file" => Shown::whole(portable(value)),
				name if setting(name).is_some() => {
					show_setting(setting(name).unwrap_or_default(), value)
				}
				_ => Shown::withheld(ARGUMENT),
			};
			if !shown.is_whole() {
				result.values.push((
					format!("{word} {}", if index > 0 { values[0] } else { "" })
						.trim_end()
						.to_owned(),
					(*value).clone(),
				));
			}
			add(value, shown);
		}
	}
	result
}

/// What a report is made from.
struct Run<'a> {
	command: &'a [String],
	status: std::process::ExitStatus,
	errors: &'a str,
	events: &'a [Value],
	project: &'a Path,
	key: Option<&'a Key>,
	/// Whether to show everything but the credentials of URLs.
	values: bool,
	store: Option<&'a crate::store::OpenStore>,
}

/// Where the contents of something in the store are described.
fn split_store_path(path: &str) -> Option<(StorePath, String)> {
	let (path, below) = StorePath::from_absolute_path_full(path).ok()?;
	Some((path, lossy(below)))
}

/// A path without the names above the directory `tree`.
fn below<'p>(path: &'p str, tree: &str) -> Option<&'p Path> {
	Path::new(path).strip_prefix(tree).ok()
}

impl Run<'_> {
	fn of<'e>(&'e self, name: &'e str) -> impl Iterator<Item = &'e Value> {
		self.events
			.iter()
			.filter(move |event| event["event"] == name)
	}

	/// A text for the report, with a digest of `raw` if it is left out.
	fn show(&self, secrets: &Secrets, shown: Shown, raw: &str, origin: Origin) -> Value {
		if self.values {
			return json!(shown.text());
		}
		secrets
			.seal(shown, origin)
			.json(|| Some(self.key?.digest("text", raw.as_bytes())))
	}

	fn show_path(&self, secrets: &Secrets, path: &str, origin: Origin) -> Value {
		let path = portable(path);
		self.show(secrets, Shown::whole(path.as_str()), &path, origin)
	}

	/// Where a file of the store is on this machine.
	fn real(&self, path: &str) -> PathBuf {
		let real = self
			.store
			.and_then(|store| store.real_store_dir.as_ref())
			.zip(Path::new(path).strip_prefix(store_dir()).ok())
			.map(|(real, rest)| real.join(rest));
		real.filter(|real| real.exists())
			.unwrap_or_else(|| PathBuf::from(path))
	}

	/// What a Nixpkgs tree says about itself. This is a label for people, not
	/// something to compare: a patched tree keeps the revision.
	fn nixpkgs(&self, root: &str) -> Value {
		let root = self.real(root);
		let read = |name: &str| {
			fs::read_to_string(root.join(name))
				.ok()
				.map(|text| text.trim().to_owned())
				.filter(|text| {
					(1..=64).contains(&text.len())
						&& text
							.chars()
							.all(|c| c.is_ascii_alphanumeric() || ".-_".contains(c))
				})
		};
		if !root.join("lib/.version").is_file() || !root.join("pkgs/top-level").is_dir() {
			return Value::Null;
		}
		json!({
			"release": read("lib/.version"),
			"revision": read(".git-revision"),
			"versionSuffix": read(".version-suffix"),
		})
	}

	/// The values the evaluation read, and those it was given.
	fn secrets(&self, command: &Words) -> Secrets {
		let mut secrets = Secrets::default();
		if self.values {
			return secrets;
		}
		let read: BTreeMap<&str, Vec<u8>> = self
			.of("env")
			.filter(|event| event["hidden"] != true && event["set"] == true)
			.filter_map(|event| event["name"].as_str())
			.filter_map(|name| Some((name, std::env::var_os(name)?.as_bytes().to_vec())))
			.collect();
		for (name, value) in &read {
			// Its entries are what the report is about.
			if *name == "NIX_PATH" {
				secrets.taint();
				continue;
			}
			// A name can be the value of another variable.
			let derived = read.iter().any(|(other, value)| {
				let value = String::from_utf8_lossy(value).to_lowercase();
				other != name && !value.is_empty() && name.to_lowercase().contains(&value)
			});
			let label = if derived {
				"a variable".to_owned()
			} else {
				format!("${name}")
			};
			secrets.add_variable(name, label, value);
		}
		for (flag, value) in &command.values {
			secrets.add(flag.as_str(), value.as_bytes());
		}
		// Credentials of a URL can be anywhere in a message about it.
		let credentials = |text: &Value| {
			text.as_str()
				.is_some_and(|text| !seal::reference(text).is_whole())
		};
		if self.configured().values().any(|entry| !entry.is_whole())
			|| self.of("fetch").any(|event| credentials(&event["input"]))
			|| self
				.of("registry")
				.any(|event| credentials(&event["original"]) || credentials(&event["resolved"]))
		{
			secrets.taint();
		}
		// The contents of other files are not known to be harmless either.
		if self
			.of("file")
			.any(|event| matches!(event["state"].as_str(), Some("contents" | "entries")))
		{
			secrets.taint();
		}
		secrets
	}

	/// Those of the words `asked` that are in the sources.
	fn source_words(&self, mut asked: BTreeSet<String>, command: &Words) -> HashSet<String> {
		// Parts of references, and what the evaluator adds to a path.
		const COMMON: &str = "default nix flake lock path file git http https ssh tarball indirect github gitlab sourcehut com ref rev dir url value of";
		let mut known = HashSet::new();
		let mut learn = |text: &str, asked: &mut BTreeSet<String>| {
			seal::find_words(text, asked, &mut known);
		};
		learn(COMMON, &mut asked);
		learn(&lossy(self.project), &mut asked);
		learn(
			&std::env::current_dir().map_or(String::new(), |dir| lossy(&dir)),
			&mut asked,
		);
		for code in &command.code {
			learn(code, &mut asked);
		}
		for (_, shown) in &command.words {
			learn(shown.text(), &mut asked);
		}
		for entry in self.configured().values() {
			learn(entry.text(), &mut asked);
		}
		for event in self.of("builtin") {
			learn(event["value"].as_str().unwrap_or(""), &mut asked);
		}
		let flake = ["flake.nix", "flake.lock"].map(|name| self.project.join(name));
		let sources = self
			.of("source")
			.filter_map(|event| event["real"].as_str().map(PathBuf::from));
		// The code that the configured lookup path names is a source too.
		// Other files there can be anything, such as a password.
		let configured = self.configured();
		let trees: Vec<&str> = self
			.of("lookup")
			.filter(|event| {
				event["entry"]
					.as_str()
					.is_some_and(|entry| configured.contains_key(entry))
			})
			.filter_map(|event| event["tree"].as_str())
			.collect();
		let code = self
			.of("file")
			.filter(|event| event["state"] == "contents")
			.filter_map(|event| event["path"].as_str())
			.filter(|path| {
				path.ends_with(".nix") && trees.iter().any(|tree| below(path, tree).is_some())
			})
			.map(PathBuf::from);
		for source in flake.into_iter().chain(sources).chain(code) {
			if asked.is_empty() {
				break;
			}
			if source.is_dir() {
				for entry in fs::read_dir(&source).into_iter().flatten().flatten() {
					learn(&entry.file_name().to_string_lossy(), &mut asked);
				}
			} else if let Ok(text) = fs::read(&source) {
				learn(&String::from_utf8_lossy(&text), &mut asked);
			}
		}
		known
	}

	/// The entries of the lookup path that come from the configuration, as
	/// they are shown.
	fn configured(&self) -> BTreeMap<String, Shown> {
		let mut result = BTreeMap::new();
		for event in self.of("lookup path") {
			let entries = strings(&event["entries"]);
			let shown = seal::entries(
				&entries
					.iter()
					.map(|entry| portable_entry(entry))
					.collect::<Vec<_>>(),
			);
			result.extend(entries.into_iter().zip(shown));
		}
		result
	}

	fn report(&self) -> Value {
		let command = command_words(self.command);
		let mut secrets = self.secrets(&command);
		// The first pass finds out which words the texts are made of.
		self.build(&command, &secrets);
		let known = self.source_words(secrets.asked(), &command);
		secrets.learn(known);
		self.build(&command, &secrets)
	}

	/// What tells the contents of a lookup result apart from others.
	fn contents(&self, event: &Value, trees: &BTreeMap<String, Vec<&Value>>) -> Value {
		if let Some(hash) = event["builtin"].as_str() {
			return json!({"kind": "built in", "sha256": hash});
		}
		let resolved = event["resolved"].as_str().unwrap_or("");
		if let Some((path, below)) = split_store_path(resolved) {
			let hash = self
				.store
				.and_then(|store| store.store.query_path_info(&path).ok()?)
				.map(|info| format!("sha256:{}", hex(&info.nar_hash)));
			return json!({"kind": "store", "narHash": hash, "below": below});
		}
		// What the evaluation saw of the tree is all that it depends on.
		let tree = event["tree"].as_str().unwrap_or(resolved);
		let mut lines: Vec<String> = Vec::new();
		let mut complete = self.key.is_some();
		for file in trees.get(tree).into_iter().flatten() {
			let state = file["state"].as_str().unwrap_or("");
			let read = matches!(state, "contents" | "entries" | "copied");
			complete &= state != "failed" && (!read || file["digest"].is_string());
			lines.push(
				json!([
					file["op"],
					below(file["path"].as_str().unwrap_or(""), tree).map(lossy),
					state,
					file["digest"]
				])
				.to_string(),
			);
		}
		lines.sort();
		lines.dedup();
		lines.push(below(resolved, tree).map_or(String::new(), lossy));
		json!({
			"kind": "outside",
			"digest": self
				.key
				.filter(|_| complete)
				.map(|key| key.digest("tree", lines.join("\n").as_bytes())),
		})
	}

	fn lookup(
		&self,
		secrets: &Secrets,
		event: &Value,
		configured: &BTreeMap<String, Shown>,
		trees: &BTreeMap<String, Vec<&Value>>,
	) -> Value {
		let path = event["path"].as_str().unwrap_or("");
		let name = self.show(secrets, Shown::whole(path), path, Origin::Evaluated);
		let entry = |text: &str| match configured.get(text) {
			Some(shown) => self.show(secrets, shown.clone(), text, Origin::Given),
			None => {
				let raw = portable_entry(text);
				let shown = seal::entries(std::slice::from_ref(&raw)).remove(0);
				self.show(secrets, shown, &raw, Origin::Evaluated)
			}
		};
		let from = event["entry"].as_str();
		let builtin = event["builtin"].is_string();
		let resolved = event["resolved"].as_str().map(|resolved| {
			let given = name.is_string()
				&& (builtin || from.is_some_and(|from| configured.contains_key(from)));
			self.show_path(
				secrets,
				resolved,
				if given {
					Origin::Given
				} else {
					Origin::Evaluated
				},
			)
		});
		let shown = resolved.as_ref().is_some_and(Value::is_string);
		let tree = event["tree"].as_str();
		let identity = match tree {
			Some(tree) if shown => self.nixpkgs(tree),
			_ => Value::Null,
		};
		let mut contents = match &resolved {
			Some(_) => self.contents(event, trees),
			None => Value::Null,
		};
		if resolved.is_some() && !shown && contents["kind"] == "store" {
			// The hash of something small can be guessed.
			let digest = contents["narHash"]
				.is_string()
				.then(|| Some(self.key?.digest("store", contents.to_string().as_bytes())))
				.flatten();
			contents = json!({"kind": "store", "digest": digest});
		}
		let label = seal::text(&name);
		let pin = if builtin {
			"built into noxi (<nix/...>); the same on every machine with this noxi".to_owned()
		} else if resolved.is_none() {
			"the lookup failed; nothing to pin".into()
		} else if let Some(revision) = identity["revision"].as_str() {
			format!(
				"use a locked source instead of <{label}>: a flake input, or `-I {label}=https://github.com/NixOS/nixpkgs/archive/{revision}.tar.gz`, or `fetchTarball` with its sha256"
			)
		} else {
			format!(
				"use a locked source instead of <{label}>: a flake input, or `fetchTarball {{ url = ...; sha256 = ...; }}`; the revision of this tree is unknown"
			)
		};
		let read = tree.map_or(0, |tree| {
			self.events
				.iter()
				.filter(|event| {
					(event["event"] == "source" || event["state"] == "contents")
						&& below(event["path"].as_str().unwrap_or(""), tree).is_some()
				})
				.count()
		});
		json!({
			"kind": "lookup",
			"name": name,
			"result": if resolved.is_some() {
				"found"
			} else if event["missing"] == true {
				"missing"
			} else {
				"failed"
			},
			"entry": from.map(entry),
			"tried": strings(&event["tried"])
				.iter()
				.map(|text| entry(text))
				.collect::<Vec<_>>(),
			"resolved": resolved,
			"contents": contents,
			"error": event["error"].as_str().map(|error| self.message(secrets, error)),
			"nixpkgs": identity,
			"filesRead": read,
			"pin": pin,
		})
	}

	fn message(&self, secrets: &Secrets, text: &str) -> Value {
		if self.values {
			return json!(text);
		}
		secrets.message(text).json(|| None)
	}

	fn build(&self, command: &Words, secrets: &Secrets) -> Value {
		let configured = self.configured();
		let mut uses: Vec<Value> = Vec::new();
		let mut settings: BTreeMap<&str, Value> = BTreeMap::new();

		// Which files belong to which lookup: those of the innermost tree.
		let mut trees: BTreeMap<String, Vec<&Value>> = self
			.of("lookup")
			.filter_map(|event| event["tree"].as_str())
			.filter(|tree| !tree.starts_with(store_dir()))
			.map(|tree| (tree.to_owned(), Vec::new()))
			.collect();
		let mut files: BTreeMap<&str, BTreeMap<&str, Vec<&Value>>> = BTreeMap::new();
		for event in self.of("file") {
			let path = event["path"].as_str().unwrap_or("");
			let tree = Path::new(path)
				.ancestors()
				.map(lossy)
				.find(|above| trees.contains_key(above));
			match tree.and_then(|tree| trees.get_mut(&tree)) {
				Some(tree) => tree.push(event),
				None => files
					.entry(path)
					.or_default()
					.entry(event["op"].as_str().unwrap_or(""))
					.or_default()
					.push(event),
			}
		}

		for event in self.of("lookup") {
			uses.push(self.lookup(secrets, event, &configured, &trees));
		}
		for event in self.of("env").filter(|event| event["hidden"] != true) {
			let raw = event["name"].as_str().unwrap_or("");
			let name = if self.values {
				json!(raw)
			} else {
				secrets
					.seal_variable(raw)
					.json(|| Some(self.key?.digest("text", raw.as_bytes())))
			};
			let mut entry = json!({
				"kind": "env",
				"pin": format!(
					"pass the value as an argument (`--argstr`) or set it in the expression instead of reading ${}",
					seal::text(&name)
				),
				"name": name,
				"set": event["set"],
				"digest": event["digest"],
			});
			if self.values {
				entry["value"] = json!(
					std::env::var_os(raw)
						.filter(|_| event["set"] == true)
						.map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
				);
			}
			uses.push(entry);
		}
		for event in self.of("builtin") {
			let name = event["name"].as_str().unwrap_or("");
			let pin = if name == "currentTime" {
				"remove the use of builtins.currentTime, or pass the time as an argument; it changes on every run"
			} else if name == "nixPath" {
				"use locked sources instead of the lookup path"
			} else {
				"write the system out, or take it as an argument (for flakes, select `packages.<system>` explicitly)"
			};
			let value = event["value"].as_str().unwrap_or("");
			uses.push(json!({
				"kind": "builtin",
				"name": name,
				"resolved": if name == "nixPath" {
					self.of("lookup path")
						.flat_map(|event| strings(&event["entries"]))
						.map(|raw| self.show(secrets, configured[&raw].clone(), &raw, Origin::Given))
						.collect::<Vec<_>>()
						.into()
				} else {
					self.show(secrets, show_setting(name, value), value, Origin::Given)
				},
				"pin": pin,
			}));
		}
		for event in self.of("registry") {
			let raw = event["original"].as_str().unwrap_or("");
			let name = self.show(secrets, seal::reference(raw), raw, Origin::Evaluated);
			let resolved = event["resolved"].as_str().unwrap_or("");
			uses.push(json!({
				"kind": "registry",
				// What it became is written in the registry.
				"resolved": self.show(
					secrets,
					seal::reference(resolved),
					resolved,
					if name.is_string() { Origin::Given } else { Origin::Evaluated },
				),
				"registry": event["registry"],
				"pin": format!(
					"refer to the source directly, with a revision, instead of '{}', or pin the registry entry with `noxi registry pin`",
					seal::text(&name)
				),
				"name": name,
			}));
		}
		for event in self.of("fetch") {
			// The project itself is a source, not an ambient input.
			if event["locked"] == true
				|| event["local"]
					.as_str()
					.is_some_and(|path| Path::new(path).starts_with(self.project))
			{
				continue;
			}
			let raw = event["input"].as_str().unwrap_or("");
			uses.push(json!({
				"kind": "fetch",
				"name": self.show(secrets, seal::reference(raw), raw, Origin::Evaluated),
				"what": event["what"],
				"resolved": event["result"].as_str().map(|result| {
					self.show(secrets, seal::reference(result), result, Origin::Fetched)
				}),
				"pin": "give the fetch a hash (sha256 or narHash) or a revision, or make it a locked flake input",
			}));
		}
		for (path, ops) in &files {
			// Where a link leads is written in the project, if the evaluation
			// did not choose the link.
			let linked = ops.values().flatten().any(|event| {
				event["link"].as_str().is_some_and(|link| {
					self.show_path(secrets, link, Origin::Evaluated).is_string()
				})
			});
			let ops: BTreeMap<&str, Value> =
				ops.iter()
					.map(|(op, events)| {
						let seen = |event: &Value| json!({"state": event["state"], "digest": event["digest"]});
						let first = seen(events[0]);
						let seen = if events.iter().all(|event| seen(event) == first) {
							first
						} else {
							// It changed while the evaluation ran.
							json!({"state": "varied", "digest": null})
						};
						(*op, seen)
					})
					.collect();
			uses.push(json!({
				"kind": "file",
				"name": self.show_path(
					secrets,
					path,
					if linked { Origin::Given } else { Origin::Evaluated },
				),
				"ops": ops,
				"pin": "move the file into the project, or make it an input",
			}));
		}
		if let Some(entry) = self.nix_path(&uses) {
			uses.push(entry);
		}
		// Two uses can only look the same here if what told them apart was
		// left out, or if it does not matter.
		let mut seen = HashSet::new();
		uses.retain(|entry| {
			let known = entry["name"].is_string() || entry["name"]["digest"].is_string();
			!known || seen.insert(entry.to_string())
		});
		if let Some(event) = self.of("settings").last() {
			for name in SETTINGS {
				let value = event["settings"][name].as_str().map(|value| {
					self.show(secrets, show_setting(name, value), value, Origin::Given)
				});
				settings.insert(name, json!(value));
			}
		}
		let hidden: BTreeSet<String> = self
			.of("env")
			.filter(|event| event["hidden"] == true)
			.filter_map(|event| event["name"].as_str())
			.map(|name| {
				seal::text(&self.show(secrets, Shown::whole(name), name, Origin::Evaluated))
			})
			.collect();
		let shown: Vec<Value> = command
			.words
			.iter()
			.map(|(raw, shown)| {
				if self.values {
					json!(raw)
				} else {
					self.show(secrets, shown.clone(), raw, Origin::Given)
				}
			})
			.collect();
		json!({
			"version": VERSION,
			"noxi": NOXI,
			"storeDir": store_dir(),
			"command": shown,
			"succeeded": self.status.success(),
			"status": self.status.to_string(),
			"errors": self.message(secrets, self.errors),
			"project": self.show_path(secrets, &lossy(self.project), Origin::Given),
			"key": self.key.map(Key::id),
			"values": self.values,
			"uses": uses,
			"hidden": hidden,
			"settings": settings,
			"notTraced": NOT_TRACED,
		})
	}

	/// `NIX_PATH`, if it was used. `builtins.findFile` can search a list that
	/// the code gives, so it was only used if one of its entries was.
	fn nix_path(&self, uses: &[Value]) -> Option<Value> {
		let set = std::env::var_os("NIX_PATH");
		let entries = noxi_eval::parse_nix_path(&set.clone().unwrap_or_default().to_string_lossy());
		let used = |entry: &String| entries.contains(entry);
		let from_variable = self
			.of("lookup")
			.any(|event| strings(&event["tried"]).iter().any(used))
			|| self.of("builtin").any(|event| event["name"] == "nixPath")
				&& self
					.of("lookup path")
					.any(|event| strings(&event["entries"]).iter().any(used));
		let named = uses
			.iter()
			.any(|entry| entry["kind"] == "env" && entry["name"] == "NIX_PATH");
		(from_variable && !named).then(|| {
			json!({
				"kind": "env",
				"name": "NIX_PATH",
				"set": set.is_some(),
				"digest": self
					.key
					.zip(set.as_ref())
					.map(|(key, value)| key.digest("env:NIX_PATH", value.as_bytes())),
				"value": set
					.filter(|_| self.values)
					.map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned()),
				"via": "lookup path",
				"pin": "use locked flake inputs, or `-I` entries that name locked sources, instead of NIX_PATH",
			})
		})
	}
}

fn strings(value: &Value) -> Vec<String> {
	value
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|item| item.as_str().map(str::to_owned))
		.collect()
}

pub(super) fn record(args: Arguments) -> Result<ExitCode, Failure> {
	if args.parsed.operands.is_empty() {
		return Err(Failure::Usage(
			"give the command to run after '--', such as `noxi inputs ambient -- eval --file default.nix hello`".into(),
		));
	}
	let command = prepare(&args)?;
	let key_file = args.value("key-file");
	let key = key_file
		.map(|path| Key::read(Path::new(path)))
		.transpose()?;
	let project = project_root(args.value("project"))?;
	let directory = Scratch::new()?;
	let record = directory.file("record")?;
	let key_argument = match key_file {
		Some(path) => fs::canonicalize(path)?.into_os_string(),
		None => "-".into(),
	};
	let ended = scratch::output(
		Command::new(std::env::current_exe()?)
			.arg(WORKFLOW)
			.arg(&record)
			.arg(key_argument)
			.arg(&project)
			.args(&command)
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(Stdio::piped()),
		None,
	)?;
	let Ended::Output(output) = ended else {
		return Err(Failure::Error("the command was ended early".into()));
	};
	let events = fs::read_to_string(&record)?
		.lines()
		.map(serde_json::from_str)
		.collect::<Result<Vec<Value>, _>>()
		.map_err(|e| Failure::Error(format!("reading the record of the command: {e}")))?;
	let errors =
		String::from_utf8_lossy(&nix_compat::log::filter_ansi_escapes(&output.stderr, true))
			.trim_end()
			.to_owned();
	let store = command_store::open(&args.parsed).ok();
	let report = Run {
		command: &args.parsed.operands,
		status: output.status,
		errors: &errors,
		events: &events,
		project: &project,
		key: key.as_ref(),
		values: args.has("show-values"),
		store: store.as_ref(),
	}
	.report();
	if args.has("json") {
		print_json(&args.parsed, &report)?;
	} else {
		print_report(&report)?;
	}
	Ok(if output.status.success() {
		ExitCode::SUCCESS
	} else {
		ExitCode::FAILURE
	})
}

fn print_report(report: &Value) -> io::Result<()> {
	let mut out: Vec<u8> = Vec::new();
	let list = |value: &Value| -> Vec<String> {
		value
			.as_array()
			.into_iter()
			.flatten()
			.map(seal::text)
			.collect()
	};
	writeln!(
		out,
		"ambient inputs of: noxi {}",
		list(&report["command"]).join(" ")
	)?;
	if report["succeeded"] != true {
		writeln!(
			out,
			"the command failed ({}); this covers what it evaluated before that:",
			report["status"].as_str().unwrap_or("")
		)?;
		match report["errors"].as_str() {
			Some(errors) => {
				for line in errors.lines().take(SHORT) {
					writeln!(out, "  | {line}")?;
				}
			}
			None => writeln!(
				out,
				"  | the message is left out: {}",
				report["errors"]["withheld"].as_str().unwrap_or("")
			)?,
		}
	}
	let uses: Vec<&Value> = report["uses"].as_array().into_iter().flatten().collect();
	let of = |kind: &'static str| {
		uses.iter()
			.copied()
			.filter(move |entry| entry["kind"] == kind)
	};
	let text = seal::text;
	let mut sections = 0;
	let mut section = |out: &mut Vec<u8>, title: &str| -> io::Result<()> {
		sections += 1;
		writeln!(out, "\n{title}")
	};

	if of("lookup").next().is_some() {
		section(&mut out, "lookup path (NIX_PATH, -I, nix-path)")?;
		for entry in of("lookup") {
			let name = text(&entry["name"]);
			match entry["result"].as_str() {
				Some("found") => {
					write!(out, "  <{name}> -> {}", text(&entry["resolved"]))?;
					if entry["contents"]["kind"] == "built in" {
						write!(out, " (built in)")?;
					} else if !entry["entry"].is_null() {
						write!(out, " (entry {})", text(&entry["entry"]))?;
					}
					writeln!(out)?;
					let nixpkgs = &entry["nixpkgs"];
					if nixpkgs.is_object() {
						writeln!(
							out,
							"    Nixpkgs {}, revision {}",
							nixpkgs["release"].as_str().unwrap_or("unknown"),
							nixpkgs["revision"].as_str().unwrap_or("unknown")
						)?;
					}
				}
				Some("missing") => writeln!(out, "  <{name}> not found")?,
				_ => writeln!(out, "  <{name}> could not be looked up")?,
			}
			writeln!(out, "    pin: {}", text(&entry["pin"]))?;
		}
	}
	if of("registry").next().is_some() {
		section(&mut out, "flake registries")?;
		for entry in of("registry") {
			writeln!(
				out,
				"  {} -> {} ({} registry)",
				text(&entry["name"]),
				text(&entry["resolved"]),
				entry["registry"].as_str().unwrap_or("unknown")
			)?;
			writeln!(out, "    pin: {}", text(&entry["pin"]))?;
		}
	}
	if of("env").next().is_some() {
		section(&mut out, "environment variables")?;
		for entry in of("env") {
			let state = if entry["set"] == true { "set" } else { "unset" };
			write!(out, "  {} ({state}", text(&entry["name"]))?;
			if let Some(via) = entry["via"].as_str() {
				write!(out, ", read by the {via}")?;
			}
			write!(out, ")")?;
			match &entry["value"] {
				Value::String(value) => write!(out, " = {value:?}")?,
				_ if entry["set"] == true && entry["digest"].is_null() => {
					write!(out, "; value not shown, no digest without --key-file")?
				}
				_ if entry["set"] == true => write!(out, "; value not shown, digest recorded")?,
				_ => {}
			}
			writeln!(out)?;
		}
		writeln!(
			out,
			"    pin: pass values as arguments (--arg, --argstr) instead of reading the environment"
		)?;
	}
	if of("builtin").next().is_some() {
		section(&mut out, "host builtins")?;
		for entry in of("builtin") {
			let value = match &entry["resolved"] {
				value @ Value::Array(_) => list(value).join(" "),
				value => text(value),
			};
			writeln!(out, "  builtins.{} = {value}", text(&entry["name"]))?;
			writeln!(out, "    pin: {}", text(&entry["pin"]))?;
		}
	}
	if of("fetch").next().is_some() {
		section(&mut out, "fetches that were not locked")?;
		for entry in of("fetch") {
			writeln!(
				out,
				"  {} {} -> {}",
				text(&entry["what"]),
				text(&entry["name"]),
				text(&entry["resolved"])
			)?;
		}
		writeln!(
			out,
			"    pin: give each fetch a hash or a revision, or make it a locked flake input"
		)?;
	}
	let files: Vec<&Value> = of("file").collect();
	if !files.is_empty() {
		section(
			&mut out,
			&format!(
				"files outside the project ({}) and the store",
				text(&report["project"])
			),
		)?;
		for entry in files.iter().take(SHORT) {
			let ops = entry["ops"].as_object();
			let done: Vec<&str> = ops
				.into_iter()
				.flatten()
				.map(|(op, _)| op.as_str())
				.collect();
			let states: BTreeSet<&str> = ops
				.into_iter()
				.flatten()
				.filter_map(|(_, seen)| match seen["state"].as_str()? {
					"missing" => Some(", not found"),
					"failed" => Some(", could not be read"),
					"varied" => Some(", changed meanwhile"),
					_ => None,
				})
				.collect();
			writeln!(
				out,
				"  {} ({}{})",
				text(&entry["name"]),
				done.join(", "),
				states.into_iter().collect::<String>()
			)?;
		}
		if files.len() > SHORT {
			writeln!(out, "  ... and {} more (see --json)", files.len() - SHORT)?;
		}
		writeln!(
			out,
			"    pin: move these files into the project, or make them inputs"
		)?;
	}
	let hidden = list(&report["hidden"]);
	if !hidden.is_empty() {
		section(
			&mut out,
			"asked for, but pure evaluation answers with an empty string on every machine",
		)?;
		writeln!(out, "  getEnv: {}", hidden.join(", "))?;
	}
	if sections == 0 {
		writeln!(
			out,
			"\nno ambient inputs were used by what was evaluated{}",
			if report["succeeded"] == true {
				""
			} else {
				" before the failure"
			}
		)?;
	}
	if let Some(settings) = report["settings"].as_object() {
		writeln!(
			out,
			"\nsettings that were set, and the system (not traced; they shape every evaluation)"
		)?;
		for (name, value) in settings.iter().filter(|(_, value)| !value.is_null()) {
			writeln!(out, "  {name} = {}", text(value))?;
		}
	}
	let left_out = String::from_utf8_lossy(&out)
		.matches(seal::LEFT_OUT)
		.count();
	if left_out > 0 {
		writeln!(
			out,
			"\n{} left out because of a possible secret; --json says why",
			plural(left_out, "text was", "texts were")
		)?;
	}
	writeln!(
		out,
		"\nnot traced: {}",
		list(&report["notTraced"]).join("; ")
	)?;
	trial::print(&String::from_utf8_lossy(&out))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn hmac_matches_rfc_4231() {
		// Test case 2 of RFC 4231.
		assert_eq!(
			hex(&hmac(b"Jefe", b"what do ya want for nothing?")),
			"5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
		);
	}

	#[test]
	fn digests_depend_on_the_key_and_the_role() {
		let a = Key {
			secret: vec![1; 32],
		};
		let b = Key {
			secret: vec![2; 32],
		};
		assert_ne!(a.digest("env:X", b"1"), b.digest("env:X", b"1"));
		assert_ne!(a.digest("env:X", b"1"), a.digest("env:Y", b"1"));
		assert_eq!(a.digest("env:X", b"1"), a.digest("env:X", b"1"));
		assert_ne!(a.id(), b.id());
	}

	#[test]
	fn only_known_flags_show_their_values() {
		let given = "eval --impure -Lv --file ./x.nix --option access-tokens h=S1 --option pure-eval false --access-tokens h=S2 --argstr token S3 --arg n S4 --expr S5 --max-jobs 4 --extra-nix-path a=http://u a.b --unknown S6 S7";
		let given: Vec<String> = given.split(' ').map(str::to_owned).collect();
		let words = command_words(&given);
		assert_eq!(words.words.len(), given.len());
		let shown: Vec<&str> = words.words.iter().map(|(_, shown)| shown.text()).collect();
		assert_eq!(
			shown.join(" "),
			"eval --impure -Lv --file ./x.nix --option access-tokens <left out> --option pure-eval false --access-tokens <left out> --argstr token <left out> --arg n <left out> --expr <left out> --max-jobs <left out> --extra-nix-path <left out> a.b <left out> <left out> <left out>"
		);
		assert_eq!(words.code, ["S5"]);
		let values: Vec<&str> = words
			.values
			.iter()
			.map(|(_, value)| value.as_str())
			.collect();
		for value in ["h=S1", "h=S2", "S3", "S4", "a=http://u", "S6", "S7"] {
			assert!(values.contains(&value), "{value}: {values:?}");
		}
	}
}
