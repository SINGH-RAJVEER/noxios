// SPDX-License-Identifier: MPL-2.0
//
// The source layout detection and the choice of builder follow nix-init
// (https://github.com/nix-community/nix-init), and the mapping from URLs to
// fetchers follows nurl (https://github.com/nix-community/nurl). Both are
// MPL-2.0; see PROVENANCE.md.

//! `noxi package init`: write a first `package.nix` for a source tree, and say
//! what it could not work out.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

pub const USAGE: &str =
	"usage: noxi package init [--rev REV] [--builder NAME] [--output FILE] DIRECTORY|URL";

/// A hash that fails the first build with the right one in the message.
const FAKE_HASH: &str = "lib.fakeHash";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Builder {
	Rust,
	Go,
	Npm,
	Python,
	Meson,
	CMake,
	Autotools,
	Make,
	Plain,
}

impl Builder {
	const ALL: [(Self, &'static str); 9] = [
		(Self::Rust, "rust"),
		(Self::Go, "go"),
		(Self::Npm, "npm"),
		(Self::Python, "python"),
		(Self::Meson, "meson"),
		(Self::CMake, "cmake"),
		(Self::Autotools, "autotools"),
		(Self::Make, "make"),
		(Self::Plain, "plain"),
	];

	fn function(self) -> &'static str {
		match self {
			Self::Rust => "rustPlatform.buildRustPackage",
			Self::Go => "buildGoModule",
			Self::Npm => "buildNpmPackage",
			Self::Python => "python3Packages.buildPythonApplication",
			_ => "stdenv.mkDerivation",
		}
	}

	/// What the files at the top of the source suggest, the likeliest first.
	fn detect(source: &Path) -> Vec<Self> {
		let has = |name: &str| source.join(name).is_file();
		[
			(Self::Rust, has("Cargo.toml")),
			(Self::Go, has("go.mod")),
			(Self::Python, has("pyproject.toml") || has("setup.py")),
			(Self::Npm, has("package.json")),
			(Self::Meson, has("meson.build")),
			(Self::CMake, has("CMakeLists.txt")),
			(
				Self::Autotools,
				has("configure.ac") || has("configure.in") || has("configure"),
			),
			(
				Self::Make,
				has("Makefile") || has("makefile") || has("GNUmakefile"),
			),
		]
		.into_iter()
		.filter_map(|(builder, present)| present.then_some(builder))
		.collect()
	}
}

/// Where the source comes from, as the expression will say it.
#[derive(Debug, PartialEq, Eq)]
struct Fetcher {
	function: &'static str,
	arguments: Vec<(&'static str, String)>,
	/// The flake reference that fetches the same tree.
	reference: String,
	name: String,
}

/// nurl's table of URL shapes, for the hosts whose tarball a flake reference
/// also fetches, and plain Git for the rest.
fn fetcher(url: &str, rev: &str) -> Result<Fetcher, String> {
	let (scheme, rest) = url
		.split_once("://")
		.ok_or_else(|| format!("'{url}' is neither a directory nor a URL"))?;
	let rest = rest.trim_end_matches('/');
	let rest = rest.strip_suffix(".git").unwrap_or(rest);
	let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
	let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
	let name = parts
		.last()
		.ok_or_else(|| format!("'{url}' names no repository"))?
		.to_string();
	let forge = |function, kind: &str| {
		let [owner, repo] = parts[..] else {
			return Err(format!("'{url}' is not the address of a repository"));
		};
		Ok(Fetcher {
			function,
			arguments: vec![
				("owner", owner.to_owned()),
				("repo", repo.to_owned()),
				("rev", rev.to_owned()),
			],
			reference: format!("{kind}:{owner}/{repo}/{rev}"),
			name: repo.to_owned(),
		})
	};
	match (scheme, host) {
		("https", "github.com") => forge("fetchFromGitHub", "github"),
		("https", "gitlab.com") => forge("fetchFromGitLab", "gitlab"),
		("https", "git.sr.ht") => forge("fetchFromSourcehut", "sourcehut"),
		("https" | "http" | "ssh" | "git" | "file", _) => {
			let key = if rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit()) {
				"rev"
			} else {
				"ref"
			};
			Ok(Fetcher {
				function: "fetchgit",
				arguments: vec![("url", url.to_owned()), ("rev", rev.to_owned())],
				reference: format!("git+{url}?{key}={rev}"),
				name,
			})
		}
		_ => Err(format!("cannot fetch '{url}'")),
	}
}

/// What was read from the project's own manifest.
#[derive(Default, Debug)]
struct Manifest {
	name: Option<String>,
	version: Option<String>,
	description: Option<String>,
	license: Option<String>,
}

fn toml_of(path: &Path) -> Option<toml::Value> {
	fs::read_to_string(path)
		.ok()?
		.parse::<toml::Table>()
		.ok()
		.map(toml::Value::Table)
}

fn manifest(source: &Path, builder: Builder) -> Manifest {
	let table = match builder {
		Builder::Rust => {
			toml_of(&source.join("Cargo.toml")).and_then(|t| t.get("package").cloned())
		}
		Builder::Python => {
			toml_of(&source.join("pyproject.toml")).and_then(|t| t.get("project").cloned())
		}
		Builder::Npm => fs::read_to_string(source.join("package.json"))
			.ok()
			.and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
			.and_then(|value| toml::Value::try_from(value).ok()),
		_ => None,
	};
	let text = |key: &str| table.as_ref()?.get(key)?.as_str().map(str::to_owned);
	Manifest {
		name: text("name"),
		version: text("version"),
		description: text("description"),
		license: text("license"),
	}
}

/// The `lib.licenses` name of the SPDX identifiers that need no judgement.
fn license(spdx: &str) -> Option<&'static str> {
	Some(match spdx {
		"MIT" => "mit",
		"Apache-2.0" => "asl20",
		"BSD-2-Clause" => "bsd2",
		"BSD-3-Clause" => "bsd3",
		"MPL-2.0" => "mpl20",
		"ISC" => "isc",
		"GPL-2.0-only" => "gpl2Only",
		"GPL-2.0-or-later" => "gpl2Plus",
		"GPL-3.0-only" => "gpl3Only",
		"GPL-3.0-or-later" => "gpl3Plus",
		"LGPL-2.1-or-later" => "lgpl21Plus",
		"AGPL-3.0-only" => "agpl3Only",
		"AGPL-3.0-or-later" => "agpl3Plus",
		_ => return None,
	})
}

/// Native libraries the project names, and the Nixpkgs packages usually meant.
fn native_dependencies(source: &Path, builder: Builder) -> (BTreeSet<&'static str>, Vec<String>) {
	let mut inputs = BTreeSet::new();
	let mut notes = Vec::new();
	let read = |name: &str| fs::read_to_string(source.join(name)).unwrap_or_default();
	match builder {
		Builder::Rust => {
			let lock = read("Cargo.lock");
			for (krate, library) in [
				("openssl-sys", "openssl"),
				("libz-sys", "zlib"),
				("libsqlite3-sys", "sqlite"),
				("libgit2-sys", "libgit2"),
				("libdbus-sys", "dbus"),
				("alsa-sys", "alsa-lib"),
				("libudev-sys", "udev"),
				("zstd-sys", "zstd"),
				("curl-sys", "curl"),
			] {
				if lock.contains(&format!("name = \"{krate}\"")) {
					inputs.insert(library);
					notes.push(format!(
						"Cargo.lock has {krate}, which usually links {library}"
					));
				}
			}
		}
		Builder::Meson | Builder::CMake | Builder::Autotools => {
			let (file, call) = match builder {
				Builder::Meson => ("meson.build", "dependency("),
				Builder::CMake => ("CMakeLists.txt", "find_package("),
				_ => ("configure.ac", "PKG_CHECK_MODULES("),
			};
			let text = read(file);
			let named: BTreeSet<&str> = text
				.lines()
				.filter(|line| !line.trim_start().starts_with('#'))
				.flat_map(|line| line.split(call).skip(1))
				.filter_map(|rest| {
					rest.split([',', ')', ' '])
						.next()
						.map(|name| name.trim_matches(['\'', '"', '[', ']']))
						.filter(|name| !name.is_empty())
				})
				.collect();
			if !named.is_empty() {
				notes.push(format!(
					"{file} asks for {}; add the packages that provide them to buildInputs",
					named.into_iter().collect::<Vec<_>>().join(", ")
				));
			}
		}
		_ => {}
	}
	(inputs, notes)
}

fn nix_string(text: &str) -> String {
	let escaped = text
		.replace('\\', "\\\\")
		.replace('"', "\\\"")
		.replace("${", "\\${")
		.replace('\n', " ");
	format!("\"{escaped}\"")
}

/// The expression, and what the person has to look at.
fn generate(
	source: &Path,
	fetcher: Option<(&Fetcher, &str)>,
	fallback_name: &str,
	builder: Builder,
) -> (String, Vec<String>) {
	let manifest = manifest(source, builder);
	let name = manifest.name.unwrap_or_else(|| fallback_name.to_owned());
	let version = manifest.version.unwrap_or_else(|| "0".to_owned());
	let (libraries, mut notes) = native_dependencies(source, builder);
	let mut native: Vec<&str> = Vec::new();
	let mut attributes = Vec::new();
	let needs_hash = |what: &str| {
		format!("{what} is {FAKE_HASH}: the first build fails and prints the hash to put there")
	};
	match builder {
		Builder::Rust => {
			if source.join("Cargo.lock").is_file() {
				attributes.push(format!("cargoHash = {FAKE_HASH};"));
				notes.push(needs_hash("cargoHash"));
			} else {
				attributes.push("cargoLock.lockFile = ./Cargo.lock;".to_owned());
				notes.push("the source has no Cargo.lock: write one, put it next to the expression and add it to the source in postPatch".to_owned());
			}
			if !libraries.is_empty() {
				native.push("pkg-config");
			}
		}
		Builder::Go => {
			if source.join("vendor").is_dir() || !source.join("go.sum").is_file() {
				attributes.push("vendorHash = null;".to_owned());
			} else {
				attributes.push(format!("vendorHash = {FAKE_HASH};"));
				notes.push(needs_hash("vendorHash"));
			}
		}
		Builder::Npm => {
			attributes.push(format!("npmDepsHash = {FAKE_HASH};"));
			notes.push(needs_hash("npmDepsHash"));
			if !source.join("package-lock.json").is_file() {
				notes.push(
					"buildNpmPackage needs a package-lock.json, and the source has none".to_owned(),
				);
			}
		}
		Builder::Python => {
			let backend = toml_of(&source.join("pyproject.toml")).and_then(|t| {
				t.get("build-system")?
					.get("build-backend")?
					.as_str()
					.map(str::to_owned)
			});
			let system = match backend.as_deref() {
				Some("hatchling.build") => "hatchling",
				Some("flit_core.buildapi") => "flit-core",
				Some("poetry.core.masonry.api") => "poetry-core",
				Some("maturin") => "maturin",
				_ => "setuptools",
			};
			attributes.push("pyproject = true;".to_owned());
			attributes.push(format!("build-system = [ python3Packages.{system} ];"));
			notes.push(
				"list the runtime requirements in dependencies; they are not translated".to_owned(),
			);
		}
		Builder::Meson => native.extend(["meson", "ninja", "pkg-config"]),
		Builder::CMake => native.extend(["cmake", "pkg-config"]),
		Builder::Autotools => native.extend(["autoreconfHook", "pkg-config"]),
		Builder::Make => {
			attributes.push("makeFlags = [ \"PREFIX=$(out)\" ];".to_owned());
			notes.push(
				"check that the Makefile has an install target that honours PREFIX".to_owned(),
			);
		}
		Builder::Plain => {
			attributes.push("installPhase = ''\n    runHook preInstall\n    mkdir -p $out\n    cp -r . $out\n    runHook postInstall\n  '';".to_owned());
			notes.push(
				"nothing says how this is built: installPhase only copies the source".to_owned(),
			);
		}
	}
	notes.push("builds have no network access and no /usr: anything downloaded or found there at build time has to be an input".to_owned());

	let mut parameters = BTreeSet::from(["lib"]);
	parameters.insert(match builder {
		Builder::Rust => "rustPlatform",
		Builder::Go => "buildGoModule",
		Builder::Npm => "buildNpmPackage",
		Builder::Python => "python3Packages",
		_ => "stdenv",
	});
	if let Some((fetcher, _)) = fetcher {
		parameters.insert(fetcher.function);
	}
	parameters.extend(native.iter().copied().chain(libraries.iter().copied()));

	let mut text = format!(
		"{{ {}\n}}:\n\n{} {{\n  pname = {};\n  version = {};\n\n",
		parameters.into_iter().collect::<Vec<_>>().join("\n, "),
		builder.function(),
		nix_string(&name),
		nix_string(&version),
	);
	match fetcher {
		Some((fetcher, hash)) => {
			text.push_str(&format!("  src = {} {{\n", fetcher.function));
			for (key, value) in &fetcher.arguments {
				text.push_str(&format!("    {key} = {};\n", nix_string(value)));
			}
			text.push_str(&format!("    hash = {};\n  }};\n\n", nix_string(hash)));
		}
		None => text.push_str("  src = ./.;\n\n"),
	}
	for attribute in attributes {
		text.push_str(&format!("  {attribute}\n\n"));
	}
	for (key, list) in [
		("nativeBuildInputs", native),
		("buildInputs", libraries.into_iter().collect()),
	] {
		if !list.is_empty() {
			text.push_str(&format!("  {key} = [ {} ];\n\n", list.join(" ")));
		}
	}
	text.push_str("  meta = {\n");
	if let Some(description) = manifest.description {
		text.push_str(&format!(
			"    description = {};\n",
			nix_string(&description)
		));
	}
	match manifest.license.as_deref().and_then(license) {
		Some(license) => text.push_str(&format!("    license = lib.licenses.{license};\n")),
		None => notes.push("set meta.license: it was not recognised".to_owned()),
	}
	text.push_str("  };\n}\n");
	(text, notes)
}

/// Fetches `reference` and returns the hash of the tree and where it is.
fn prefetch(reference: &str) -> Result<(String, PathBuf), String> {
	let program = std::env::current_exe().map_err(|error| format!("locating noxi: {error}"))?;
	let output = Command::new(program)
		.args(["--extra-experimental-features", "nix-command flakes"])
		.args(["flake", "prefetch", "--json", reference])
		.stderr(Stdio::inherit())
		.output()
		.map_err(|error| format!("fetching the source: {error}"))?;
	if !output.status.success() {
		return Err(format!("fetching {reference} failed"));
	}
	let value: serde_json::Value =
		serde_json::from_slice(&output.stdout).map_err(|error| error.to_string())?;
	match (value["hash"].as_str(), value["storePath"].as_str()) {
		(Some(hash), Some(path)) => Ok((hash.to_owned(), path.into())),
		_ => Err("the fetch reported no store path".into()),
	}
}

struct Options {
	source: String,
	rev: Option<String>,
	builder: Option<Builder>,
	output: Option<PathBuf>,
}

fn parse(args: &[String]) -> Result<Options, String> {
	let (mut source, mut rev, mut builder, mut output) = (None, None, None, None);
	let mut args = args.iter();
	while let Some(arg) = args.next() {
		let mut value = || {
			args.next()
				.cloned()
				.ok_or_else(|| format!("'{arg}' needs a value"))
		};
		match arg.as_str() {
			"--rev" => rev = Some(value()?),
			"--output" | "-o" => output = Some(value()?.into()),
			"--builder" => {
				let name = value()?;
				builder = Some(
					Builder::ALL
						.iter()
						.find(|(_, known)| *known == name)
						.map(|(builder, _)| *builder)
						.ok_or_else(|| {
							format!(
								"unknown builder '{name}'; one of {}",
								Builder::ALL.map(|(_, name)| name).join(", ")
							)
						})?,
				);
			}
			flag if flag.starts_with('-') => return Err(format!("unrecognised flag '{flag}'")),
			_ if source.is_none() => source = Some(arg.clone()),
			_ => return Err("give one directory or URL".into()),
		}
	}
	Ok(Options {
		source: source.ok_or("name a directory or a URL")?,
		rev,
		builder,
		output,
	})
}

fn init(options: Options) -> Result<(), String> {
	let fetched = if options.source.contains("://") {
		let rev = options
			.rev
			.ok_or("name the revision or tag to package with --rev")?;
		let fetcher = fetcher(&options.source, &rev)?;
		let (hash, path) = prefetch(&fetcher.reference)?;
		Some((fetcher, hash, path))
	} else if options.rev.is_some() {
		return Err("--rev is for a URL".into());
	} else {
		None
	};
	let (source, name) = match &fetched {
		Some((fetcher, _, path)) => (path.clone(), fetcher.name.clone()),
		None => {
			let path = fs::canonicalize(&options.source)
				.map_err(|error| format!("{}: {error}", options.source))?;
			let name = path
				.file_name()
				.map_or_else(|| "package".into(), |n| n.to_string_lossy().into_owned());
			(path, name)
		}
	};
	if !source.is_dir() {
		return Err(format!("{} is not a directory", source.display()));
	}
	let detected = Builder::detect(&source);
	let builder = options
		.builder
		.unwrap_or_else(|| detected.first().copied().unwrap_or(Builder::Plain));
	let (text, mut notes) = generate(
		&source,
		fetched.as_ref().map(|(f, hash, _)| (f, hash.as_str())),
		&name,
		builder,
	);
	if options.builder.is_none() && detected.len() > 1 {
		let others: Vec<&str> = Builder::ALL
			.iter()
			.filter(|(other, _)| detected[1..].contains(other))
			.map(|(_, name)| *name)
			.collect();
		notes.insert(
			0,
			format!(
				"the source also looks like {}; choose with --builder",
				others.join(", ")
			),
		);
	}
	// A local expression belongs beside the source it names as `./.`.
	let output = options.output.unwrap_or_else(|| match &fetched {
		Some(_) => PathBuf::from("package.nix"),
		None => source.join("package.nix"),
	});
	fs::OpenOptions::new()
		.write(true)
		.create_new(true)
		.open(&output)
		.and_then(|mut file| file.write_all(text.as_bytes()))
		.map_err(|error| format!("{}: {error}; nothing was written", output.display()))?;
	eprintln!("Wrote {} using {}.", output.display(), builder.function());
	for note in notes {
		eprintln!("  - {note}");
	}
	eprintln!(
		"Build it with: noxi build --impure --expr 'with import <nixpkgs> {{ }}; callPackage {} {{ }}'",
		absolute(&output)
	);
	Ok(())
}

fn absolute(path: &Path) -> String {
	std::path::absolute(path)
		.unwrap_or_else(|_| path.to_owned())
		.display()
		.to_string()
}

pub fn main(args: &[String]) -> ExitCode {
	if args.iter().any(|arg| arg == "--help" || arg == "-h") {
		println!("{USAGE}");
		return ExitCode::SUCCESS;
	}
	let options = match parse(args) {
		Ok(options) => options,
		Err(message) => {
			eprintln!("error: {message}\n{USAGE}");
			return ExitCode::from(2);
		}
	};
	match init(options) {
		Ok(()) => ExitCode::SUCCESS,
		Err(message) => {
			eprintln!("error: {message}");
			ExitCode::FAILURE
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn forges_and_plain_git_get_their_fetchers() {
		let github = fetcher("https://github.com/owner/repo.git", "v1").unwrap();
		assert_eq!(github.function, "fetchFromGitHub");
		assert_eq!(github.reference, "github:owner/repo/v1");
		let git = fetcher("https://example.org/a/b/c", "main").unwrap();
		assert_eq!(git.function, "fetchgit");
		assert_eq!(git.reference, "git+https://example.org/a/b/c?ref=main");
		assert!(fetcher("https://github.com/owner", "v1").is_err());
		assert!(fetcher("ftp://example.org/x", "v1").is_err());
	}
}
