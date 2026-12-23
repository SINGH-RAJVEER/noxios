//! `noxi inputs ambient`: what one command's evaluation took from the
//! machine rather than from its sources, found out by running it with the
//! evaluator's ambient observer, and `noxi inputs compare`, which names what
//! differs between two such reports.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Mutex;

use nix_compat::nixcpp::settings::Settings;
use nix_compat::nixhash::{HashAlgo, NixHashDigester};
use nix_compat::store_path::store_dir;
use noxi_eval::ambient::{self, Ambient};
use serde_json::{Value, json};

use super::super::command_store::print_json;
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
given. With --key-file, each value and each file outside the project gets a
keyed digest (HMAC-SHA-256), so that reports made with the same key on two
machines can be compared without showing the values. Without a key, only
whether a variable was set is recorded.

  --json          print the report as JSON, for `noxi inputs compare`
  --key-file F    the secret key for digests; use the same file on both machines
  --show-values   include the values of environment variables
  --project DIR   files below DIR are part of the project (default: the Git
                  work tree of the current directory, or the directory)

The exit status is 0 if the command succeeded, 1 if it failed (the report then
covers what was evaluated before the failure).";

pub(super) const COMPARE_USAGE: &str = "Usage: noxi inputs compare [--json] A.json B.json

Compare two reports of `noxi inputs ambient --json`, made on two machines or
at two times, and name each ambient input that differs, that only one of them
used, or that cannot be compared. The exit status is 0 if everything was
compared and nothing differs, 1 if something differs, and 2 if nothing that
could be compared differs but something could not be compared, or a command
failed and its report is incomplete.";

/// The hidden command that runs a command with the observer:
/// `RECORD KEYFILE|- values|names ARG...`.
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
const SETTINGS: &[&str] = &[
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

/// The report's format version.
const VERSION: u64 = 1;

/// Values of variables shorter than this are not looked for in messages,
/// where they would match by chance.
const SHORTEST_VALUE: usize = 3;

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
	file: Mutex<fs::File>,
	key: Option<Key>,
	values: bool,
}

impl Recorder {
	fn write(&self, value: Value) {
		if let Ok(mut file) = self.file.lock()
			&& let Err(error) = writeln!(file, "{value}")
		{
			eprintln!("error: recording an ambient input: {error}");
		}
	}

	fn event(&self, event: Ambient<'_>) {
		let text = |path: &Path| path.to_string_lossy().into_owned();
		let value = match event {
			Ambient::Lookup {
				path,
				tried,
				found,
				resolved,
			} => json!({
				"event": "lookup",
				"path": path,
				"tried": tried,
				"entry": found,
				"resolved": resolved.ok().map(text),
				"error": resolved.err(),
			}),
			Ambient::Env {
				name,
				value,
				hidden,
			} => {
				let name = String::from_utf8_lossy(name.as_bytes()).into_owned();
				let digest = match (&self.key, value) {
					(Some(key), Some(value)) => {
						Some(key.digest(&format!("env:{name}"), value.as_bytes()))
					}
					_ => None,
				};
				json!({
					"event": "env",
					"name": name,
					"hidden": hidden,
					"set": value.is_some(),
					"digest": digest,
					"value": value
						.filter(|_| self.values)
						.map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned()),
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
				"local": local.map(text),
				"locked": locked,
				"result": result,
			}),
			Ambient::File { op, path, found } => {
				json!({"event": "file", "op": op, "path": text(path), "found": found})
			}
		};
		self.write(value);
	}
}

static RECORDER: std::sync::OnceLock<Recorder> = std::sync::OnceLock::new();

pub(super) fn workflow(settings: Settings, args: Vec<String>) -> Result<ExitCode, Failure> {
	let [_, record, key, values, rest @ ..] = args.as_slice() else {
		return Err(Failure::Usage("an incomplete ambient workflow".into()));
	};
	let file = fs::OpenOptions::new().append(true).open(record)?;
	let key = match key.as_str() {
		"-" => None,
		path => Some(Key::read(Path::new(path))?),
	};
	let recorder = Recorder {
		file: Mutex::new(file),
		key,
		values: values == "values",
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
		.map(|name| (*name, settings.get(name).map(clean)))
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

/// What a Nixpkgs tree at `root` says about itself.
fn nixpkgs_identity(root: &Path) -> Value {
	let read = |name: &str| {
		fs::read_to_string(root.join(name))
			.ok()
			.map(|text| text.trim().to_owned())
			.filter(|text| !text.is_empty())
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

/// `text` without the user names and passwords of the URLs in it.
fn clean(text: &str) -> String {
	let mut result = String::new();
	let mut rest = text;
	while let Some(at) = rest.find("://") {
		let (before, after) = rest.split_at(at + 3);
		result.push_str(before);
		let end = after
			.find(|c: char| c.is_whitespace() || "/?#'\"".contains(c))
			.unwrap_or(after.len());
		rest = match after[..end].rfind('@') {
			Some(user) => &after[user + 1..],
			None => after,
		};
	}
	result + rest
}

/// Replace the values of variables in a string or a list of them.
fn redact(value: &mut Value, secrets: &[(String, String)]) {
	match value {
		Value::String(text) => {
			for (name, secret) in secrets {
				if text.contains(secret.as_str()) {
					*text = text.replace(secret.as_str(), &format!("<value of ${name}>"));
				}
			}
		}
		Value::Array(items) => items.iter_mut().for_each(|item| redact(item, secrets)),
		_ => {}
	}
}

/// The store path that `path` is in, links followed.
fn in_store(path: &str) -> Option<String> {
	let path = fs::canonicalize(path).ok()?;
	let inside = path.strip_prefix(store_dir()).ok()?;
	let name = inside.components().next()?;
	Some(
		Path::new(store_dir())
			.join(name)
			.to_string_lossy()
			.into_owned(),
	)
}

/// The directory of a lookup path result: the entry's tree that `<name>` or
/// `<name/sub>` is in.
fn lookup_root(path: &str, resolved: &Path) -> PathBuf {
	let depth = path.split('/').filter(|part| !part.is_empty()).count();
	let mut root = resolved.to_owned();
	for _ in 1..depth {
		root.pop();
	}
	if root.is_file() {
		root.pop();
	}
	root
}

fn home() -> Option<PathBuf> {
	std::env::var_os("HOME")
		.filter(|home| !home.is_empty())
		.map(PathBuf::from)
}

/// `path` with the home directory written as `~`, so that reports of two
/// users compare.
fn portable(path: &str) -> String {
	match home() {
		Some(home) if Path::new(path).starts_with(&home) && home != Path::new("/") => {
			let rest = Path::new(path).strip_prefix(&home).expect("checked");
			if rest.as_os_str().is_empty() {
				"~".into()
			} else {
				format!("~/{}", rest.display())
			}
		}
		_ => path.to_owned(),
	}
}

/// Build the report from the recorded events.
fn report(
	command: &[String],
	status: std::process::ExitStatus,
	errors: &str,
	events: &[Value],
	project: &Path,
	key: Option<&Key>,
	values: bool,
) -> Value {
	let mut uses: Vec<Value> = Vec::new();
	let mut hidden: BTreeSet<String> = BTreeSet::new();
	let mut settings = Value::Null;
	let mut lookup_roots: Vec<(String, PathBuf)> = Vec::new();
	let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
	let mut first = |kind: &str, name: &str| seen.insert((kind.to_owned(), name.to_owned()));

	for event in events {
		match event["event"].as_str() {
			Some("settings") => settings = event["settings"].clone(),
			Some("lookup") => {
				let path = event["path"].as_str().unwrap_or("");
				if !first("lookup", path) {
					continue;
				}
				let resolved = event["resolved"].as_str();
				let identity = resolved
					.map(|resolved| lookup_root(path, Path::new(resolved)))
					.map(|root| {
						lookup_roots.push((path.to_owned(), root.clone()));
						nixpkgs_identity(&root)
					})
					.unwrap_or(Value::Null);
				let entry = event["entry"].as_str();
				let pin = match (entry, resolved) {
					(_, None) => "the lookup failed; nothing to pin".to_owned(),
					(None, Some(_)) => {
						"built into noxi (<nix/...>); the same on every machine with this noxi"
							.to_owned()
					}
					(Some(_), Some(_)) => match identity["revision"].as_str() {
						Some(revision) => format!(
							"use a locked source instead of <{path}>: a flake input, or `-I {path}=https://github.com/NixOS/nixpkgs/archive/{revision}.tar.gz`, or `fetchTarball` with its sha256"
						),
						None => format!(
							"use a locked source instead of <{path}>: a flake input, or `fetchTarball {{ url = ...; sha256 = ...; }}`; the revision of this tree is unknown"
						),
					},
				};
				uses.push(json!({
					"kind": "lookup",
					"name": path,
					"entry": entry.map(clean),
					"tried": event["tried"]
						.as_array()
						.into_iter()
						.flatten()
						.filter_map(Value::as_str)
						.map(clean)
						.collect::<Vec<_>>(),
					"resolved": resolved,
					"store": resolved.and_then(in_store),
					"error": event["error"].as_str().map(clean),
					"nixpkgs": identity,
					"pin": pin,
				}));
			}
			Some("env") => {
				let name = event["name"].as_str().unwrap_or("");
				if event["hidden"] == true {
					hidden.insert(name.to_owned());
					continue;
				}
				if !first("env", name) {
					continue;
				}
				let mut entry = json!({
					"kind": "env",
					"name": name,
					"set": event["set"],
					"digest": event["digest"],
					"pin": format!("pass the value as an argument (`--argstr`) or set it in the expression instead of reading ${name}"),
				});
				if values {
					entry["value"] = event["value"].clone();
				}
				uses.push(entry);
			}
			Some("builtin") => {
				let name = event["name"].as_str().unwrap_or("");
				if !first("builtin", name) {
					continue;
				}
				let pin = if name == "currentTime" {
					"remove the use of builtins.currentTime, or pass the time as an argument; it changes on every run"
				} else if name == "nixPath" {
					"use locked sources instead of the lookup path"
				} else {
					"write the system out, or take it as an argument (for flakes, select `packages.<system>` explicitly)"
				};
				uses.push(json!({
					"kind": "builtin",
					"name": name,
					"resolved": event["value"].as_str().map(clean),
					"pin": pin,
				}));
			}
			Some("registry") => {
				let name = event["original"].as_str().unwrap_or("");
				if !first("registry", name) {
					continue;
				}
				uses.push(json!({
					"kind": "registry",
					"name": name,
					"resolved": event["resolved"],
					"registry": event["registry"],
					"pin": format!("refer to the source directly, with a revision, instead of '{name}', or pin the registry entry with `noxi registry pin`"),
				}));
			}
			Some("fetch") => {
				// The project itself is a source, not an ambient input.
				if event["locked"] == true
					|| event["local"]
						.as_str()
						.is_some_and(|path| Path::new(path).starts_with(project))
				{
					continue;
				}
				let name = event["input"].as_str().unwrap_or("");
				if !first("fetch", name) {
					continue;
				}
				uses.push(json!({
					"kind": "fetch",
					"name": name,
					"what": event["what"],
					"resolved": event["result"],
					"pin": "give the fetch a hash (sha256 or narHash) or a revision, or make it a locked flake input",
				}));
			}
			_ => {}
		}
	}

	// Files outside the project, the store and the trees of the lookups.
	let mut files: BTreeMap<String, (BTreeSet<String>, bool)> = BTreeMap::new();
	let mut in_lookups: BTreeMap<String, usize> = BTreeMap::new();
	for event in events.iter().filter(|event| event["event"] == "file") {
		let Some(path) = event["path"].as_str() else {
			continue;
		};
		let mut file = Path::new(path);
		// A link in the project can lead out of it.
		let target = fs::canonicalize(file).ok();
		if file.starts_with(project)
			&& let Some(target) = &target
		{
			file = target;
		}
		if file.starts_with(project) || file.starts_with(store_dir()) {
			continue;
		}
		if let Some((name, _)) = lookup_roots.iter().find(|(_, root)| file.starts_with(root)) {
			*in_lookups.entry(name.clone()).or_default() += 1;
			continue;
		}
		let entry = files
			.entry(file.to_string_lossy().into_owned())
			.or_default();
		entry
			.0
			.insert(event["op"].as_str().unwrap_or("").to_owned());
		entry.1 |= event["found"] == true;
	}
	for (path, (ops, found)) in &files {
		let digest = match key {
			Some(key) if ops.contains("read") => fs::read(path)
				.ok()
				.map(|bytes| key.digest(&format!("file:{}", portable(path)), &bytes)),
			_ => None,
		};
		uses.push(json!({
			"kind": "file",
			"name": portable(path),
			"ops": ops,
			"found": found,
			"digest": digest,
			"pin": "move the file into the project, or make it an input",
		}));
	}
	for lookup in uses.iter_mut().filter(|entry| entry["kind"] == "lookup") {
		let name = lookup["name"].as_str().unwrap_or("").to_owned();
		lookup["filesRead"] = json!(in_lookups.get(&name).copied().unwrap_or(0));
	}
	// `builtins.findFile` can search a list that the code gives, so NIX_PATH
	// was only used if one of its entries was.
	let set = std::env::var_os("NIX_PATH");
	let entries = noxi_eval::parse_nix_path(&set.clone().unwrap_or_default().to_string_lossy());
	let from_variable = events.iter().any(|event| {
		let used = |entry: &str| entries.iter().any(|item| item == entry);
		match event["event"].as_str() {
			Some("lookup") => event["tried"]
				.as_array()
				.is_some_and(|tried| tried.iter().filter_map(Value::as_str).any(used)),
			Some("builtin") if event["name"] == "nixPath" => event["value"]
				.as_str()
				.is_some_and(|value| value.split(' ').any(used)),
			_ => false,
		}
	});
	let named = uses
		.iter()
		.any(|entry| entry["kind"] == "env" && entry["name"] == "NIX_PATH");
	if from_variable && !named {
		uses.push(json!({
			"kind": "env",
			"name": "NIX_PATH",
			"set": set.is_some(),
			"digest": match (key, &set) {
				(Some(key), Some(value)) => Some(key.digest("env:NIX_PATH", value.as_bytes())),
				_ => None,
			},
			"value": set.filter(|_| values).map(|value| clean(&value.to_string_lossy())),
			"via": "lookup path",
			"pin": "use locked flake inputs, or `-I` entries that name locked sources, instead of NIX_PATH",
		}));
	}
	let mut errors = json!(clean(errors));
	let mut command = json!(command.iter().map(|word| clean(word)).collect::<Vec<_>>());
	if !values {
		// An error message, a path or a URL can hold the value of a variable
		// that the evaluation put there.
		let mut secrets: Vec<(String, String)> = uses
			.iter()
			.filter(|entry| entry["kind"] == "env")
			.filter_map(|entry| entry["name"].as_str())
			// Its entries are what the report is about.
			.filter(|name| *name != "NIX_PATH")
			.filter_map(|name| Some((name.to_owned(), std::env::var(name).ok()?)))
			.filter(|(_, value)| value.len() >= SHORTEST_VALUE)
			.collect();
		secrets.sort_by_key(|(_, value)| std::cmp::Reverse(value.len()));
		redact(&mut errors, &secrets);
		redact(&mut command, &secrets);
		for entry in uses.iter_mut().filter(|entry| {
			matches!(
				entry["kind"].as_str(),
				Some("fetch" | "file" | "lookup" | "registry")
			)
		}) {
			for field in ["name", "entry", "tried", "resolved", "error", "pin"] {
				if let Some(value) = entry.get_mut(field) {
					redact(value, &secrets);
				}
			}
		}
	}
	json!({
		"version": VERSION,
		"command": command,
		"succeeded": status.success(),
		"status": status.to_string(),
		"errors": errors,
		"project": portable(&project.to_string_lossy()),
		"key": key.map(Key::id),
		"values": values,
		"uses": uses,
		"hidden": hidden,
		"settings": settings,
	})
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
	let values = args.has("show-values");
	let project = project_root(args.value("project"))?;
	let directory = tempfile::tempdir()?;
	let record = directory.path().join("record");
	fs::File::create(&record)?;
	let key_argument = match key_file {
		Some(path) => fs::canonicalize(path)?.into_os_string(),
		None => "-".into(),
	};
	let output = Command::new(std::env::current_exe()?)
		.arg(WORKFLOW)
		.arg(&record)
		.arg(key_argument)
		.arg(if values { "values" } else { "names" })
		.args(&command)
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::piped())
		.output()?;
	let events = fs::read_to_string(&record)?
		.lines()
		.map(serde_json::from_str)
		.collect::<Result<Vec<Value>, _>>()
		.map_err(|e| Failure::Error(format!("reading the record of the command: {e}")))?;
	let errors = String::from_utf8_lossy(&output.stderr)
		.trim_end()
		.to_owned();
	let report = report(
		&args.parsed.operands,
		output.status,
		&errors,
		&events,
		&project,
		key.as_ref(),
		values,
	);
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
	let command: Vec<&str> = report["command"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(Value::as_str)
		.collect();
	writeln!(out, "ambient inputs of: noxi {}", command.join(" "))?;
	if report["succeeded"] != true {
		writeln!(
			out,
			"the command failed ({}); this covers what it evaluated before that:",
			report["status"].as_str().unwrap_or("")
		)?;
		for line in report["errors"].as_str().unwrap_or("").lines().take(SHORT) {
			writeln!(out, "  | {line}")?;
		}
	}
	let uses: Vec<&Value> = report["uses"].as_array().into_iter().flatten().collect();
	let of = |kind: &'static str| {
		uses.iter()
			.copied()
			.filter(move |entry| entry["kind"] == kind)
	};
	let text = |value: &Value| value.as_str().unwrap_or("").to_owned();
	let mut sections = 0;
	let mut section = |out: &mut Vec<u8>, title: &str| -> io::Result<()> {
		sections += 1;
		writeln!(out, "\n{title}")
	};

	if of("lookup").next().is_some() {
		section(&mut out, "lookup path (NIX_PATH, -I, nix-path)")?;
		for entry in of("lookup") {
			match entry["resolved"].as_str() {
				Some(resolved) => {
					write!(out, "  <{}> -> {resolved}", text(&entry["name"]))?;
					match entry["entry"].as_str() {
						Some(from) => write!(out, " (entry {from})")?,
						None => write!(out, " (built in)")?,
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
				None => writeln!(
					out,
					"  <{}> not found: {}",
					text(&entry["name"]),
					text(&entry["error"])
				)?,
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
			writeln!(
				out,
				"  builtins.{} = {}",
				text(&entry["name"]),
				text(&entry["resolved"])
			)?;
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
				entry["resolved"].as_str().unwrap_or("unknown")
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
			let ops: Vec<&str> = entry["ops"]
				.as_array()
				.into_iter()
				.flatten()
				.filter_map(Value::as_str)
				.collect();
			let missing = if entry["found"] == true {
				""
			} else {
				", not found"
			};
			writeln!(
				out,
				"  {} ({}{missing})",
				text(&entry["name"]),
				ops.join(", ")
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
	let hidden: Vec<&str> = report["hidden"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(Value::as_str)
		.collect();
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
		for (name, value) in settings {
			if let Some(value) = value.as_str() {
				writeln!(out, "  {name} = {value}")?;
			}
		}
	}
	writeln!(
		out,
		"\nnot traced: what builders and import-from-derivation builds read, and settings read outside the evaluator"
	)?;
	trial::print(&String::from_utf8_lossy(&out))
}

/// What one use is compared by: `Ok(value)`, or why it cannot be.
fn comparable(entry: &Value, keys_match: bool) -> Result<String, String> {
	let text = |key: &str| entry[key].as_str().map(str::to_owned);
	match entry["kind"].as_str().unwrap_or("") {
		"lookup" => {
			// What a directory outside the store says about itself need not hold.
			match (text("resolved"), text("store")) {
				(Some(_), Some(path)) => Ok(match entry["nixpkgs"]["revision"].as_str() {
					Some(revision) => format!("Nixpkgs revision {revision}"),
					None => path,
				}),
				(Some(resolved), None) => Err(format!(
					"it resolved to {resolved}, outside the store, whose contents were not recorded"
				)),
				(None, _) => Ok(format!("not found: {}", text("error").unwrap_or_default())),
			}
		}
		"env" => {
			if entry["set"] != true {
				return Ok("unset".into());
			}
			if let Some(value) = text("value") {
				return Ok(format!("set to {value:?}"));
			}
			match text("digest") {
				Some(digest) if keys_match => Ok(digest),
				Some(_) => Err("set on both; the reports used different keys".into()),
				None => {
					Err("set on both; values were not recorded (use --key-file on both)".into())
				}
			}
		}
		"builtin" if entry["name"] == "currentTime" => {
			Err("builtins.currentTime differs on every run".into())
		}
		"file" => {
			let did = |op: &str| {
				entry["ops"]
					.as_array()
					.is_some_and(|ops| ops.contains(&json!(op)))
			};
			match text("digest") {
				_ if entry["found"] != true => Ok("not found".into()),
				_ if did("readDir") || did("copy") => {
					Err("directory listings and copied files are not recorded".into())
				}
				Some(digest) if keys_match => Ok(digest),
				Some(_) => Err("the reports used different keys".into()),
				None if did("read") => Err("contents not recorded (use --key-file on both)".into()),
				None => Ok("exists".into()),
			}
		}
		_ => text("resolved").ok_or_else(|| "what it resolved to is not known".into()),
	}
}

pub(super) fn compare(args: Arguments) -> Result<ExitCode, Failure> {
	let [a, b] = args.parsed.operands.as_slice() else {
		return Err(Failure::Usage(
			"give two reports of `noxi inputs ambient --json`".into(),
		));
	};
	let read = |path: &str| -> Result<Value, Failure> {
		let text = fs::read_to_string(path)
			.map_err(|e| Failure::Error(format!("reading '{path}': {e}")))?;
		let value: Value = serde_json::from_str(&text)
			.map_err(|e| Failure::Error(format!("'{path}' is not a JSON report: {e}")))?;
		if value["version"] != VERSION || !value["uses"].is_array() {
			return Err(Failure::Error(format!(
				"'{path}' is not a report of `noxi inputs ambient --json` (version {VERSION})"
			)));
		}
		Ok(value)
	};
	let (left, right) = (read(a)?, read(b)?);
	let keys_match = !left["key"].is_null() && left["key"] == right["key"];
	let index = |report: &Value| -> BTreeMap<(String, String), Value> {
		report["uses"]
			.as_array()
			.into_iter()
			.flatten()
			.map(|entry| {
				(
					(
						entry["kind"].as_str().unwrap_or("").to_owned(),
						entry["name"].as_str().unwrap_or("").to_owned(),
					),
					entry.clone(),
				)
			})
			.collect()
	};
	let (uses_a, uses_b) = (index(&left), index(&right));
	let mut findings = Vec::new();
	let mut notes = Vec::new();
	if left["command"] != right["command"] {
		notes.push(format!(
			"the reports are of different commands ({} and {}), so their inputs need not agree",
			left["command"], right["command"]
		));
	}
	let mut partial = false;
	for (path, report) in [(a, &left), (b, &right)] {
		if report["succeeded"] != true {
			partial = true;
			notes.push(format!(
				"the command of {path} failed, so its report covers only part of the evaluation"
			));
		}
	}
	if !left["key"].is_null() && !right["key"].is_null() && !keys_match {
		notes
			.push("the reports were made with different keys, so no digest can be compared".into());
	}
	let names: BTreeSet<&(String, String)> = uses_a.keys().chain(uses_b.keys()).collect();
	for name in names {
		let (kind, what) = name;
		let finding = match (uses_a.get(name), uses_b.get(name)) {
			(Some(x), Some(y)) => match (comparable(x, keys_match), comparable(y, keys_match)) {
				(Ok(x), Ok(y)) if x == y => continue,
				(Ok(x), Ok(y)) => {
					json!({"kind": kind, "name": what, "result": "differs", "a": x, "b": y})
				}
				(Err(why), _) | (_, Err(why)) => {
					json!({"kind": kind, "name": what, "result": "not comparable", "reason": why})
				}
			},
			(Some(x), None) => {
				json!({"kind": kind, "name": what, "result": "only in a", "a": comparable(x, keys_match).unwrap_or_else(|why| why)})
			}
			(None, Some(y)) => {
				json!({"kind": kind, "name": what, "result": "only in b", "b": comparable(y, keys_match).unwrap_or_else(|why| why)})
			}
			(None, None) => unreachable!(),
		};
		findings.push(finding);
	}
	for setting in SETTINGS {
		let (x, y) = (&left["settings"][setting], &right["settings"][setting]);
		if x != y {
			findings.push(
				json!({"kind": "setting", "name": setting, "result": "differs", "a": x, "b": y}),
			);
		}
	}
	let differ = findings
		.iter()
		.any(|finding| finding["result"] != "not comparable");
	if args.has("json") {
		print_json(
			&args.parsed,
			&json!({"a": a, "b": b, "differ": differ, "findings": findings, "notes": notes}),
		)?;
	} else {
		let mut out: Vec<u8> = Vec::new();
		for note in &notes {
			writeln!(out, "note: {note}")?;
		}
		let shown = |value: &Value| match value {
			Value::String(text) => text.clone(),
			Value::Null => "unset".into(),
			other => other.to_string(),
		};
		for finding in &findings {
			let label = format!(
				"{} {}",
				finding["kind"].as_str().unwrap_or(""),
				finding["name"].as_str().unwrap_or("")
			);
			match finding["result"].as_str().unwrap_or("") {
				"differs" => writeln!(
					out,
					"differs        {label}\n  a: {}\n  b: {}",
					shown(&finding["a"]),
					shown(&finding["b"])
				)?,
				"only in a" => writeln!(out, "only in a      {label}: {}", shown(&finding["a"]))?,
				"only in b" => writeln!(out, "only in b      {label}: {}", shown(&finding["b"]))?,
				_ => writeln!(out, "not comparable {label}: {}", shown(&finding["reason"]))?,
			}
		}
		if findings.is_empty() {
			writeln!(out, "no differences in the ambient inputs that were used")?;
		} else {
			let count = |result: &str| findings.iter().filter(|f| f["result"] == result).count();
			writeln!(
				out,
				"{} differ, {} only in a, {} only in b, {} not comparable",
				plural(count("differs"), "input", "inputs"),
				count("only in a"),
				count("only in b"),
				count("not comparable")
			)?;
		}
		trial::print(&String::from_utf8_lossy(&out))?;
	}
	Ok(if differ {
		ExitCode::FAILURE
	} else if findings.is_empty() && !partial {
		ExitCode::SUCCESS
	} else {
		ExitCode::from(2)
	})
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
	fn credentials_and_values_are_taken_out_of_text() {
		assert_eq!(
			clean("a=https://me:pw@h/x b=git+ssh://git@h/y https://h/p@q"),
			"a=https://h/x b=git+ssh://h/y https://h/p@q"
		);
		let mut value = json!(["/srv/hunter2/x", "hunter"]);
		redact(&mut value, &[("PW".into(), "hunter2".into())]);
		assert_eq!(value, json!(["/srv/<value of $PW>/x", "hunter"]));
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
}
