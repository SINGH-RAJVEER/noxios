//! `noxi package`: package questions answered from the nixpkgs a flake locks.
//!
//! `noxi search` keeps the behavior of `nix search`, which answers from
//! whatever reference it is given. This command takes the reference from
//! `flake.lock` instead, and says which revision and platform it used.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use noxi_flakeref::flake_ref::FlakeRef;
use noxi_flakeref::input::FetchSettings;
use noxi_flakeref::lockfile::{LockFile, parse_input_attr_path, print_input_attr_path};

const USAGE: &str = "usage: noxi package search [--flake DIR] [--input NAME] [--system SYSTEM] [--json] [--exclude REGEX]... REGEX...";

#[derive(Default)]
struct Search {
	flake: Option<PathBuf>,
	input: Option<String>,
	system: Option<String>,
	/// Passed through to `search` unchanged.
	options: Vec<String>,
	patterns: Vec<String>,
}

pub fn main(args: Vec<String>) -> ExitCode {
	match args.split_first() {
		Some((command, rest)) if command == "search" => match parse(rest) {
			Ok(search) => run(search),
			Err(message) => {
				eprintln!("error: {message}\n{USAGE}");
				ExitCode::from(2)
			}
		},
		Some((flag, _)) if flag == "--help" || flag == "-h" => {
			println!("{USAGE}");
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
			"--json" => search.options.push(arg.clone()),
			"--exclude" | "-e" => {
				let pattern = value()?;
				search.options.extend(["--exclude".into(), pattern]);
			}
			"--" => search.patterns.extend(args.by_ref().cloned()),
			flag if flag.starts_with('-') => return Err(format!("unrecognised flag '{flag}'")),
			_ => search.patterns.push(arg.clone()),
		}
	}
	if search.patterns.is_empty() {
		return Err("name what to search for; '^' matches every package".into());
	}
	Ok(search)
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
	eprintln!("Searching {source}.");
	let program = match std::env::current_exe() {
		Ok(program) => program,
		Err(error) => {
			eprintln!("error: locating noxi: {error}");
			return ExitCode::FAILURE;
		}
	};
	let status = Command::new(program)
		.args([
			"--extra-experimental-features",
			"nix-command flakes",
			"search",
			"--system",
			&system,
		])
		.args(&search.options)
		.arg(locked.to_string())
		.args(&search.patterns)
		.status();
	match status {
		Ok(status) => {
			// Progress output can scroll the first line away.
			eprintln!("Searched {source}.");
			status
				.code()
				.and_then(|code| u8::try_from(code).ok())
				.map_or(ExitCode::FAILURE, ExitCode::from)
		}
		Err(error) => {
			eprintln!("error: starting the search: {error}");
			ExitCode::FAILURE
		}
	}
}

/// The `flake.lock` of `flake`, or of the nearest directory above that has
/// one.
fn lock_file(flake: Option<&Path>) -> Result<PathBuf, String> {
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

fn locked_input(path: &Path, input: &str) -> Result<FlakeRef, String> {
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

fn describe(locked: &FlakeRef) -> String {
	match locked.input.get_rev() {
		Ok(Some(revision)) => format!(
			"nixpkgs revision {}",
			noxi_flakeref::input::git_rev(&revision)
		),
		_ => format!("{locked}, which records no revision,"),
	}
}

fn host_system() -> String {
	let os = match std::env::consts::OS {
		"macos" => "darwin",
		other => other,
	};
	format!("{}-{os}", std::env::consts::ARCH)
}
