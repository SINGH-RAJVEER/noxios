//! Shell completion of flags, flag values and installables, as CppNix
//! 2.35.2's `Args::processFlag`, its `--option` completer and
//! `SourceExprCommand::completeInstallable` produce it.

use std::collections::BTreeMap;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::PathBuf;

use bstr::ByteSlice;
use nix_compat::nixcpp::settings::{SettingInfo, Settings};
use noxi_eval::Value;

use super::args::{self, Flag, Level};
use super::table::GLOBAL_FLAGS;
use super::{Parsed, expression, flakes};
use crate::instantiate::{self, nix_string_literal};

/// A completion with its description.
pub type Candidate = (String, String);

/// The flags `prefix` (starting with `-`) completes to: `--` and the short
/// flags for `-`, and for `--NAME` the long flags of `nix` and of the
/// selected commands outside the hidden categories.
pub fn flags<H>(levels: &[Level<H>], settings: &Settings, prefix: &str) -> Vec<Candidate> {
	let all = || {
		GLOBAL_FLAGS
			.iter()
			.chain(levels.iter().flat_map(|level| level.command.flags))
	};
	let mut candidates = Vec::new();
	if let Some(name) = prefix.strip_prefix("--") {
		candidates.extend(
			all()
				.filter(|flag| !flag.hidden && flag.name.starts_with(name))
				.map(|flag| (format!("--{}", flag.name), flag.summary.to_owned())),
		);
	} else if prefix == "-" {
		let features = settings.experimental_features();
		candidates.push(("--".to_owned(), String::new()));
		candidates.extend(all().filter_map(|flag: &Flag| {
			let short = flag.short?;
			flag.feature
				.is_none_or(|feature| features.contains(feature))
				.then(|| (format!("-{short}"), flag.summary.to_owned()))
		}));
	}
	candidates
}

/// Flags whose values complete as any path (`completePath`).
const PATH_FLAGS: &[&str] = &[
	"arg-from-file",
	"file",
	"key-file",
	"out-link",
	"output-lock-file",
	"profile",
	"reference-lock-file",
];

/// Flags whose values complete as flake references (`completeFlakeRef`).
const FLAKE_REF_FLAGS: &[&str] = &[
	"bundler",
	"flake",
	"inputs-from",
	"override-flake",
	"template",
];

/// The completions of the value at `prefix` when it is one of the values
/// of a flag in `before`: the setting names for the first value of
/// `--option`, paths or flake references for the flags with those
/// completers, and none for other flags. `None` when no flag takes it;
/// otherwise also the number of values the flag still needs after `prefix`.
pub fn flag_value(
	program: &mut super::Program,
	before: &[String],
	prefix: &str,
) -> Option<(&'static str, Vec<Candidate>, usize)> {
	for taken in 1..=before.len() {
		let arg = &before[before.len() - taken];
		if !arg.starts_with('-') || arg == "--" {
			continue;
		}
		let levels = args::parse_prefix(program, before[..before.len() - taken].to_vec())
			.map(|parsed| parsed.levels)
			.unwrap_or_default();
		let (flag, level) = args::lookup_flag(&levels, arg)?;
		let arity = flag.arity?;
		if arity < taken {
			return None;
		}
		let missing = arity - taken;
		let command = level.map_or("", |level| levels[level].command.path);
		let settings = &program.settings;
		let (kind, candidates) = match flag.name {
			"option" if taken == 1 => {
				let features = settings.experimental_features();
				let names = SettingInfo::all()
					.iter()
					.filter(|info| {
						info.name.starts_with(prefix)
							&& info
								.experimental_feature
								.is_none_or(|feature| features.contains(feature))
					})
					.map(|info| {
						(
							info.name.to_owned(),
							format!("Set the `{}` setting", info.name),
						)
					})
					.collect();
				("normal", names)
			}
			"override-input" if taken == 2 => flake_refs(settings, prefix),
			// `upgrade-nix` and `flake new` declare these flags without a completer.
			"profile" if command == "upgrade-nix" => ("normal", Vec::new()),
			"template" if command == "flake new" => ("normal", Vec::new()),
			name if PATH_FLAGS.contains(&name) => ("filenames", paths(prefix, false)),
			name if FLAKE_REF_FLAGS.contains(&name) => flake_refs(settings, prefix),
			_ => ("normal", Vec::new()),
		};
		return Some((kind, candidates, missing));
	}
	None
}

/// Whether the command line, completed word included, fails to parse, as
/// when it leaves a required positional argument unfilled. CppNix then
/// reports no completions for flag values and positional arguments.
pub fn rejects_line(settings: &Settings, args: Vec<String>) -> bool {
	let _quiet = Quiet::new();
	let mut program = super::Program {
		settings: settings.clone(),
		command_path: "",
		flags: BTreeMap::new(),
	};
	args::parse(&mut program, args).is_err()
}

/// `completeInstallable`: attributes of the `--file` expression, or of the
/// flake named before a `#`, and otherwise the directories a flake
/// reference may name. Registry entries are not offered.
pub fn installable(parsed: Option<Parsed>, prefix: &str) -> (&'static str, Vec<Candidate>) {
	let Some(parsed) = parsed else {
		return ("normal", Vec::new());
	};
	if parsed.has("file") {
		return ("attrs", file_attrs(&parsed, prefix).unwrap_or_default());
	}
	if prefix.contains('#') {
		return ("attrs", flake_attrs(&parsed, prefix).unwrap_or_default());
	}
	flake_refs(&parsed.settings, prefix)
}

/// `completeFlakeRef`: `.` for an empty word and the directories starting
/// with it, when flakes are enabled. Registry entries are not offered,
/// since the global registry is fetched from the network.
fn flake_refs(settings: &Settings, prefix: &str) -> (&'static str, Vec<Candidate>) {
	if !settings.experimental_features().contains("flakes") {
		return ("normal", Vec::new());
	}
	let mut candidates = paths(prefix, true);
	if prefix.is_empty() {
		candidates.push((".".to_owned(), String::new()));
	}
	("filenames", candidates)
}

/// `Args::completePath` and, with `directories`, `Args::completeDir`: the
/// paths starting with `prefix`, as `glob` finds them, leaving out hidden
/// names unless the word asks for them.
fn paths(prefix: &str, directories: bool) -> Vec<Candidate> {
	let (parent, name) = prefix.rsplit_once('/').unwrap_or(("", prefix));
	let directory = if parent.is_empty() {
		if prefix.starts_with('/') { "/" } else { "." }
	} else {
		parent
	};
	let mut candidates = Vec::new();
	if let Ok(entries) = std::fs::read_dir(directory) {
		for entry in entries.flatten() {
			let name_on_disk = entry.file_name();
			if let Some(text) = name_on_disk.to_str()
				&& text.starts_with(name)
				&& (!text.starts_with('.') || name.starts_with('.'))
				&& (!directories || entry.path().is_dir())
			{
				let stem = &prefix[..prefix.len() - name.len()];
				candidates.push((format!("{stem}{text}"), String::new()));
			}
		}
	}
	candidates
}

/// The `--file` branch: the prefix up to its last `.` selects a value along
/// the attribute path, which is auto-called, and its attributes starting
/// with the rest are offered.
fn file_attrs(parsed: &Parsed, prefix: &str) -> Option<Vec<Candidate>> {
	let (path, word) = match prefix.rfind('.') {
		Some(dot) => (&prefix[..dot], &prefix[dot + 1..]),
		None => ("", prefix),
	};
	let mut options = expression::options(&selection(parsed, path), true).ok()?;
	let input = options.inputs.pop()?;
	options.inputs = vec![format!(
		"let v = __noxi_autoCall ({input}\n); in if builtins.isAttrs v then builtins.attrNames v else []"
	)];
	let names = strings(&evaluate(&options)?)?;
	Some(
		names
			.iter()
			.filter(|name| name.starts_with(word))
			.map(|name| {
				let completion = if path.is_empty() {
					name.clone()
				} else {
					format!("{path}.{name}")
				};
				(completion, String::new())
			})
			.collect(),
	)
}

/// `completeFlakeRefWithFragment`: the fragment is completed below each of
/// the command's attribute path prefixes and the root of the flake's
/// outputs, and an empty fragment also offers the bare reference when a
/// default attribute exists. Any error leaves no completions.
fn flake_attrs(parsed: &Parsed, prefix: &str) -> Option<Vec<Candidate>> {
	let (reference, fragment) = prefix.split_once('#')?;
	let (fragment, root) = match fragment.strip_prefix('.') {
		Some(rest) => (rest, "."),
		None => (fragment, ""),
	};
	let system = parsed.settings.get("system").unwrap_or("x86_64-linux");
	let (defaults, mut prefixes) = expression::flake_attr_defaults(parsed.command, system);
	if root == "." {
		prefixes.clear();
	}
	prefixes.push(String::new());
	struct Query {
		skip: usize,
		parent: Vec<String>,
		last: String,
	}
	let mut queries = Vec::new();
	for attr_prefix in &prefixes {
		let full = format!("{attr_prefix}{fragment}");
		let mut parent = instantiate::parse_attr_path(&full).ok()?;
		let last = if !parent.is_empty() && !full.ends_with('.') {
			parent.pop()?
		} else {
			String::new()
		};
		queries.push(Query {
			skip: instantiate::parse_attr_path(attr_prefix).ok()?.len(),
			parent,
			last,
		});
	}
	let defaults: Vec<Vec<String>> = if fragment.is_empty() {
		defaults
			.iter()
			.map(|path| instantiate::parse_attr_path(path))
			.collect::<Result<_, _>>()
			.ok()?
	} else {
		Vec::new()
	};
	let list = |paths: &mut dyn Iterator<Item = &Vec<String>>| {
		paths
			.map(|path| {
				let words: Vec<String> = path.iter().map(|word| nix_string_literal(word)).collect();
				format!("[ {} ]", words.join(" "))
			})
			.collect::<Vec<_>>()
			.join(" ")
	};
	let expanded = reference
		.strip_prefix("~/")
		.and_then(|rest| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(rest)))
		.map_or_else(
			|| reference.to_owned(),
			|path| path.to_string_lossy().into_owned(),
		);
	let mut options = expression::options(&selection(parsed, ""), true).ok()?;
	options.fragments.clear();
	options.flake = Some(flakes::Request {
		registry_overrides: Vec::new(),
		..flakes::request(parsed, "outputs").ok()?
	});
	// `AttrCursor::findAlongAttrPath` skips a missing attribute or a value
	// that is not an attribute set; `getAttrs` fails on the latter.
	options.inputs = vec![format!(
		"let root = (__noxi_flake {}).outputs; \
		 find = v: path: if path == [] then [ v ] \
		 else if builtins.isAttrs v && builtins.hasAttr (builtins.head path) v \
		 then find (builtins.getAttr (builtins.head path) v) (builtins.tail path) else []; \
		 in map (path: map builtins.attrNames (find root path)) [ {} ] \
		 ++ map (path: if find root path == [] then [] else [ [] ]) [ {} ]",
		nix_string_literal(&expanded),
		list(&mut queries.iter().map(|query| &query.parent)),
		list(&mut defaults.iter()),
	)];
	let found = nested_names(&options)?;
	let (found, defaults) = found.split_at(queries.len());
	let mut candidates = Vec::new();
	for (query, names) in queries.iter().zip(found) {
		for name in names.iter().flatten() {
			if !name.starts_with(&query.last) {
				continue;
			}
			let path: Vec<&str> = query
				.parent
				.iter()
				.map(String::as_str)
				.chain([name.as_str()])
				.skip(query.skip)
				.collect();
			candidates.push((
				format!("{reference}#{root}{}", path.join(".")),
				String::new(),
			));
		}
	}
	if defaults.iter().any(|found| !found.is_empty()) {
		candidates.push((format!("{reference}#{root}"), String::new()));
	}
	Some(candidates)
}

/// The command's options with `operand` as its only installable and none
/// of the flags that change what is printed.
fn selection(parsed: &Parsed, operand: &str) -> Parsed {
	let mut flags: BTreeMap<String, Vec<Vec<String>>> = parsed.flags.clone();
	for name in ["apply", "raw", "json", "write-to"] {
		flags.remove(name);
	}
	Parsed {
		command: parsed.command,
		settings: parsed.settings.clone(),
		flags,
		sequence: parsed.sequence.clone(),
		operands: if operand.is_empty() {
			Vec::new()
		} else {
			vec![operand.to_owned()]
		},
		command_base: parsed.command_base.clone(),
	}
}

/// Evaluate to a list of lists of lists of strings.
fn nested_names(options: &instantiate::Options) -> Option<Vec<Vec<Vec<String>>>> {
	list(&evaluate(options)?)?
		.iter()
		.map(|inner| list(inner)?.iter().map(strings).collect())
		.collect()
}

/// The items of a list, which strict evaluation leaves in forced thunks.
fn list(value: &Value) -> Option<Vec<Value>> {
	match value {
		Value::Thunk(thunk) => list(&thunk.value()),
		Value::List(items) => Some(items.iter().cloned().collect()),
		_ => None,
	}
}

fn strings(value: &Value) -> Option<Vec<String>> {
	list(value)?
		.iter()
		.map(|item| Some(item.to_str().ok()?.to_str_lossy().into_owned()))
		.collect()
}

/// Evaluate the completion expression. CppNix catches the errors of
/// completion, so nothing the evaluation reports reaches standard error.
fn evaluate(options: &instantiate::Options) -> Option<Value> {
	let cwd = std::env::current_dir().ok()?;
	let _quiet = Quiet::new();
	instantiate::evaluate(options, &cwd)
		.ok()?
		.results
		.into_iter()
		.next()
}

/// Standard error points at `/dev/null` while this lives.
struct Quiet(Option<OwnedFd>);

impl Quiet {
	fn new() -> Quiet {
		let saved = std::io::stderr().as_fd().try_clone_to_owned().ok();
		if saved.is_some()
			&& let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null")
		{
			// SAFETY: both descriptors are open for the duration of the call.
			unsafe { libc::dup2(null.as_raw_fd(), libc::STDERR_FILENO) };
		}
		Quiet(saved)
	}
}

impl Drop for Quiet {
	fn drop(&mut self) {
		if let Some(saved) = &self.0 {
			// SAFETY: `saved` is an open duplicate of the original stderr.
			unsafe { libc::dup2(saved.as_raw_fd(), libc::STDERR_FILENO) };
		}
	}
}
