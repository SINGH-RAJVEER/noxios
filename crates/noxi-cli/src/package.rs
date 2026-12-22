//! `noxi package`: package questions answered from the nixpkgs a flake locks.
//!
//! `noxi search` keeps the behavior of `nix search`, which answers from
//! whatever reference it is given. This command takes the reference from
//! `flake.lock` instead, and says which revision and platform it used.
//!
//! The first search of a locked revision and platform evaluates every package
//! once and keeps the result; later searches of it read that catalog.

mod init;

use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use noxi_commands::search_pattern::{compile, hilite};
use regex::bytes::Regex;
use serde_json::{Map, Value};

use noxi_flakeref::flake_ref::FlakeRef;
use noxi_flakeref::input::FetchSettings;
use noxi_flakeref::lockfile::{LockFile, parse_input_attr_path, print_input_attr_path};

const USAGE: &str = "usage: noxi package search [--flake DIR] [--input NAME] [--system SYSTEM] [--json] [--refresh] [--exclude REGEX]... REGEX...";

/// How many package lists are kept, the most recently used ones.
const KEPT_CATALOGS: usize = 8;

#[derive(Default)]
struct Search {
	flake: Option<PathBuf>,
	input: Option<String>,
	system: Option<String>,
	json: bool,
	/// Evaluate the packages again, also when their list is cached.
	refresh: bool,
	help: bool,
	excludes: Vec<String>,
	patterns: Vec<String>,
}

pub fn main(args: Vec<String>) -> ExitCode {
	match args.split_first() {
		Some((command, rest)) if command == "init" => init::main(rest),
		Some((command, rest)) if command == "search" => match parse(rest) {
			Ok(search) if search.help => {
				println!("{USAGE}");
				ExitCode::SUCCESS
			}
			// Exit code 1, as `nix search` without a regular expression.
			Ok(search) if search.patterns.is_empty() => {
				eprintln!("error: name what to search for; '^' matches every package\n{USAGE}");
				ExitCode::FAILURE
			}
			Ok(search) => run(search),
			Err(message) => {
				eprintln!("error: {message}\n{USAGE}");
				ExitCode::from(2)
			}
		},
		Some((flag, _)) if flag == "--help" || flag == "-h" => {
			println!("{USAGE}");
			println!("{}", init::USAGE);
			ExitCode::SUCCESS
		}
		_ => {
			eprintln!("{USAGE}");
			ExitCode::from(2)
		}
	}
}

fn parse(args: &[String]) -> Result<Search, String> {
	let mut search = Search::default();
	let mut args = args.iter();
	while let Some(arg) = args.next() {
		let mut value = || {
			args.next()
				.cloned()
				.ok_or_else(|| format!("'{arg}' needs a value"))
		};
		match arg.as_str() {
			"--flake" => search.flake = Some(value()?.into()),
			"--input" => search.input = Some(value()?),
			"--system" => search.system = Some(value()?),
			"--json" => search.json = true,
			"--refresh" => search.refresh = true,
			"--help" | "-h" => search.help = true,
			"--exclude" | "-e" => search.excludes.push(value()?),
			"--" => search.patterns.extend(args.by_ref().cloned()),
			flag if flag.starts_with('-') => return Err(format!("unrecognised flag '{flag}'")),
			_ => search.patterns.push(arg.clone()),
		}
	}
	Ok(search)
}

fn all(patterns: &[String]) -> Result<Vec<Regex>, String> {
	patterns.iter().map(|pattern| compile(pattern)).collect()
}

fn run(search: Search) -> ExitCode {
	let input = search.input.as_deref().unwrap_or("nixpkgs");
	let locked = lock_file(search.flake.as_deref())
		.and_then(|path| locked_input(&path, input).map(|locked| (path, locked)));
	let (path, locked) = match locked {
		Ok(found) => found,
		Err(message) => {
			eprintln!("error: {message}");
			return ExitCode::FAILURE;
		}
	};
	let system = search.system.unwrap_or_else(host_system);
	let source = format!(
		"{} for {system}, locked by input '{input}' of {}",
		describe(&locked),
		path.display()
	);
	let (patterns, excludes) = match (all(&search.patterns), all(&search.excludes)) {
		(Ok(patterns), Ok(excludes)) => (patterns, excludes),
		(Err(error), _) | (_, Err(error)) => {
			eprintln!("error: {error}");
			return ExitCode::FAILURE;
		}
	};
	eprintln!("Searching {source}.");
	let packages = match catalog(&locked, &system, search.refresh) {
		Ok(packages) => packages,
		Err(message) => {
			eprintln!("error: {message}");
			return ExitCode::FAILURE;
		}
	};
	let found = print_matches(&packages, &patterns, &excludes, search.json);
	// Progress output can scroll the first line away.
	eprintln!("Searched {source}.");
	if found == 0 && !search.json {
		eprintln!("error: no results for the given search term(s)!");
		return ExitCode::FAILURE;
	}
	ExitCode::SUCCESS
}

/// Every package of `locked` for `system`, as `nix search --json` reports
/// them, from the cache when this revision was searched before.
fn catalog(locked: &FlakeRef, system: &str, refresh: bool) -> Result<Map<String, Value>, String> {
	let reference = locked.to_string();
	// Only a reference with a revision or hash names fixed contents.
	let immutable = reference.contains("rev=")
		|| reference.contains("narHash=")
		|| matches!(locked.input.get_rev(), Ok(Some(_)));
	let file = cache_dir().map(|dir| {
		dir.join(format!(
			"{:016x}.json",
			fnv(&format!("{reference}\n{system}"))
		))
	});
	if immutable
		&& !refresh
		&& let Some(file) = &file
		&& let Ok(bytes) = std::fs::read(file)
		&& let Ok(cached) = serde_json::from_slice::<Value>(&bytes)
		&& cached["reference"] == reference.as_str()
		&& cached["system"] == system
		&& let Some(packages) = cached["packages"].as_object()
	{
		// Its age decides which lists are removed.
		let _ = std::fs::File::options()
			.append(true)
			.open(file)
			.and_then(|file| file.set_modified(std::time::SystemTime::now()));
		return Ok(packages.clone());
	}
	if !immutable {
		check_unchanged(locked, &reference)?;
	}
	// Asked before the search, so a change made during it is not kept.
	let keep = immutable && locks_its_inputs(&reference);
	let output = noxi()?
		.args([
			"search",
			"--system",
			system,
			// A path input without a lock of its own must not get one.
			"--no-write-lock-file",
			"--json",
			"--no-pretty",
		])
		.arg(&reference)
		.arg("^")
		.stderr(Stdio::inherit())
		.output()
		.map_err(|error| format!("starting the search: {error}"))?;
	if !output.status.success() {
		return Err(format!("evaluating the packages of {reference} failed"));
	}
	let packages: Map<String, Value> = serde_json::from_slice(&output.stdout)
		.map_err(|error| format!("reading the packages of {reference}: {error}"))?;
	if keep && let Some(file) = &file {
		let cached =
			serde_json::json!({ "reference": reference, "system": system, "packages": packages });
		// The cache only saves time, so failing to write it is no error.
		if let Some(dir) = file.parent()
			&& std::fs::create_dir_all(dir).is_ok()
		{
			let partial = file.with_extension(format!("{}.partial", std::process::id()));
			if std::fs::write(&partial, cached.to_string()).is_ok() {
				let _ = std::fs::rename(&partial, file);
			}
			remove_old_catalogs(dir);
		}
	}
	Ok(packages)
}

fn noxi() -> Result<Command, String> {
	let program = std::env::current_exe().map_err(|error| format!("locating noxi: {error}"))?;
	let mut command = Command::new(program);
	command.args(["--extra-experimental-features", "nix-command flakes"]);
	Ok(command)
}

fn metadata(reference: &str, lock: &str) -> Result<Value, String> {
	let output = noxi()?
		.args(["flake", "metadata", "--json", lock, reference])
		.output()
		.map_err(|error| format!("reading {reference}: {error}"))?;
	if !output.status.success() {
		return Err(format!(
			"reading {reference} failed: {}",
			String::from_utf8_lossy(&output.stderr).trim()
		));
	}
	serde_json::from_slice(&output.stdout).map_err(|error| format!("reading {reference}: {error}"))
}

/// Whether the packages of `reference` depend on it alone. Inputs that its
/// own `flake.lock` does not fix are looked up again by each evaluation.
fn locks_its_inputs(reference: &str) -> bool {
	// A lock that needs changes is an error with this flag, except for one
	// that has inputs without a revision, such as a changed Git tree.
	let Ok(metadata) = metadata(reference, "--no-update-lock-file") else {
		return false;
	};
	metadata["locks"]["nodes"].as_object().is_some_and(|nodes| {
		nodes
			.values()
			.all(|node| node["locked"].get("dirtyRev").is_none())
	})
}

/// Fails when a reference without a revision, such as a Git tree with
/// uncommitted changes, no longer has the contents that were locked.
fn check_unchanged(locked: &FlakeRef, reference: &str) -> Result<(), String> {
	let Ok(Some(wanted)) = locked.input.get_nar_hash() else {
		return Ok(());
	};
	let metadata = metadata(reference, "--no-write-lock-file")?;
	let now = metadata["locked"]["narHash"].as_str().unwrap_or_default();
	if now == wanted.to_sri_string() {
		return Ok(());
	}
	Err(format!(
		"{reference} changed since it was locked: the lock has {}, and it is now {}; run `noxi flake update` to lock what it holds now",
		wanted.to_sri_string(),
		if now.is_empty() { "unknown" } else { now }
	))
}

fn remove_old_catalogs(dir: &Path) {
	let Ok(entries) = std::fs::read_dir(dir) else {
		return;
	};
	let mut catalogs: Vec<_> = entries
		.flatten()
		.map(|entry| entry.path())
		.filter(|path| {
			path.extension()
				.is_some_and(|extension| extension == "json")
		})
		.filter_map(|path| Some((path.metadata().ok()?.modified().ok()?, path)))
		.collect();
	catalogs.sort();
	let extra = catalogs.len().saturating_sub(KEPT_CATALOGS);
	for (_, path) in &catalogs[..extra] {
		let _ = std::fs::remove_file(path);
	}
}

fn cache_dir() -> Option<PathBuf> {
	std::env::var_os("XDG_CACHE_HOME")
		.filter(|dir| !dir.is_empty())
		.map(PathBuf::from)
		.or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
		.map(|dir| dir.join("noxi/package-search"))
}

/// FNV-1a, enough to name a cache file whose contents are checked.
fn fnv(text: &str) -> u64 {
	text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
		(hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
	})
}

/// Prints the packages that match as `nix search` does, and counts them.
/// Every pattern must match the attribute path, name, or description, and
/// no exclusion may match any of them.
fn print_matches(
	packages: &Map<String, Value>,
	patterns: &[Regex],
	excludes: &[Regex],
	json: bool,
) -> usize {
	let field = |package: &Value, key: &str| package[key].as_str().unwrap_or_default().to_owned();
	// `nix search` walks the attribute tree, so `a.b` comes before `a-b`.
	let mut paths: Vec<&String> = packages.keys().collect();
	paths.sort_by(|left, right| left.split('.').cmp(right.split('.')));
	let mut matched = Map::new();
	let mut count = 0;
	for path in paths {
		let package = &packages[path.as_str()];
		let (name, version, description) = (
			field(package, "pname"),
			field(package, "version"),
			field(package, "description"),
		);
		let targets = [path.as_str(), name.as_str(), description.as_str()];
		if excludes.iter().any(|regex| {
			targets
				.iter()
				.any(|target| regex.is_match(target.as_bytes()))
		}) {
			continue;
		}
		if !patterns.iter().all(|regex| {
			targets
				.iter()
				.any(|target| regex.is_match(target.as_bytes()))
		}) {
			continue;
		}
		count += 1;
		if json {
			matched.insert(path.clone(), package.clone());
			continue;
		}
		let spans = |text: &str| -> Vec<(usize, usize)> {
			patterns
				.iter()
				.flat_map(|regex| {
					regex
						.find_iter(text.as_bytes())
						.map(|found| (found.start(), found.end()))
				})
				.collect()
		};
		if count > 1 {
			println!();
		}
		let version = if version.is_empty() {
			String::new()
		} else {
			format!(" ({version})")
		};
		let mut out = b"* \x1b[0;1m".to_vec();
		out.extend(hilite(path, spans(path), "\x1b[32;1m", "\x1b[0;1m"));
		out.extend(format!("\x1b[0m{version}\n").bytes());
		if !description.is_empty() {
			out.extend(b"  ");
			out.extend(hilite(
				&description,
				spans(&description),
				"\x1b[32;1m",
				"\x1b[0m",
			));
			out.push(b'\n');
		}
		let _ = std::io::stdout().write_all(&out);
	}
	if json {
		let json = Value::Object(matched);
		if std::io::stdout().is_terminal() {
			println!(
				"{}",
				serde_json::to_string_pretty(&json).unwrap_or_default()
			);
		} else {
			println!("{json}");
		}
	}
	count
}

/// The `flake.lock` of `flake`, or of the nearest directory above that has
/// one.
pub(crate) fn lock_file(flake: Option<&Path>) -> Result<PathBuf, String> {
	if let Some(flake) = flake {
		let path = flake.join("flake.lock");
		return if path.is_file() {
			Ok(path)
		} else {
			Err(format!(
				"{} does not exist; run `noxi flake lock` there",
				path.display()
			))
		};
	}
	let current = std::env::current_dir().map_err(|error| format!("current directory: {error}"))?;
	current
		.ancestors()
		.map(|directory| directory.join("flake.lock"))
		.find(|path| path.is_file())
		.ok_or_else(|| {
			format!(
				"no flake.lock in {} or above it; name a flake with --flake",
				current.display()
			)
		})
}

pub(crate) fn locked_input(path: &Path, input: &str) -> Result<FlakeRef, String> {
	let contents = std::fs::read_to_string(path)
		.map_err(|error| format!("reading {}: {error}", path.display()))?;
	// Reading a lock is what this command is for, so it needs no feature flag.
	let settings = FetchSettings {
		flakes: true,
		..FetchSettings::default()
	};
	let lock = LockFile::parse(&settings, &contents, &path.display().to_string())
		.map_err(|error| error.to_string())?;
	let wanted = parse_input_attr_path(input).map_err(|error| error.to_string())?;
	let node = lock
		.find_input(&wanted)
		.map_err(|error| error.to_string())?
		.ok_or_else(|| {
			let mut inputs: Vec<String> = lock
				.get_all_inputs()
				.keys()
				.filter(|path| path.len() == 1)
				.map(|path| print_input_attr_path(path))
				.collect();
			inputs.sort();
			format!(
				"{} locks no input '{input}' (it has: {}); choose one with --input",
				path.display(),
				inputs.join(", ")
			)
		})?;
	lock.nodes[node]
		.locked
		.as_ref()
		.map(|node| node.locked_ref.clone())
		.ok_or_else(|| format!("input '{input}' is this flake itself"))
}

pub(crate) fn describe(locked: &FlakeRef) -> String {
	match locked.input.get_rev() {
		Ok(Some(revision)) => format!("revision {}", noxi_flakeref::input::git_rev(&revision)),
		_ => format!("{locked}, which records no revision,"),
	}
}

pub(crate) fn host_system() -> String {
	let os = match std::env::consts::OS {
		"macos" => "darwin",
		other => other,
	};
	format!("{}-{os}", std::env::consts::ARCH)
}
