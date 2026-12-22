//! `noxi locate`: which package and output of the locked nixpkgs hold a file.
//!
//! `noxi settings provides` answers for executables from the index nixpkgs
//! publishes. This answers for any file, from an index built here out of
//! binary cache listings, or from a nix-index database.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use noxi_locate::{IndexInfo, Package, Query};
use serde_json::Value;

use crate::package::{describe, host_system, lock_file, locked_input};

const USAGE: &str = "usage: noxi locate [--flake DIR] [--input NAME] [--system SYSTEM] [--db FILE] [--any-revision] [--regex] [--whole-name] [--at-root] [--type r|x|d|s]... [--json] PATTERN
       noxi locate --build [--flake DIR] [--input NAME] [--system SYSTEM] [--nixpkgs DIR] [--cache URL]... [--scope ATTR]... [--jobs N]";

const DEFAULT_CACHE: &str = "https://cache.nixos.org";
/// Sets `nix-env -qa` does not descend into but whose members Hydra builds.
const DEFAULT_SCOPES: [&str; 3] = ["haskellPackages", "rPackages", "texlive.pkgs"];

#[derive(Default)]
struct Options {
	build: bool,
	flake: Option<PathBuf>,
	input: Option<String>,
	system: Option<String>,
	nixpkgs: Option<PathBuf>,
	database: Option<PathBuf>,
	any_revision: bool,
	caches: Vec<String>,
	scopes: Option<Vec<String>>,
	jobs: Option<usize>,
	json: bool,
	query: Query,
}

pub fn main(args: Vec<String>) -> ExitCode {
	if args.iter().any(|arg| arg == "--help" || arg == "-h") {
		println!("{USAGE}");
		return ExitCode::SUCCESS;
	}
	let options = match parse(&args) {
		Ok(options) => options,
		Err(message) => {
			eprintln!("error: {message}\n{USAGE}");
			return ExitCode::from(2);
		}
	};
	let result = if options.build {
		build(&options)
	} else {
		search(&options)
	};
	match result {
		Ok(code) => code,
		Err(message) => {
			eprintln!("error: {message}");
			ExitCode::from(2)
		}
	}
}

fn parse(args: &[String]) -> Result<Options, String> {
	let mut options = Options::default();
	let mut patterns = Vec::new();
	let mut args = args.iter();
	while let Some(arg) = args.next() {
		let mut value = || {
			args.next()
				.cloned()
				.ok_or_else(|| format!("'{arg}' needs a value"))
		};
		match arg.as_str() {
			"--build" => options.build = true,
			"--flake" => options.flake = Some(value()?.into()),
			"--input" => options.input = Some(value()?),
			"--system" => options.system = Some(value()?),
			"--nixpkgs" => options.nixpkgs = Some(value()?.into()),
			"--db" => options.database = Some(value()?.into()),
			"--any-revision" => options.any_revision = true,
			"--cache" => options.caches.push(value()?),
			"--scope" => options.scopes.get_or_insert_default().push(value()?),
			"--jobs" => {
				let jobs = value()?;
				options.jobs = Some(
					jobs.parse()
						.ok()
						.filter(|jobs| *jobs > 0)
						.ok_or_else(|| format!("'{jobs}' is not a number of jobs"))?,
				);
			}
			"--regex" => options.query.regex = true,
			"--whole-name" => options.query.whole_name = true,
			"--at-root" => options.query.at_root = true,
			"--type" => {
				let kind = value()?;
				match kind.as_str() {
					"r" | "x" | "d" | "s" => options.query.types.extend(kind.chars()),
					_ => return Err(format!("unknown file type '{kind}'")),
				}
			}
			"--json" => options.json = true,
			"--" => patterns.extend(args.by_ref().cloned()),
			flag if flag.starts_with('-') => return Err(format!("unrecognised flag '{flag}'")),
			_ => patterns.push(arg.clone()),
		}
	}
	match (options.build, patterns.len()) {
		(true, 0) => {}
		(false, 1) => options.query.pattern = patterns.remove(0),
		(true, _) => return Err("--build takes no pattern".into()),
		(false, _) => return Err("give exactly one pattern".into()),
	}
	Ok(options)
}

/// The nixpkgs source a question is about.
struct Source {
	/// NAR hash, which is what identifies an index.
	hash: String,
	/// Where to read it from, or the reference that fetches it.
	location: Location,
	described: String,
}

enum Location {
	Directory(PathBuf),
	Locked(String),
}

fn noxi() -> Result<Command, String> {
	let program = std::env::current_exe().map_err(|error| format!("locating noxi: {error}"))?;
	let mut command = Command::new(program);
	command.args(["--extra-experimental-features", "nix-command flakes"]);
	Ok(command)
}

/// What a successful `command` prints; its messages pass through.
fn output_of(mut command: Command, what: &str) -> Result<Vec<u8>, String> {
	let output = command
		.stderr(Stdio::inherit())
		.output()
		.map_err(|error| format!("{what}: {error}"))?;
	if !output.status.success() {
		return Err(format!("{what} failed"));
	}
	Ok(output.stdout)
}

fn json_of(command: Command, what: &str) -> Result<Value, String> {
	serde_json::from_slice(&output_of(command, what)?).map_err(|error| format!("{what}: {error}"))
}

/// The locked input of a flake, or a directory named outright. Reading a lock
/// fetches nothing: the hash it records is the one an index is filed under.
fn source(options: &Options) -> Result<Source, String> {
	if let Some(directory) = &options.nixpkgs {
		let directory = directory
			.canonicalize()
			.map_err(|error| format!("{}: {error}", directory.display()))?;
		let mut command = noxi()?;
		command.args(["hash", "path"]).arg(&directory);
		let hash = output_of(command, "hashing nixpkgs")?;
		return Ok(Source {
			hash: String::from_utf8_lossy(&hash).trim().to_owned(),
			described: directory.display().to_string(),
			location: Location::Directory(directory),
		});
	}
	let input = options.input.as_deref().unwrap_or("nixpkgs");
	let path = lock_file(options.flake.as_deref())?;
	let locked = locked_input(&path, input)?;
	let described = format!(
		"{}, locked by input '{input}' of {}",
		describe(&locked),
		path.display()
	);
	let hash = locked
		.input
		.get_nar_hash()
		.map_err(|error| error.to_string())?
		.ok_or_else(|| format!("input '{input}' of {} records no NAR hash", path.display()))?;
	Ok(Source {
		hash: hash.to_string(),
		location: Location::Locked(locked.to_string()),
		described,
	})
}

/// The source as files to evaluate, fetching a locked input that is missing.
fn directory_of(source: &Source) -> Result<PathBuf, String> {
	match &source.location {
		Location::Directory(directory) => Ok(directory.clone()),
		Location::Locked(reference) => {
			let mut command = noxi()?;
			command.args(["flake", "prefetch", "--json", reference]);
			json_of(command, "fetching nixpkgs")?["storePath"]
				.as_str()
				.map(PathBuf::from)
				.ok_or_else(|| "fetching nixpkgs reported no store path".into())
		}
	}
}

/// The outputs of every package of `nixpkgs`, and of the members of `scopes`.
fn packages(nixpkgs: &Path, system: &str, scopes: &[String]) -> Result<Vec<Package>, String> {
	let mut found = Vec::new();
	for scope in std::iter::once(None).chain(scopes.iter().map(Some)) {
		let program = std::env::current_exe().map_err(|error| format!("locating noxi: {error}"))?;
		let mut command = Command::new(program);
		command
			.args([NIX_ENV, "-qaP", "--out-path", "--json"])
			.args(["--arg", "config", "{ allowAliases = false; }"])
			.args(["--arg", "overlays", "[ ]"])
			.args(["--argstr", "system", system])
			.arg("--file")
			.arg(nixpkgs);
		if let Some(scope) = scope {
			command.args(["-A", scope]);
		}
		let what = scope.map_or("listing packages".into(), |scope| {
			format!("listing {scope}")
		});
		let listed = match json_of(command, &what) {
			Ok(listed) => listed,
			// Not every nixpkgs has every extra set.
			Err(message) if scope.is_some() => {
				eprintln!("warning: {message}; its members are not indexed");
				continue;
			}
			Err(message) => return Err(message),
		};
		for (attribute, package) in listed.as_object().into_iter().flatten() {
			for (output, path) in package["outputs"].as_object().into_iter().flatten() {
				if let Some(path) = path.as_str() {
					found.push(Package {
						attribute: attribute.clone(),
						output: output.clone(),
						store_path: path.to_owned(),
					});
				}
			}
		}
	}
	if found.is_empty() {
		return Err(format!("{} holds no packages", nixpkgs.display()));
	}
	Ok(found)
}

/// The hidden argument under which `noxi` runs as `nix-env`.
pub const NIX_ENV: &str = "__noxi_nix_env";

fn root() -> Result<PathBuf, String> {
	noxi_locate::cache_root().ok_or_else(|| "set HOME or XDG_CACHE_HOME".into())
}

fn build(options: &Options) -> Result<ExitCode, String> {
	let source = source(options)?;
	let system = options.system.clone().unwrap_or_else(host_system);
	eprintln!("Listing the packages of {} for {system}.", source.described);
	let scopes = options
		.scopes
		.clone()
		.unwrap_or_else(|| DEFAULT_SCOPES.map(str::to_owned).to_vec());
	let packages = packages(&directory_of(&source)?, &system, &scopes)?;
	let directory = noxi_locate::index_directory(&root()?, &source.hash, &system);
	let caches = if options.caches.is_empty() {
		vec![DEFAULT_CACHE.to_owned()]
	} else {
		options.caches.clone()
	};
	eprintln!("Reading file listings from {}.", caches.join(", "));
	let info = IndexInfo {
		source: source.hash,
		described: source.described,
		system,
		caches,
		indexed: 0,
		unlisted: 0,
	};
	let report = noxi_locate::build(
		&directory,
		info,
		&packages,
		options.jobs.unwrap_or(32),
		&mut |done| eprintln!("{done} store paths looked up"),
	)
	.map_err(|error| error.to_string())?;
	eprintln!(
		"Indexed {} store paths in {}. {} have no listing and are not searched.",
		report.indexed,
		directory.display(),
		report.unlisted
	);
	Ok(ExitCode::SUCCESS)
}

fn search(options: &Options) -> Result<ExitCode, String> {
	let (database, about) = match &options.database {
		// A database from elsewhere says nothing about its revision.
		Some(file) => (
			file.clone(),
			format!("{}, whose revision is not recorded", file.display()),
		),
		None => indexed(options)?,
	};
	let found =
		noxi_locate::search(&database, &options.query).map_err(|error| error.to_string())?;
	if options.json {
		let report = serde_json::json!({"index": about, "matches": found});
		println!("{report}");
	} else {
		eprintln!("From the index of {about}.");
		for found_match in &found {
			// A dependency of the attribute, not an output of it.
			let attribute = if found_match.direct {
				format!("{}.{}", found_match.attribute, found_match.output)
			} else {
				format!("({}.{})", found_match.attribute, found_match.output)
			};
			println!(
				"{attribute:<40} {} {:>12} {}{}",
				found_match.kind, found_match.size, found_match.store_path, found_match.path
			);
		}
	}
	Ok(if found.is_empty() {
		ExitCode::FAILURE
	} else {
		ExitCode::SUCCESS
	})
}

/// The index built for the locked source, or with `--any-revision` the newest
/// one for the platform.
fn indexed(options: &Options) -> Result<(PathBuf, String), String> {
	let root = root()?;
	let system = options.system.clone().unwrap_or_else(host_system);
	let wanted = if options.any_revision {
		None
	} else {
		Some(source(options)?)
	};
	let directory = match &wanted {
		Some(source) => noxi_locate::index_directory(&root, &source.hash, &system),
		None => newest(&root, &system)?,
	};
	match IndexInfo::read(&directory).map_err(|error| error.to_string())? {
		Some(info) => Ok((
			directory.join(noxi_locate::DATABASE),
			format!("{} for {}", info.described, info.system),
		)),
		None => Err(format!(
			"no index for {} on {system}; run `noxi locate --build`, or pass --any-revision to search another one",
			wanted.map_or_else(String::new, |source| source.described)
		)),
	}
}

fn newest(root: &Path, system: &str) -> Result<PathBuf, String> {
	let mut newest = None;
	for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
		let directory = entry.path();
		let Ok(Some(info)) = IndexInfo::read(&directory) else {
			continue;
		};
		let modified = std::fs::metadata(directory.join(noxi_locate::DATABASE))
			.and_then(|metadata| metadata.modified())
			.ok();
		if info.system == system
			&& modified.is_some_and(|time| newest.as_ref().is_none_or(|(best, _)| time > *best))
		{
			newest = modified.map(|time| (time, directory));
		}
	}
	newest
		.map(|(_, directory)| directory)
		.ok_or_else(|| format!("no index for {system}; run `noxi locate --build`"))
}
