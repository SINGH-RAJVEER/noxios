//! `noxi inputs ambient`: what one command's evaluation took from the
//! machine rather than from its sources, found out by running it with the
//! evaluator's ambient observer. [`super::compare`] compares two of its
//! reports.
use std::cell::OnceCell;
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
use super::known::{Code, Known, Source};
use super::scratch::{self, Ended, Scratch};
use super::seal::{self, Kind, Origin, Secrets, Shown};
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
given. A text is shown only if it is known where it comes from and that this
is harmless. Left out as a whole are error messages, once the evaluation got
anything that is not Nix code of the project; code and arguments of the
command; user names, passwords and unknown parameters of URLs; and names and
paths that the evaluation made after it got something from outside, unless
the code has them as they are. --json says why each was left out. With
--key-file, each value, outside file and left out text gets a keyed digest
(HMAC-SHA-256), so that reports made with the same key on two machines can be
compared without showing them.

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
pub(super) const VERSION: u64 = 4;

/// The version of the evaluator.
const NOXI: &str = env!("CARGO_PKG_VERSION");

/// What an evaluation can use that is not in a report.
const NOT_TRACED: &[&str] = &[
	"what builders and import-from-derivation builds read (what the evaluation reads of their results is)",
	"what fetchers use besides the sources, such as Git's configuration, credentials and proxies (what they fetched is)",
];

/// Settings that cannot change what an evaluation comes to: they are about
/// how builds, downloads, logs and prompts are done, and who may do what.
/// What an evaluation reads of a build or a download is recorded as such.
/// `noxi inputs compare` is told of all others that were set.
const WITHOUT_INFLUENCE: &[&str] = &[
	"access-tokens",
	"allow-new-privileges",
	"allowed-impure-host-deps",
	"allowed-users",
	"always-allow-substitutes",
	"auto-allocate-uids",
	"auto-optimise-store",
	"bash-prompt",
	"bash-prompt-prefix",
	"bash-prompt-suffix",
	"build-dir",
	"build-hook",
	"build-poll-interval",
	"build-users-group",
	"builders",
	"builders-use-substitutes",
	"compress-build-log",
	"connect-timeout",
	"cores",
	"diff-hook",
	"download-buffer-size",
	"download-speed",
	"eval-cache",
	"eval-profile-file",
	"eval-profiler",
	"eval-profiler-frequency",
	"extra-platforms",
	"fallback",
	"filetransfer-retry-attempts",
	"filetransfer-retry-delay",
	"filetransfer-retry-delay-rate-limited",
	"filetransfer-retry-jitter",
	"filetransfer-retry-max-delay",
	"filter-syscalls",
	"fsync-metadata",
	"fsync-store-paths",
	"gc-reserved-space",
	"hashed-mirrors",
	"http-connections",
	"http2",
	"http3",
	"id-count",
	"ignored-acls",
	"impersonate-linux-26",
	"json-log-path",
	"keep-build-log",
	"keep-derivations",
	"keep-env-derivations",
	"keep-failed",
	"keep-going",
	"keep-outputs",
	"log-lines",
	"max-build-log-size",
	"max-free",
	"max-jobs",
	"max-silent-time",
	"max-substitution-jobs",
	"min-free",
	"min-free-check-interval",
	"nar-buffer-size",
	"narinfo-cache-meta-ttl",
	"narinfo-cache-negative-ttl",
	"narinfo-cache-positive-ttl",
	"netrc-file",
	"post-build-hook",
	"pre-build-hook",
	"preallocate-contents",
	"print-missing",
	"require-drop-supplementary-groups",
	"require-sigs",
	"run-diff-hook",
	"sandbox",
	"sandbox-build-dir",
	"sandbox-dev-shm-size",
	"sandbox-fallback",
	"sandbox-paths",
	"secret-key-files",
	"show-trace",
	"ssl-cert-file",
	"stalled-download-timeout",
	"start-id",
	"store",
	"substitute",
	"substituters",
	"sync-before-registering",
	"system-features",
	"timeout",
	"trusted-public-keys",
	"trusted-substituters",
	"trusted-users",
	"use-cgroups",
	"use-sqlite-wal",
	"user-agent-suffix",
];

/// What noxi reads of the project by itself, which are the names and versions
/// of its inputs.
const OWN_FILES: &[&str] = &["lock", "manifest"];

/// Larger files are not looked at to see whether a text is a piece of them.
const SMALL: u64 = 64 * 1024;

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

fn canonical(path: &Path) -> String {
	fs::canonicalize(path).map_or_else(|_| lossy(path), |path| lossy(&path))
}

impl Recorder {
	fn write(&self, value: Value) {
		let line = value.to_string();
		if let Ok(mut record) = self.file.lock()
			&& !record.written.contains(&line)
		{
			if let Err(error) = writeln!(record.file, "{line}") {
				// Without it, the report would say that this was not used.
				eprintln!("error: recording an ambient input: {error}");
				std::process::exit(1);
			}
			record.written.insert(line);
		}
	}

	fn digest(&self, role: &str, value: &[u8]) -> Option<String> {
		self.key.as_ref().map(|key| key.digest(role, value))
	}

	/// Where a path of the project or the store leads on this machine, if a
	/// link there leads out of both.
	fn leaves(&self, path: &Path, real: &Path) -> Option<PathBuf> {
		let target = fs::canonicalize(real).ok()?;
		let mut inside = vec![PathBuf::from(store_dir())];
		if let Ok(below) = path.strip_prefix(store_dir()) {
			let mut names = below.components();
			let name = names.next()?;
			// The top of the store path, which a store with another root and
			// a fetched source have elsewhere.
			let below = names.as_path();
			if !real.ends_with(below) {
				return None;
			}
			let top = real.ancestors().nth(below.components().count())?;
			if top.file_name() == Some(name.as_os_str()) {
				inside.extend(top.parent().and_then(|store| fs::canonicalize(store).ok()));
			}
			if !top.is_symlink() {
				inside.extend(fs::canonicalize(top).ok());
			}
		} else {
			inside.push(self.project.clone());
		}
		(!inside.iter().any(|inside| target.starts_with(inside))).then_some(target)
	}

	fn file(&self, op: &str, given: &Path, real: &Path, seen: &Seen<'_>) {
		let in_store = given.starts_with(store_dir());
		let own = in_store || given.starts_with(&self.project);
		let left = own.then(|| self.leaves(given, real)).flatten();
		let outside = !own || left.is_some();
		let (state, digest) = match seen {
			Seen::Missing => ("missing".to_owned(), None),
			Seen::Failed => ("failed".into(), None),
			Seen::Exists => ("exists".into(), None),
			Seen::Type(kind) => (kind.to_string(), None),
			// The digest of what it names depends on what the project is, see
			// `Run::name_links`.
			Seen::Link(_) => ("link".into(), None),
			Seen::Contents(contents) => (
				"contents".into(),
				contents.and_then(|contents| self.digest("file", contents)),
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
		// Where the contents are, which can be another file than the name says.
		let contents = (state == "contents")
			.then(|| fs::canonicalize(real).map_or_else(|_| lossy(real), |real| lossy(&real)));
		self.write(json!({
			// Those of the project and the store are sources of a kind.
			"event": if outside { "file" } else { "source" },
			"op": op,
			// The link in the project or the store that led there.
			"link": left.is_some().then(|| lossy(given)),
			"path": lossy(left.as_deref().unwrap_or(given)),
			"contents": contents,
			"state": state,
			"digest": digest,
			"target": match seen {
				Seen::Link(target) => Some(lossy(target)),
				_ => None,
			},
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
				dir,
			} => json!({
				"event": "registry",
				"original": original,
				"resolved": resolved,
				"registry": registry,
				"dir": dir,
			}),
			Ambient::Fetch {
				what,
				input,
				local,
				locked,
				result,
				tree,
				facts,
			} => json!({
				"event": "fetch",
				"what": what,
				"input": input,
				"local": local.map(canonical),
				"locked": locked,
				"result": result,
				"tree": lossy(tree),
				"facts": facts,
			}),
			Ambient::Begins { what, local } => json!({
				"event": "begins",
				"what": what,
				"local": local.map(canonical),
			}),
			Ambient::File {
				op,
				path,
				real,
				seen,
			} => return self.file(op, path, real, &seen),
			// This recorder does not ask for them.
			Ambient::Probe { .. } | Ambient::Stored { .. } | Ambient::Effect(_) => return,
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
	let others: BTreeMap<&str, Option<String>> = settings
		.overridden()
		.filter(|(name, _, _)| !SETTINGS.contains(name) && !WITHOUT_INFLUENCE.contains(name))
		.map(|(name, value, whole)| {
			let value = format!("{whole} {value}");
			(
				name,
				recorder.digest(&format!("setting:{name}"), value.as_bytes()),
			)
		})
		.collect();
	recorder.write(json!({"event": "settings", "settings": set, "others": others}));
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
	// Code of the project is trusted, so a directory that only has the name of
	// a repository does not make all that is below it one.
	Ok(start
		.ancestors()
		.find(|dir| {
			let git = dir.join(".git");
			git.is_file() || git.join("HEAD").exists() || dir.join(".jj/repo").exists()
		})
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

/// A reference to a place on this machine, taken apart before its path.
fn local_reference(text: &str) -> Option<(&str, &str, &str)> {
	let scheme = [
		"path:",
		"file://",
		"git+file://",
		"hg+file://",
		"tarball+file://",
		"file+file://",
	]
	.iter()
	.find(|scheme| text.starts_with(**scheme))
	.map_or(0, |scheme| scheme.len());
	let (scheme, rest) = text.split_at(scheme);
	let (path, rest) = rest.split_at(rest.find(['?', '#']).unwrap_or(rest.len()));
	path.starts_with('/').then_some((scheme, path, rest))
}

/// The same for the path of a flake reference.
fn portable_reference(text: &str) -> String {
	match local_reference(text) {
		Some((scheme, path, rest)) => format!("{scheme}{}{rest}", portable(path)),
		None => text.to_owned(),
	}
}

/// What a report shows of a flake reference or URL.
fn show_reference(text: &str) -> Shown {
	seal::reference(&portable_reference(text))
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
	/// Whether an argument has the contents of a file.
	files: bool,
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
			let shown = show_reference(word);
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
					// noxi takes some of these as addresses, and quotes the
					// others in its errors.
					if value.contains([':', '?']) {
						show_reference(value)
					} else {
						Shown::whole(portable(value))
					}
				}
				name if REFERENCE_FLAGS.contains(&name) => show_reference(value),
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
					result.files |= flag.name == "arg-from-stdin";
					add(value, Shown::whole(value.as_str()));
					continue;
				}
				"arg-from-file" => {
					result.files = true;
					add(value, Shown::whole(portable(value)));
					continue;
				}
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

/// The revision or hash that a fetch led to, which settles what it was.
fn version(result: &str) -> Option<String> {
	if result.starts_with(store_dir()) {
		return Some(result.to_owned());
	}
	let (base, query) = result.split_once('?').unwrap_or((result, ""));
	let part = |name: &str| query.split('&').find(|part| part.starts_with(name));
	let forge = ["github:", "gitlab:", "sourcehut:"]
		.iter()
		.any(|scheme| base.starts_with(scheme));
	part("narHash=")
		.or_else(|| part("rev="))
		.map(str::to_owned)
		.or_else(|| {
			base.rsplit('/')
				.next()
				.filter(|last| {
					forge && last.len() == 40 && last.bytes().all(|c| c.is_ascii_hexdigit())
				})
				.map(str::to_owned)
		})
}

/// Whether nothing came into the evaluation with this event that is not in
/// the sources. An event that is not named here did bring something in.
///
/// `copies` are the paths of the store that are copies of the project so far,
/// and `lookups` the trees that lookups led to.
fn harmless(event: &Value, copies: &BTreeSet<String>, lookups: &[&str], project: &Path) -> bool {
	let text = |name: &str| event[name].as_str().unwrap_or("");
	match text("event") {
		// What these say is configured, and is shown as it is configured.
		"lookup" | "lookup path" | "registry" | "builtin" | "settings" => true,
		// Pure evaluation gives an empty string, as for one that is not set.
		"env" => event["hidden"] == true || event["set"] == false,
		// The flake itself. Its hash is one of all of its files.
		"fetch" => {
			text("what") == "flake"
				&& copies.is_empty()
				&& Path::new(text("local")).starts_with(project)
		}
		// The locks of the flakes say where their inputs are from, which is
		// shown by the rules for references.
		"source" if OWN_FILES.contains(&text("op")) => true,
		// Where a link leads, by which the evaluation can name other files.
		"source" | "file" if text("state") == "link" => {
			let from = Path::new(text("path")).parent().unwrap_or(Path::new("/"));
			noxi_eval::canon_path(from.join(text("target"))).starts_with(project)
		}
		"source" | "file" if matches!(text("state"), "missing" | "exists" | "failed") => {
			// A copy can fail because of its hash, which the error names.
			text("op") != "copy"
		}
		"source" | "file"
			if matches!(
				text("state"),
				"regular" | "directory" | "symlink" | "unknown"
			) =>
		{
			true
		}
		"source" if text("state") == "contents" => own_code(event, copies, lookups, project),
		_ => false,
	}
}

/// Whether what was read is Nix code of the project. Other files there can
/// be anything, such as a password, and so can what the lookup path leads to.
fn own_code(event: &Value, copies: &BTreeSet<String>, lookups: &[&str], project: &Path) -> bool {
	let (path, file) = (
		event["path"].as_str().unwrap_or(""),
		event["contents"].as_str().unwrap_or(""),
	);
	let copy =
		split_store_path(path).is_some_and(|(top, _)| copies.contains(&top.to_absolute_path()));
	file.ends_with(".nix")
		&& (copy || Path::new(path).starts_with(project) && Path::new(file).starts_with(project))
		&& !lookups
			.iter()
			.any(|tree| !project.starts_with(tree) && below(path, tree).is_some())
}

/// The tree of a lookup, by the name the lookup gave it and by where it is.
struct Tree {
	names: Vec<String>,
}

impl Tree {
	fn new(tree: &str) -> Self {
		let mut names = vec![tree.to_owned(), canonical(Path::new(tree))];
		names.dedup();
		Self { names }
	}

	/// Where in the tree a file or a fetch was, if it was there: by a link
	/// that led there, by its own path, or by the place it was copied from.
	/// All that decides what belongs to a lookup asks this, so that a use is
	/// either in the digest of the lookup or an entry of its own.
	fn below(&self, event: &Value) -> Option<String> {
		["link", "path", "local"]
			.iter()
			.filter_map(|name| event[name].as_str())
			.find_map(|path| self.names.iter().find_map(|tree| below(path, tree)))
			.map(lossy)
	}
}

/// Things an evaluation did, by which it is compared with another one.
#[derive(Default)]
struct Lines {
	lines: BTreeSet<String>,
	/// Whether one of them does not say what came of it.
	open: bool,
}

impl Lines {
	/// One use of a file, which is `name` in the report.
	fn file(&mut self, name: &str, event: &Value) {
		self.open |= match event["state"].as_str().unwrap_or("") {
			"contents" | "entries" | "copied" | "link" => !event["digest"].is_string(),
			"failed" => true,
			_ => false,
		};
		self.add(&json!([event["op"], name, event["state"], event["digest"]]));
	}

	fn add(&mut self, line: &Value) {
		self.lines.insert(line.to_string());
	}

	/// A digest of them, if each says what came of it.
	fn digest(&self, key: Option<&Key>, role: &str) -> Option<String> {
		let lines: Vec<&str> = self.lines.iter().map(String::as_str).collect();
		key.filter(|_| !self.open)
			.map(|key| key.digest(role, lines.join("\n").as_bytes()))
	}

	fn json(&self, key: Option<&Key>, role: &str) -> Value {
		json!({"uses": self.lines.len(), "digest": self.digest(key, role)})
	}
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
	/// The index of the first event that brought something in from outside.
	/// What was asked for until then was made of the sources.
	foreign: OnceCell<usize>,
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

	/// `path` without what only says where the project, a copy of it or the
	/// home directory is on this machine.
	fn place(&self, copies: &BTreeSet<String>, path: &str) -> String {
		let copy = split_store_path(path)
			.filter(|(top, _)| copies.contains(&top.to_absolute_path()))
			.map(|(_, below)| format!("<copy>/{below}"));
		copy.unwrap_or_else(|| match below(path, &lossy(self.project)) {
			Some(below) => format!("<project>/{}", below.display()),
			None => portable(path),
		})
	}

	/// The same for any text that can be a path or a reference with one.
	fn place_text(&self, copies: &BTreeSet<String>, text: &str) -> String {
		match local_reference(text) {
			Some((scheme, path, rest)) => {
				format!("{scheme}{}{rest}", self.place(copies, path))
			}
			None => text.to_owned(),
		}
	}

	/// The same for all texts of a value.
	fn place_all(&self, copies: &BTreeSet<String>, value: &Value) -> Value {
		match value {
			Value::String(text) => self.place_text(copies, text).into(),
			Value::Array(items) => items
				.iter()
				.map(|item| self.place_all(copies, item))
				.collect(),
			Value::Object(fields) => fields
				.iter()
				.map(|(name, value)| (name.clone(), self.place_all(copies, value)))
				.collect::<serde_json::Map<_, _>>()
				.into(),
			_ => value.clone(),
		}
	}

	/// What else than its contents the evaluation can know of what it fetched.
	fn facts(&self, copies: &BTreeSet<String>, fetch: &Value) -> Value {
		serde_json::from_str(fetch["facts"].as_str().unwrap_or(""))
			.map_or(Value::Null, |facts| self.place_all(copies, &facts))
	}

	/// What came of the uses of one kind of a file, some of them through links
	/// in the project or the store.
	fn seen(&self, events: &[&Value]) -> Value {
		let seen = |event: &Value| json!({"state": event["state"], "digest": event["digest"]});
		let mut names: BTreeMap<&str, Value> = BTreeMap::new();
		for event in events {
			let name = event["link"].as_str().or(event["path"].as_str());
			let first = names
				.entry(name.unwrap_or(""))
				.or_insert_with(|| seen(event));
			if *first != seen(event) {
				// It changed while the evaluation ran.
				return json!({"state": "varied", "digest": null});
			}
		}
		let mut all: Vec<Value> = Vec::new();
		for seen in names.into_values() {
			if !all.contains(&seen) {
				all.push(seen);
			}
		}
		if all.len() < 2 {
			return all.pop().unwrap_or(Value::Null);
		}
		if let Some(failed) = all.iter().find(|seen| seen["state"] == "failed") {
			return failed.clone();
		}
		// A link and what it leads to are not the same, for example.
		let mut lines = Lines::default();
		for seen in &all {
			lines.file("", seen);
		}
		json!({"state": "several", "digest": lines.digest(self.key, "several")})
	}

	/// What `noxi inputs compare` needs to find out whether an evaluation got
	/// the same from everything that is not an entry of its own. Each event is
	/// in an entry or here:
	///
	/// - `project`: what was read of the project or of a copy of it, by names
	///   that do not depend on where it is; `trees` are the copies as a
	///   whole, which the evaluation can know by their hash, and `facts` their
	///   revisions and times;
	/// - `store`: what was read of other store paths, and fetches that the
	///   code locks;
	/// - `places`: where things are that the evaluation can name, as a path
	///   can end up in any text;
	/// - `settings`: those that were set and are not listed;
	/// - `record`: everything again. If the rest agrees and this does not, the
	///   report lacks something.
	fn evidence(&self, command: &Words) -> Value {
		let copies = self.copies();
		let place = |path: &str| self.place(&copies, path);
		let inside = |path: &str| below(path, &lossy(self.project)).is_some();
		let at_home = |path: &str| !inside(path) && portable(path) != path;
		let (mut project, mut trees, mut facts) =
			(Lines::default(), Lines::default(), Lines::default());
		let (mut store, mut lookups, mut record) =
			(Lines::default(), Lines::default(), Lines::default());
		let given = |word: &str| portable_reference(word) != *word || portable_entry(word) != *word;
		// Code of the command line can name the directory it is in, and
		// `flake metadata` prints where the flake is.
		let mut names_project =
			!command.code.is_empty() || self.command.iter().any(|word| word == "metadata");
		let mut names_home = command.words.iter().any(|(word, _)| given(word));
		for event in self.events {
			let text = |name: &str| event[name].as_str().unwrap_or("");
			let mut said = event.clone();
			if let Some(said) = said.as_object_mut() {
				// Its position, texts of errors, and where a copy is that has
				// another name for the evaluation.
				for name in [
					"at", "error", "contents", "local", "tried", "others", "facts",
				] {
					said.remove(name);
				}
				if event["name"] == "currentTime" {
					said.remove("value");
				}
			}
			match text("event") {
				// It only says that another event can follow.
				"begins" => continue,
				"source" | "file" => {
					let (path, link) = (text("path"), event["link"].as_str());
					let name = link.unwrap_or(path);
					let copied = split_store_path(name)
						.is_some_and(|(top, _)| copies.contains(&top.to_absolute_path()));
					names_project |= inside(name) && !OWN_FILES.contains(&text("op"));
					names_home |= at_home(name) || at_home(path);
					let own = if inside(name) || copied {
						&mut project
					} else {
						&mut store
					};
					if text("event") == "source" {
						own.file(&place(name), event);
					} else if link.is_some() {
						// What it leads to is an entry.
						own.add(&json!(["leads to", place(name), place(path)]));
					}
				}
				"fetch" => {
					let what = json!([
						text("what"),
						self.place_text(&copies, text("input")),
						self.facts(&copies, event),
					]);
					if self.in_project(event) {
						trees.add(&json!([text("what"), text("tree")]));
						facts.add(&what);
					} else if event["locked"] == true {
						store.add(&json!([what, text("tree")]));
					}
				}
				"lookup" => {
					let resolved = event["resolved"].as_str();
					names_project |= resolved.is_some_and(inside);
					names_home |= resolved.is_some_and(at_home);
					lookups.add(&json!([text("path"), resolved.map(place)]));
				}
				_ => {}
			}
			record.add(&self.place_all(&copies, &said));
		}
		let digest = |role: &str, text: &str| self.key.map(|key| key.digest(role, text.as_bytes()));
		let home = std::env::var("HOME").unwrap_or_default();
		let here = std::env::current_dir().unwrap_or_default();
		json!({
			"project": project.json(self.key, "project"),
			"trees": trees.json(self.key, "trees"),
			"facts": facts.json(self.key, "facts"),
			"store": store.json(self.key, "store paths"),
			"places": {
				"home": names_home.then(|| digest("home", &home)),
				"project": names_project.then(|| digest("project", &lossy(self.project))),
				"directory": digest("directory", &place(&lossy(&here))),
				"lookups": lookups.json(self.key, "lookups"),
			},
			"named": {"home": names_home, "project": names_project},
			"settings": self
				.of("settings")
				.last()
				.map_or_else(|| json!({}), |event| event["others"].clone()),
			"record": record.digest(self.key, "record"),
		})
	}

	/// A text for the report, with a digest of `raw` if it is left out.
	fn show(
		&self,
		secrets: &Secrets,
		shown: Shown,
		raw: &str,
		kind: Kind,
		origin: Origin,
	) -> Value {
		if self.values {
			return json!(shown.text());
		}
		self.sealed(secrets.seal(shown, raw, kind, origin), raw)
	}

	fn sealed(&self, shown: Shown, raw: &str) -> Value {
		let raw = portable_reference(&portable_entry(raw));
		shown.json(|| Some(self.key?.digest("text", raw.as_bytes())))
	}

	/// A text that the user or the machine is the origin of.
	fn given(&self, secrets: &Secrets, shown: Shown, raw: &str) -> Value {
		self.show(secrets, shown, raw, Kind::Path, Origin::Given)
	}

	fn show_path(&self, secrets: &Secrets, path: &str, origin: Origin) -> Value {
		let shown = self.show(
			secrets,
			Shown::whole(portable(path)),
			path,
			Kind::Path,
			origin,
		);
		if !shown["shown"].is_null() || shown.is_string() {
			return shown;
		}
		// The directory says at least where to look.
		match secrets.above(path) {
			Some(above) => {
				let mut shown = shown;
				shown["shown"] = json!(format!("{}/{}", portable(above), seal::LEFT_OUT));
				shown
			}
			None => shown,
		}
	}

	/// Where the text of an event of the evaluation comes from.
	fn origin(&self, event: &Value) -> Origin {
		let at = event["at"].as_u64().map_or(usize::MAX, |at| at as usize);
		if at <= *self.foreign.get().unwrap_or(&0) {
			Origin::Clean
		} else {
			Origin::Evaluated
		}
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
		// The files can have anything in them.
		let read = |name: &str, form: fn(&str) -> bool| {
			fs::read_to_string(root.join(name))
				.ok()
				.map(|text| text.trim().to_owned())
				.filter(|text| form(text))
		};
		let release = |text: &str| {
			text.split_once('.').is_some_and(|(year, month)| {
				[year, month]
					.iter()
					.all(|part| part.len() == 2 && part.bytes().all(|c| c.is_ascii_digit()))
			})
		};
		if !root.join("lib/.version").is_file() || !root.join("pkgs/top-level").is_dir() {
			return Value::Null;
		}
		json!({
			"release": read("lib/.version", release),
			"revision": read(".git-revision", |text| {
				text.len() == 40 && text.bytes().all(|c| c.is_ascii_hexdigit())
			}),
			// `pre1234.0123456789ab`, or `.1234.0123456789ab` after a release.
			"versionSuffix": read(".version-suffix", |text| {
				text.trim_start_matches("pre")
					.trim_start_matches('.')
					.split_once('.')
					.is_some_and(|(count, revision)| {
						count.len() <= 8
							&& count.bytes().all(|c| c.is_ascii_digit())
							&& revision.len() == 12
							&& revision.bytes().all(|c| c.is_ascii_hexdigit())
					})
			}),
		})
	}

	/// The paths of the store that hold copies of the project.
	fn copies(&self) -> BTreeSet<String> {
		self.of("fetch")
			.filter(|event| self.in_project(event))
			.filter_map(|event| event["tree"].as_str().map(str::to_owned))
			.collect()
	}

	/// Whether what was fetched is in the project.
	fn in_project(&self, fetch: &Value) -> bool {
		fetch["local"]
			.as_str()
			.is_some_and(|path| Path::new(path).starts_with(self.project))
	}

	/// The trees that lookups led to.
	fn lookups(&self) -> Vec<&str> {
		self.of("lookup")
			.filter_map(|event| event["tree"].as_str())
			.collect()
	}

	/// The first event that brought in something from outside, and whether
	/// anything could have that a message quotes, such as a failed fetch.
	fn first_foreign(&self, command: &Words) -> (usize, bool) {
		let settings = self.of("settings").any(|event| {
			["allowed-uris", "flake-registry"].iter().any(|name| {
				event["settings"][name]
					.as_str()
					.is_some_and(|value| !show_setting(name, value).is_whole())
			})
		});
		let given = settings
			|| !command.code.is_empty()
			|| !command.values.is_empty()
			|| command.files
			|| self.configured().values().any(|entry| !entry.is_whole())
			|| self.of("registry").any(|event| {
				["original", "resolved"].iter().any(|name| {
					event[name]
						.as_str()
						.is_some_and(|text| !seal::reference(text).is_whole())
				})
			});
		if given {
			// The first event is the one of the settings.
			return (0, true);
		}
		let lookups = self.lookups();
		let mut copies = BTreeSet::new();
		let mut attempted = false;
		for (index, event) in self.events.iter().enumerate() {
			if event["event"] == "begins" && event["what"] != "filter" {
				// Only a message can say something of it until it has ended.
				attempted |= !self.in_project(event);
				continue;
			}
			if !harmless(event, &copies, &lookups, self.project) {
				return (index, true);
			}
			if event["event"] == "fetch" {
				copies.extend(event["tree"].as_str().map(str::to_owned));
			}
		}
		(usize::MAX, attempted)
	}

	/// What the evaluation could make a text of, and what it could not have
	/// got from anywhere else.
	fn secrets(&self, command: &Words) -> Secrets {
		if self.values {
			return Secrets::default();
		}
		let (foreign, quotes) = self.first_foreign(command);
		let _ = self.foreign.set(foreign);
		let mut secrets = Secrets::with(self.known(command));
		if quotes {
			secrets.quote(if command.code.is_empty() {
				seal::QUOTES
			} else {
				"it can quote the code of the command, and what the evaluation read; run the command itself to see it"
			});
		} else if self.command.first().is_some_and(|word| word == "build") {
			secrets
				.quote("it can quote what the substituters said; run the command itself to see it");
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
				continue;
			}
			// A name can be the value of another variable.
			let clean = self
				.of("env")
				.any(|event| event["name"] == *name && self.origin(event) == Origin::Clean);
			let label = if clean || secrets.known().variable(name) {
				format!("${name}")
			} else {
				"a variable".to_owned()
			};
			secrets.add_variable(name, label, value);
		}
		for (flag, value) in &command.values {
			secrets.add(flag.as_str(), value.as_bytes());
		}
		secrets
	}

	/// The texts that are known to be harmless wherever they are.
	fn known(&self, command: &Words) -> Known {
		let home = std::env::var("HOME")
			.ok()
			.map(|home| home.trim_end_matches('/').to_owned())
			.filter(|home| !home.is_empty());
		let (lookups, copies) = (self.lookups(), self.copies());
		let read = |event: &&Value| {
			matches!(event["event"].as_str(), Some("source" | "file"))
				&& event["state"] == "contents"
				&& !(event["event"] == "source"
					&& OWN_FILES.contains(&event["op"].as_str().unwrap_or("")))
		};
		// Nixpkgs is large, and what it asks for is known.
		let mut trees: BTreeMap<String, bool> = BTreeMap::new();
		let mut nixpkgs = |path: &str| {
			let tree = lookups
				.iter()
				.find(|tree| below(path, tree).is_some())
				.map(|tree| (*tree).to_owned())
				.or_else(|| split_store_path(path).map(|(top, _)| top.to_absolute_path()));
			tree.is_some_and(|tree| {
				*trees
					.entry(tree)
					.or_insert_with_key(|tree| !self.nixpkgs(tree).is_null())
			})
		};
		let (mut own, mut others, mut data) = (Vec::new(), Vec::new(), Vec::new());
		for event in self.events.iter().filter(read) {
			let (Some(path), Some(file)) = (event["path"].as_str(), event["contents"].as_str())
			else {
				continue;
			};
			let source = |code| Source {
				code,
				file: PathBuf::from(file),
				base: Path::new(path)
					.parent()
					.map(Path::to_owned)
					.unwrap_or_default(),
			};
			if event["event"] == "source" && own_code(event, &copies, &lookups, self.project) {
				own.push(source(Code::Own));
			} else if nixpkgs(path) {
			} else if file.ends_with(".nix") {
				others.push(source(Code::Other));
			} else if fs::metadata(file).is_ok_and(|file| file.is_file() && file.len() <= SMALL) {
				data.extend(fs::read(file).map(|text| String::from_utf8_lossy(&text).into_owned()));
			}
		}
		let known = Known::new(home, data);
		let here = std::env::current_dir().unwrap_or_default();
		for (word, shown) in &command.words {
			if shown.is_whole() {
				known.add(word, &here);
			}
		}
		for code in &command.code {
			known.learn(code, Code::Typed, &here);
		}
		for (entry, shown) in self.configured() {
			let value = entry
				.split_once('=')
				.map_or(entry.as_str(), |(_, value)| value);
			if shown.is_whole() {
				known.add(value, &here);
			}
		}
		let lock = fs::read_to_string(self.project.join("flake.lock")).unwrap_or_default();
		for text in seal::strings(&lock).iter().filter(|text| text.len() > 2) {
			known.add(text, self.project);
		}
		for source in own.into_iter().chain(others) {
			known.learn_later(source);
		}
		for event in self.of("registry") {
			let (original, resolved) = (
				event["original"].as_str().unwrap_or(""),
				event["resolved"].as_str().unwrap_or(""),
			);
			// The rest of what it leads to is written in the registry.
			if self.origin(event) == Origin::Clean || known.reference(original) {
				known.add(resolved, &here);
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
		let secrets = self.secrets(&command);
		self.build(&command, &secrets)
	}

	/// The NAR hash of a path of the store, and the path below that.
	fn stored(&self, path: &str) -> Option<(Option<String>, String)> {
		let (path, below) = split_store_path(path)?;
		let hash = self
			.store
			.and_then(|store| store.store.query_path_info(&path).ok()?)
			.map(|info| format!("sha256:{}", hex(&info.nar_hash)));
		Some((hash, below))
	}

	/// What tells the contents of a lookup result apart from others.
	fn contents(&self, event: &Value) -> Value {
		if let Some(hash) = event["builtin"].as_str() {
			return json!({"kind": "built in", "sha256": hash});
		}
		let resolved = event["resolved"].as_str().unwrap_or("");
		if let Some((hash, below)) = self.stored(resolved) {
			return json!({"kind": "store", "narHash": hash, "below": below});
		}
		// What the evaluation saw of the tree is all that it depends on, so
		// each use of something there is a line, also of a file that belongs
		// to the project or that is reached through a link. One that does not
		// say what was seen makes the lookup as a whole unknown.
		let tree = event["tree"].as_str().unwrap_or(resolved);
		let mut lines = Lines::default();
		let (below_tree, copies) = (Tree::new(tree), self.copies());
		for event in self.events {
			let text = |name: &str| event[name].as_str().unwrap_or("");
			match text("event") {
				"file" | "source" => {
					let Some(name) = below_tree.below(event) else {
						continue;
					};
					lines.file(&name, event);
				}
				"fetch" => {
					let Some(name) = below_tree.below(event) else {
						continue;
					};
					// It is named by its contents. Copies of the project are
					// compared with that.
					let tree = text("tree");
					let tree = (!copies.contains(tree)).then_some(tree);
					lines.add(&json!(["fetch", name, tree]));
				}
				_ => {}
			}
		}
		lines.add(&json!(["found", below(resolved, tree).map(lossy)]));
		json!({"kind": "outside", "digest": lines.digest(self.key, "tree")})
	}

	fn lookup(
		&self,
		secrets: &Secrets,
		event: &Value,
		configured: &BTreeMap<String, Shown>,
	) -> Value {
		let path = event["path"].as_str().unwrap_or("");
		let origin = self.origin(event);
		let name = self.show(secrets, Shown::whole(path), path, Kind::Lookup, origin);
		let entry = |text: &str| match configured.get(text) {
			Some(shown) => self.given(secrets, shown.clone(), text),
			None => {
				let shown = seal::entries(&[portable_entry(text)]).remove(0);
				self.show(secrets, shown, text, Kind::Entry, origin)
			}
		};
		let from = event["entry"].as_str();
		let builtin = event["builtin"].is_string();
		let tree = event["tree"].as_str();
		let identity = tree.map_or(Value::Null, |tree| self.nixpkgs(tree));
		// The evaluation fetched it, and its name is made of its contents.
		let fetched = event["resolved"].as_str().is_some_and(|resolved| {
			self.of("fetch").any(|event| {
				event["tree"]
					.as_str()
					.is_some_and(|tree| below(resolved, tree).is_some())
			})
		});
		let resolved = event["resolved"].as_str().map(|resolved| {
			if fetched && identity.is_null() && !self.values {
				return self.sealed(Shown::withheld(seal::CONTENT_HASH), resolved);
			}
			let given = name.is_string()
				&& (builtin || from.is_some_and(|from| configured.contains_key(from)));
			self.show_path(
				secrets,
				resolved,
				if given { Origin::Given } else { origin },
			)
		});
		let shown = resolved.as_ref().is_some_and(Value::is_string);
		let identity = if shown { identity } else { Value::Null };
		let mut contents = match &resolved {
			Some(_) => self.contents(event),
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
		let read = tree.map(Tree::new).map_or(0, |tree| {
			self.events
				.iter()
				.filter(|event| {
					(event["event"] == "source" || event["event"] == "file")
						&& event["state"] == "contents"
						&& tree.below(event).is_some()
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

		// Files that belong to a lookup are not inputs of their own.
		let trees: Vec<Tree> = self
			.lookups()
			.into_iter()
			.filter(|tree| !tree.starts_with(store_dir()))
			.collect::<BTreeSet<_>>()
			.into_iter()
			.map(Tree::new)
			.collect();
		let mut files: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
		for event in self.of("file") {
			let path = event["path"].as_str().unwrap_or("");
			if !trees.iter().any(|tree| tree.below(event).is_some()) {
				files.entry(path).or_default().push(event);
			}
		}

		for event in self.of("lookup") {
			uses.push(self.lookup(secrets, event, &configured));
		}
		for event in self.of("env").filter(|event| event["hidden"] != true) {
			let raw = event["name"].as_str().unwrap_or("");
			let name = if self.values {
				json!(raw)
			} else {
				self.sealed(secrets.seal_variable(raw, self.origin(event)), raw)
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
						.map(|raw| self.given(secrets, configured[&raw].clone(), &raw))
						.collect::<Vec<_>>()
						.into()
				} else {
					self.given(secrets, show_setting(name, value), value)
				},
				"pin": pin,
			}));
		}
		// What was fetched: its contents, by the store path that they give, and
		// what else the evaluation can know of it.
		let copies = self.copies();
		let fetched = |event: &Value| {
			let digest = |role: &str, text: &str| Some(self.key?.digest(role, text.as_bytes()));
			json!({
				"contents": digest("fetched", event["tree"].as_str().unwrap_or("")),
				"facts": digest("facts", &self.facts(&copies, event).to_string()),
			})
		};
		for event in self.of("registry") {
			let raw = event["original"].as_str().unwrap_or("");
			let origin = self.origin(event);
			let name = self.show(secrets, show_reference(raw), raw, Kind::Reference, origin);
			let resolved = event["resolved"].as_str().unwrap_or("");
			let fetch = self.of("fetch").find(|fetch| fetch["input"] == resolved);
			uses.push(json!({
				"kind": "registry",
				// What it became is written in the registry.
				"resolved": self.show(
					secrets,
					show_reference(resolved),
					resolved,
					Kind::Reference,
					if name.is_string() { Origin::Given } else { Origin::Evaluated },
				),
				"registry": event["registry"],
				"dir": event["dir"].as_str().map(|dir| {
					let shown = show_reference(&format!("path:.?dir={dir}"));
					self.show(
						secrets,
						if shown.is_whole() {
							Shown::whole(dir)
						} else {
							Shown::withheld("it can hold credentials")
						},
						dir,
						Kind::Reference,
						if name.is_string() { Origin::Given } else { Origin::Evaluated },
					)
				}),
				"fetched": fetch.map(fetched),
				"pin": format!(
					"refer to the source directly, with a revision, instead of '{}', or pin the registry entry with `noxi registry pin`",
					seal::text(&name)
				),
				"name": name,
			}));
		}
		for event in self.of("fetch") {
			// The project itself is a source, not an ambient input.
			if event["locked"] == true || self.in_project(event) {
				continue;
			}
			let raw = event["input"].as_str().unwrap_or("");
			let origin = self.origin(event);
			let name = self.show(secrets, show_reference(raw), raw, Kind::Reference, origin);
			let public = event["tree"]
				.as_str()
				.is_some_and(|tree| !self.nixpkgs(tree).is_null());
			uses.push(json!({
				"kind": "fetch",
				"what": event["what"],
				"resolved": event["result"].as_str().map(|result| {
					if self.values {
						return json!(show_reference(result).text());
					}
					let shown = if name.is_string() || name["shown"].is_string() {
						seal::fetched(raw, result, public)
					} else {
						// It says again what was asked for.
						Shown::withheld("what was asked for is left out")
					};
					self.sealed(shown, result)
				}),
				"name": name,
				"fetched": fetched(event),
				// Whether the result names a revision or hash.
				"pinned": event["result"].as_str().and_then(version).is_some(),
				"pin": "give the fetch a hash (sha256 or narHash) or a revision, or make it a locked flake input",
			}));
		}
		for (path, events) in &files {
			// Where a link leads is written in the project, if the evaluation
			// did not choose the link.
			let origin = events
				.iter()
				.map(|event| match event["link"].as_str() {
					Some(link)
						if self
							.show_path(secrets, link, self.origin(event))
							.is_string() =>
					{
						Origin::Given
					}
					Some(_) => Origin::Evaluated,
					None => self.origin(event),
				})
				.find(|origin| *origin != Origin::Evaluated)
				.unwrap_or(Origin::Evaluated);
			let mut ops: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
			for event in events {
				ops.entry(event["op"].as_str().unwrap_or(""))
					.or_default()
					.push(event);
			}
			let ops: BTreeMap<&str, Value> = ops
				.iter()
				.map(|(op, events)| (*op, self.seen(events)))
				.collect();
			uses.push(json!({
				"kind": "file",
				"name": self.show_path(secrets, path, origin),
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
		// `Ambient` can say more than this knows of.
		for event in self.events {
			let known = [
				"begins",
				"builtin",
				"env",
				"fetch",
				"file",
				"lookup",
				"lookup path",
				"registry",
				"settings",
				"source",
			];
			if !event["event"]
				.as_str()
				.is_some_and(|name| known.contains(&name))
			{
				uses.push(json!({"kind": "unknown", "name": event["event"], "pin": null}));
			}
		}
		if let Some(event) = self.of("settings").last() {
			for name in SETTINGS {
				let value = event["settings"][name]
					.as_str()
					.map(|value| self.given(secrets, show_setting(name, value), value));
				settings.insert(name, json!(value));
			}
		}
		let hidden: BTreeSet<String> = self
			.of("env")
			.filter(|event| event["hidden"] == true)
			.filter_map(|event| Some((event["name"].as_str()?, self.origin(event))))
			.map(|(name, origin)| {
				if self.values {
					name.to_owned()
				} else {
					secrets.seal_variable(name, origin).text().to_owned()
				}
			})
			.collect();
		let shown: Vec<Value> = command
			.words
			.iter()
			.map(|(raw, shown)| {
				if self.values {
					json!(raw)
				} else {
					self.given(secrets, shown.clone(), raw)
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
			"evidence": self.evidence(command),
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
				// The home directory of another user has another name.
				"digest": self.key.filter(|_| set.is_some()).map(|key| {
					let entries: Vec<String> =
						entries.iter().map(|entry| portable_entry(entry)).collect();
					key.digest("NIX_PATH", entries.join("\n").as_bytes())
				}),
				"value": set
					.filter(|_| self.values)
					.map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned()),
				"via": "lookup path",
				"pin": "use locked flake inputs, or `-I` entries that name locked sources, instead of NIX_PATH",
			})
		})
	}
}

/// Give each link a digest of what it names. A place in the project is written
/// relative to it, which can only be done once all copies of it are known.
fn name_links(events: &mut [Value], project: &Path, key: Option<&Key>) {
	let named: Vec<Option<String>> = {
		let run = Run {
			command: &[],
			status: Default::default(),
			errors: "",
			events,
			project,
			key,
			values: false,
			store: None,
			foreign: OnceCell::new(),
		};
		let copies = run.copies();
		run.events
			.iter()
			.map(|event| Some(run.place(&copies, event["target"].as_str()?)))
			.collect()
	};
	for (event, named) in events.iter_mut().zip(named) {
		if let Some(named) = named {
			event["digest"] = json!(key.map(|key| key.digest("link", named.as_bytes())));
		}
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
	let mut events = fs::read_to_string(&record)?
		.lines()
		.enumerate()
		.map(|(index, line)| {
			let mut event: Value = serde_json::from_str(line)?;
			event["at"] = json!(index);
			Ok(event)
		})
		.collect::<Result<Vec<Value>, serde_json::Error>>()
		.map_err(|e| Failure::Error(format!("reading the record of the command: {e}")))?;
	let errors =
		String::from_utf8_lossy(&nix_compat::log::filter_ansi_escapes(&output.stderr, true))
			.trim_end()
			.to_owned();
	name_links(&mut events, &project, key.as_ref());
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
		foreign: OnceCell::new(),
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
