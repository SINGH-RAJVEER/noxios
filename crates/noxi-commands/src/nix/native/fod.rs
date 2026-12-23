//! `noxi fod check`: whether fixed outputs still are what their derivations
//! say to fetch, and what a wrong hash is the hash of.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime};

use nix_compat::nixcpp::hash::{self, Hash, HashFormat};
use nix_compat::nixhash::{HashAlgo, NixHashDigester};
use nix_compat::store_path::StorePath;
use noxi_store::{BuildMode, DerivedPath, Store};
use serde_json::{Value, json};

use super::super::command_store::print_json;
use super::super::expression;
use super::{Arguments, plural};
use crate::cli::Failure;

pub(super) const USAGE: &str =
	"Usage: noxi fod check [--json] [--verify] [--recursive] INSTALLABLE...

Show which fixed-output derivations would reuse content that another URL or
revision was fetched for. Nix identifies fetched content by its name and hash
alone, so changing where it comes from without changing the hash fetches
nothing. An installable that is not fetched itself stands for its inputs.

  --verify     fetch again and compare. On a mismatch, show the hash to use,
               where the old one is written, and whether it is the hash of the
               file as downloaded or of its unpacked contents
  --recursive  check everything the installables are built from
  --json       print JSON

--verify uses neither substituters nor hashed mirrors, and says which address the
content came from. The exit status is 102 if a hash is wrong, 1 if a source
cannot be fetched from the address its derivation names, also if a mirror has
it, and 2 if the hash is right but where the content came from is not known.";

/// The status of CppNix for a wrong hash.
const MISMATCH: u8 = 102;

/// The exit status if the source itself is not proven to work.
const UNPROVEN: u8 = 2;

/// Attributes that say where fetchers of nixpkgs and Nix get content from.
const SOURCE: &[&str] = &[
	"url",
	"urls",
	"rev",
	"tag",
	"ref",
	"branchName",
	"revision",
	"owner",
	"repo",
	"module",
	"cvsRoot",
	"sparseCheckout",
	"fetchSubmodules",
	"leaveDotGit",
	"fetchLFS",
	"src",
	"srcs",
	"imageName",
	"imageDigest",
];

/// The largest file a hash is looked for in.
const LARGEST_SOURCE: u64 = 4 << 20;

/// The largest download whose hash is worked out in other fetch modes.
const LARGEST_PROBE: u64 = 1 << 30;

/// The largest ZIP archive unpacked to try the hash of its contents, which
/// needs the whole archive in memory. Tar archives are read as they are
/// unpacked.
const LARGEST_ZIP: u64 = 256 << 20;

type Attributes = BTreeMap<String, String>;

/// A derivation's variables as text, with structured attributes among them.
fn attributes(store: &dyn Store, drv: &StorePath) -> Result<Option<Attributes>, Failure> {
	let derivation = store.read_build_derivation(drv)?;
	if !derivation.is_fixed() {
		return Ok(None);
	}
	let mut attributes = Attributes::new();
	for (name, value) in derivation.basic.environment() {
		if name.as_slice() == b"__json" {
			let Ok(Value::Object(json)) = serde_json::from_slice(value) else {
				continue;
			};
			for (name, value) in json {
				let text = match value {
					Value::String(text) => text,
					Value::Array(items) => items
						.iter()
						.map(|item| {
							item.as_str()
								.map_or_else(|| item.to_string(), str::to_owned)
						})
						.collect::<Vec<_>>()
						.join(" "),
					value => value.to_string(),
				};
				attributes.insert(name, text);
			}
		} else {
			attributes.insert(
				String::from_utf8_lossy(name).into_owned(),
				String::from_utf8_lossy(value).into_owned(),
			);
		}
	}
	Ok(Some(attributes))
}

/// What is known about where a present output came from.
enum Origin {
	/// There is no output, so it will be fetched.
	Absent,
	/// This derivation fetched it.
	Same,
	/// Another derivation with the same source did.
	SameSource(StorePath),
	/// Another derivation did, with these attributes: name, then, now.
	Changed(StorePath, Vec<(String, Option<String>, Option<String>)>),
	/// The store does not say.
	Unknown(String),
}

impl Origin {
	fn name(&self) -> &'static str {
		match self {
			Self::Absent => "absent",
			Self::Same => "fetched-by-this-derivation",
			Self::SameSource(_) => "same-source",
			Self::Changed(..) => "source-changed",
			Self::Unknown(_) => "unknown",
		}
	}
}

/// A place the wrong hash is written.
struct Location {
	file: PathBuf,
	line: usize,
	column: usize,
	old: String,
	new: String,
}

enum Verified {
	/// It was not asked for.
	Not,
	/// The address `from`, which the derivation names, has the content.
	Matches {
		from: String,
		evidence: Evidence,
	},
	/// The content came from the mirror `from`, and the address the derivation
	/// names does not have it, or nobody could tell.
	Mirror {
		from: String,
		named: String,
	},
	/// The hash is right, but where the content came from is not known.
	Unproven(String),
	Mismatch {
		specified: String,
		got: String,
		mode: String,
		/// What the specified hash is of, if that was found out.
		established: bool,
		locations: Vec<Location>,
		searched: Option<PathBuf>,
	},
	Failed(String),
}

/// How the address the content came from is known.
#[derive(Clone, Copy, PartialEq)]
enum Evidence {
	/// `builtin:fetchurl` was given nothing else to try.
	OnlyAddress,
	/// The fetcher named it in the build's log.
	Log,
	/// It was downloaded once more, by this command, and compared.
	Download,
}

impl Evidence {
	fn name(self) -> &'static str {
		match self {
			Self::OnlyAddress => "only-address",
			Self::Log => "build-log",
			Self::Download => "download",
		}
	}
}

struct Checked {
	drv: StorePath,
	output: Option<StorePath>,
	attributes: Attributes,
	origin: Origin,
	verified: Verified,
}

pub(super) fn check(args: Arguments) -> Result<ExitCode, Failure> {
	let targets = match expression::targets(&args.parsed)? {
		Ok(targets) => targets,
		Err(code) => return Ok(code),
	};
	let store = targets.store.as_ref();
	let mut roots = BTreeSet::new();
	for path in &targets.paths {
		match path {
			DerivedPath::Built { drv, .. } => {
				roots.insert(drv.clone());
			}
			DerivedPath::Opaque(path) if path.name().ends_with(".drv") => {
				roots.insert(path.clone());
			}
			DerivedPath::Opaque(path) => {
				return Err(Failure::Error(format!(
					"'{}' is not a derivation",
					path.to_absolute_path()
				)));
			}
		}
	}
	let mut candidates = BTreeSet::new();
	if args.has("recursive") {
		candidates.extend(
			store
				.compute_closure(&roots)?
				.into_iter()
				.filter(|path| path.name().ends_with(".drv")),
		);
	} else {
		for drv in &roots {
			candidates.insert(drv.clone());
			let derivation = store.read_build_derivation(drv)?;
			if !derivation.is_fixed() {
				candidates.extend(derivation.basic.input_derivations().keys().cloned());
			}
		}
	}
	let mut checked = Vec::new();
	for drv in candidates {
		if let Some(attributes) = attributes(store, &drv)? {
			let output = store
				.query_partial_derivation_output_map(&drv)?
				.into_values()
				.flatten()
				.next();
			let origin = origin(store, &drv, output.as_ref(), &attributes)?;
			let verified = if args.has("verify") {
				verify(&args, store, &drv, &origin, &attributes)?
			} else {
				Verified::Not
			};
			checked.push(Checked {
				drv,
				output,
				attributes,
				origin,
				verified,
			});
		}
	}
	if args.has("json") {
		print_json(
			&args.parsed,
			&json!({"fixedOutputs": checked.iter().map(to_json).collect::<Vec<_>>()}),
		)?;
	} else if checked.is_empty() {
		println!(
			"no fixed-output derivation among {}",
			if args.has("recursive") {
				"the installables' inputs"
			} else {
				"the installables and their direct inputs (--recursive looks further)"
			}
		);
	} else {
		// Whether a build that is not a check may take outputs from a cache.
		let settings = &args.parsed.settings;
		let substitutes = settings.get_bool("substitute", true)
			&& !settings
				.get_list("substituters", &["https://cache.nixos.org/"])
				.is_empty();
		for (index, item) in checked.iter().enumerate() {
			if index > 0 {
				println!();
			}
			show(item, args.has("verify"), substitutes);
		}
	}
	let any = |test: fn(&Verified) -> bool| checked.iter().any(|item| test(&item.verified));
	Ok(if any(|v| matches!(v, Verified::Mismatch { .. })) {
		ExitCode::from(MISMATCH)
	} else if any(|v| matches!(v, Verified::Failed(_) | Verified::Mirror { .. })) {
		ExitCode::FAILURE
	} else if any(|v| matches!(v, Verified::Unproven(_))) {
		ExitCode::from(UNPROVEN)
	} else {
		ExitCode::SUCCESS
	})
}

/// How the source attributes of two derivations differ.
fn changes(then: &Attributes, now: &Attributes) -> Vec<(String, Option<String>, Option<String>)> {
	SOURCE
		.iter()
		.filter(|name| then.get(**name) != now.get(**name))
		.map(|name| {
			(
				(*name).to_owned(),
				then.get(*name).cloned(),
				now.get(*name).cloned(),
			)
		})
		.collect()
}

fn origin(
	store: &dyn Store,
	drv: &StorePath,
	output: Option<&StorePath>,
	now: &Attributes,
) -> Result<Origin, Failure> {
	let Some(output) = output else {
		return Ok(Origin::Absent);
	};
	let Some(info) = store.query_path_info(output)? else {
		return Ok(Origin::Absent);
	};
	let reason = match &info.deriver {
		// A path keeps the derivation that made it when others name it too.
		Some(deriver) if deriver == drv => return Ok(Origin::Same),
		Some(deriver) if store.is_valid_path(deriver)? => {
			return Ok(match attributes(store, deriver)? {
				Some(then) => {
					let changes = changes(&then, now);
					if !SOURCE.iter().any(|name| now.contains_key(*name)) {
						Origin::Unknown(format!(
							"it was fetched by another derivation, '{}', and neither names its source in an attribute",
							deriver.to_absolute_path()
						))
					} else if changes.is_empty() {
						Origin::SameSource(deriver.clone())
					} else {
						Origin::Changed(deriver.clone(), changes)
					}
				}
				None => Origin::Unknown(format!(
					"it was made by '{}', which does not fetch",
					deriver.to_absolute_path()
				)),
			});
		}
		Some(deriver) => format!(
			"it was fetched by '{}', which is not in the store any more",
			deriver.to_absolute_path()
		),
		None => "the store does not record what fetched it".into(),
	};
	// Another derivation with this output shows that sources did change, but
	// not which of them was fetched.
	let mut others = Vec::new();
	for other in store.query_valid_derivers(output)? {
		if other != *drv
			&& let Some(then) = attributes(store, &other)?
			&& let Some((name, Some(value), _)) = changes(&then, now)
				.into_iter()
				.find(|change| change.1.is_some())
		{
			others.push(format!("{name} {value}"));
		}
	}
	Ok(Origin::Unknown(if others.is_empty() {
		reason
	} else {
		format!(
			"{reason}; other derivations for it have {}",
			others.join(", ")
		)
	}))
}

fn verify(
	args: &Arguments,
	store: &dyn Store,
	drv: &StorePath,
	origin: &Origin,
	attributes: &Attributes,
) -> Result<Verified, Failure> {
	let mode = if matches!(origin, Origin::Absent) {
		BuildMode::Normal
	} else {
		BuildMode::Check
	};
	// The inputs, such as the fetcher's tools, may come from substituters.
	let derivation = store.read_build_derivation(drv)?;
	let mut inputs: Vec<DerivedPath> = derivation
		.basic
		.input_derivations()
		.iter()
		.map(|(input, outputs)| DerivedPath::Built {
			drv: input.clone(),
			outputs: outputs.iter().map(ToString::to_string).collect(),
		})
		.collect();
	inputs.extend(
		derivation
			.basic
			.input_sources()
			.iter()
			.cloned()
			.map(DerivedPath::Opaque),
	);
	if !inputs.is_empty()
		&& let Err(error) = store.build_paths(&inputs)
	{
		return Ok(Verified::Failed(format!(
			"realising its inputs failed: {error}"
		)));
	}
	// The output itself may not: a cache or a mirror that has every content by
	// its hash would stand in for a source that moved or is gone.
	let mut settings = args.parsed.settings.clone();
	for (name, value) in [
		("substitute", "false"),
		("substituters", ""),
		("hashed-mirrors", ""),
		// It says where the content came from.
		("keep-build-log", "true"),
	] {
		settings.set(name, value).map_err(|e| e.to_string())?;
	}
	let uri = crate::store::store_uri(args.parsed.value("store"), &settings);
	let unsubstituted = crate::store::open(&uri, &settings)?
		.ok_or_else(|| Failure::Error(format!("cannot open the store '{uri}' to build in")))?
		.store;
	let target = [DerivedPath::Built {
		drv: drv.clone(),
		outputs: Default::default(),
	}];
	// Files get the time of the last clock tick, which may be a little earlier.
	let start = SystemTime::now() - Duration::from_millis(10);
	let Err(error) = unsubstituted.build_paths_with_mode(&target, mode) else {
		// A daemon may substitute regardless of what its client asks.
		let output = store
			.query_partial_derivation_output_map(drv)?
			.into_values()
			.flatten()
			.next();
		let built = match &output {
			Some(output) => store
				.query_path_info(output)?
				.is_some_and(|info| info.ultimate),
			None => false,
		};
		if !built {
			return Ok(Verified::Unproven(
				"the store did not record that it built the output, so a substituter may have provided it".into(),
			));
		}
		// Only a store in this process is sure to have used these settings.
		let direct = derivation.basic.command() == "builtin:fetchurl"
			&& unsubstituted.local_store().is_some();
		return came_from(args, drv, attributes, direct, start);
	};
	let message = error.to_string();
	let line = |label: &str| {
		message.lines().find_map(|line| {
			line.trim()
				.strip_prefix(label)
				.map(|hash| hash.trim().to_owned())
		})
	};
	let (Some(specified), Some(got)) = (line("specified:"), line("got:")) else {
		return Ok(Verified::Failed(message));
	};
	let parse = |text: &str| hash::parse_any(text, None, true).map_err(|e| e.to_string());
	let (old, new) = (parse(&specified)?, parse(&got)?);
	let (mode, established) = hash_mode(&old, attributes);
	let searched = source_directory(args);
	let locations = match &searched {
		Some(directory) => locate(directory, attributes, &old, &new),
		None => Vec::new(),
	};
	Ok(Verified::Mismatch {
		specified,
		got,
		mode,
		established,
		locations,
		searched,
	})
}

/// The addresses a derivation names, some of which may be `mirror://` ones.
fn named(attributes: &Attributes) -> Vec<&str> {
	attributes
		.get("urls")
		.filter(|urls| !urls.is_empty())
		.or_else(|| attributes.get("url"))
		.map(|urls| urls.split_whitespace().collect())
		.unwrap_or_default()
}

fn is_plain(url: &str) -> bool {
	["http://", "https://", "file://"]
		.iter()
		.any(|scheme| url.starts_with(scheme))
}

/// Say where a build of `drv` that just succeeded had its content from.
/// `direct` is for `builtin:fetchurl` without mirrors. The build began at
/// `start`.
fn came_from(
	args: &Arguments,
	drv: &StorePath,
	attributes: &Attributes,
	direct: bool,
	start: SystemTime,
) -> Result<Verified, Failure> {
	let named = named(attributes);
	if direct && let Some(url) = attributes.get("url") {
		return Ok(Verified::Matches {
			from: url.clone(),
			evidence: Evidence::OnlyAddress,
		});
	}
	let log = fetched_address(args, drv, start);
	if let Ok(Some(url)) = &log {
		// `mirror://SITE/FILE` names a list of sites, each of which counts.
		let by_name = named.iter().any(|name| {
			name == url
				|| name
					.strip_prefix("mirror://")
					.and_then(|rest| rest.split_once('/'))
					.is_some_and(|(_, file)| url.ends_with(&format!("/{file}")))
		});
		if by_name {
			return Ok(Verified::Matches {
				from: url.clone(),
				evidence: Evidence::Log,
			});
		}
	}
	// The build does not show that a named address works, so ask those.
	let recursive = matches!(
		attributes.get("outputHashMode").map(String::as_str),
		Some("recursive" | "nar")
	);
	let expected = attributes.get("outputHash").and_then(|hash| {
		let algo = attributes
			.get("outputHashAlgo")
			.and_then(|algo| HashAlgo::try_from(algo.as_str()).ok());
		hash::parse_any(hash, algo, true).ok()
	});
	let mut problems = Vec::new();
	let plain: Vec<&str> = named.iter().copied().filter(|url| is_plain(url)).collect();
	match &expected {
		Some(expected) if !recursive => {
			for url in &plain {
				let mut digest = Digesting::new(expected.algo);
				match download(url, &mut digest) {
					Ok(Some(_)) => {
						let got = digest.finish(expected.algo);
						if got == *expected {
							return Ok(Verified::Matches {
								from: (*url).to_owned(),
								evidence: Evidence::Download,
							});
						}
						problems.push(format!(
							"{url} has other content, {}",
							got.to_string(HashFormat::Sri, true)
						));
					}
					Ok(None) => problems.push(format!(
						"{url} was not compared, as it is larger than {} MiB",
						LARGEST_PROBE >> 20
					)),
					Err(error) => problems.push(format!("{url} failed: {error}")),
				}
			}
		}
		_ => problems.extend(plain.iter().map(|url| {
			format!("{url} was not compared, as the output is not the file as downloaded")
		})),
	}
	if problems.is_empty() {
		problems.push("the derivation names no plain URL to compare with".into());
	}
	let problems = problems.join("; ");
	Ok(match log {
		Ok(Some(from)) => Verified::Mirror {
			from,
			named: problems,
		},
		Ok(None) => Verified::Unproven(format!(
			"its fetcher does not say in the log where it had the content from, and {problems}"
		)),
		Err(error) => Verified::Unproven(format!(
			"the log of the build cannot be read ({error}), and {problems}"
		)),
	})
}

/// The address the fetcher of `drv` used last, by the log of its build that
/// began at `start`. The fetchers of nixpkgs announce each address before they
/// try it.
fn fetched_address(
	args: &Arguments,
	drv: &StorePath,
	start: SystemTime,
) -> Result<Option<String>, String> {
	// A daemon's logs are files on this host too, as for `nix log`.
	let log_dir = super::super::command_store::open(&args.parsed)
		.map(|opened| super::config(&opened).log_dir)
		.map_err(|_| "the store cannot be opened")?;
	let log = super::super::inspection::build_log_in(&log_dir, drv, Some(start))
		.map_err(|_| format!("reading below '{}' failed", log_dir.display()))?
		.ok_or_else(|| format!("this build left none below '{}'", log_dir.display()))?;
	let mut address = None;
	for line in BufReader::new(log).split(b'\n') {
		let line = line.map_err(|error| error.to_string())?;
		let line = String::from_utf8_lossy(&line);
		let line = line.trim_end();
		let found = line.strip_prefix("trying ").or_else(|| {
			// `nix-prefetch-git`: `exporting URL (rev REV) into DIRECTORY`.
			line.strip_prefix("exporting ")?
				.split_once(" (rev ")
				.map(|(url, _)| url)
		});
		if let Some(url) = found.filter(|url| url.contains("://") && !url.contains(' ')) {
			address = Some(url.to_owned());
		}
	}
	Ok(address)
}

/// A writer that hashes what it is given.
struct Digesting(NixHashDigester);

impl Digesting {
	fn new(algo: HashAlgo) -> Self {
		Self(NixHashDigester::new(algo))
	}

	fn finish(self, algo: HashAlgo) -> Hash {
		Hash {
			algo,
			digest: self.0.finalize().digest_as_bytes().to_vec(),
		}
	}
}

impl Write for Digesting {
	fn write(&mut self, data: &[u8]) -> io::Result<usize> {
		self.0.update(data);
		Ok(data.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

/// A writer that gives everything to two writers.
struct Both<A, B>(A, B);

impl<A: Write, B: Write> Write for Both<A, B> {
	fn write(&mut self, data: &[u8]) -> io::Result<usize> {
		self.0.write_all(data)?;
		self.1.write_all(data)?;
		Ok(data.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		self.0.flush()?;
		self.1.flush()
	}
}

/// The hash of the NAR of `path`, which is never held in memory.
fn nar_digest(algo: HashAlgo, path: &Path) -> Option<Hash> {
	let mut digesting = Digesting::new(algo);
	noxi_store::nar::dump_path(&mut digesting, path).ok()?;
	Some(digesting.finish(algo))
}

/// Say which way of hashing the download gives `old`, and whether one does.
fn hash_mode(old: &Hash, attributes: &Attributes) -> (String, bool) {
	let recursive = matches!(
		attributes.get("outputHashMode").map(String::as_str),
		Some("recursive" | "nar")
	);
	let declared = if recursive {
		"the derivation hashes the contents as a file tree (recursive)"
	} else {
		"the derivation hashes the file as downloaded (flat)"
	};
	if old.digest.iter().all(|byte| *byte == 0) {
		return (
			format!(
				"{declared}; the specified hash is the placeholder for an unknown one, which an empty string also stands for"
			),
			true,
		);
	}
	let Some(url) = named(attributes).into_iter().find(|url| is_plain(url)) else {
		return (
			format!(
				"{declared}; what the specified hash is of cannot be established without a plain URL to download"
			),
			false,
		);
	};
	let unknown = |reason: String| {
		(
			format!("{declared}; what the specified hash is of cannot be established: {reason}"),
			false,
		)
	};
	// The download goes to a file as it arrives, hashed on the way.
	let mut file = match tempfile::NamedTempFile::new() {
		Ok(file) => file,
		Err(error) => return unknown(format!("making a temporary file: {error}")),
	};
	let mut flat = Digesting::new(old.algo);
	let length = match download(url, &mut Both(&mut flat, file.as_file_mut())) {
		Ok(Some(length)) => length,
		Ok(None) => {
			return unknown(format!(
				"the download is larger than {} MiB, so it was not hashed in other ways",
				LARGEST_PROBE >> 20
			));
		}
		Err(error) => return unknown(error),
	};
	let mut tried = vec!["the file as downloaded"];
	if flat.finish(old.algo) == *old {
		return (
			format!(
				"{declared}, but the specified hash is of the file as downloaded (flat): it belongs in fetchurl or builtins.fetchurl, or is what nix-prefetch-url prints without --unpack"
			),
			true,
		);
	}
	if nar_digest(old.algo, file.path()).as_ref() == Some(old) {
		return (
			format!(
				"{declared}, but the specified hash is of the download as a file tree of one file (recursive): it is what nix hash path prints for it"
			),
			true,
		);
	}
	tried.push("the file as a tree");
	let mut untried = "";
	let zip = {
		let mut start = [0; 2];
		fs::File::open(file.path())
			.and_then(|mut file| file.read_exact(&mut start))
			.is_ok_and(|()| start == *b"PK")
	};
	if zip && length > LARGEST_ZIP {
		untried =
			"; its unpacked contents were not tried, as it is a ZIP archive larger than 256 MiB";
	} else if let Ok(archive) = fs::File::open(file.path())
		&& let Ok((mount, _)) = noxi_glue::fetch::unpack_file(archive)
	{
		if nar_digest(old.algo, &mount.root).as_ref() == Some(old) {
			return (
				format!(
					"{declared}, but the specified hash is of the unpacked contents (recursive): it belongs in fetchzip, fetchTarball or fetchFromGitHub, or is what nix-prefetch-url prints with --unpack"
				),
				true,
			);
		}
		tried.push("its unpacked contents");
	}
	(
		format!(
			"{declared}; the specified hash is not of {}, so the source has other contents now or the hash was never right{untried}",
			tried.join(", ")
		),
		false,
	)
}

/// Write what `url` holds to `writer`: its length, or nothing if it is
/// longer than [`LARGEST_PROBE`].
fn download(url: &str, writer: &mut dyn Write) -> Result<Option<u64>, String> {
	if let Some(path) = url.strip_prefix("file://") {
		let file = fs::File::open(path).map_err(|e| format!("reading '{path}': {e}"))?;
		let copied = io::copy(&mut file.take(LARGEST_PROBE + 1), writer)
			.map_err(|e| format!("reading '{path}': {e}"))?;
		return Ok((copied <= LARGEST_PROBE).then_some(copied));
	}
	noxi_glue::fetch::http::download_to(url, writer, LARGEST_PROBE).map_err(|e| e.to_string())
}

/// Where the expressions of the installables are, if that is a directory on
/// this machine.
fn source_directory(args: &Arguments) -> Option<PathBuf> {
	let cwd = std::env::current_dir().ok()?;
	if let Some(file) = args.parsed.value("file") {
		let file = fs::canonicalize(cwd.join(file)).ok()?;
		return if file.is_dir() {
			Some(file)
		} else {
			file.parent().map(Path::to_owned)
		};
	}
	if args.parsed.has("expr") {
		return None;
	}
	let operand = args.parsed.operands.first().map_or(".", String::as_str);
	let reference = operand.split(['#', '?']).next()?;
	let path = reference.strip_prefix("path:").unwrap_or(reference);
	let directory = fs::canonicalize(cwd.join(if path.is_empty() { "." } else { path })).ok()?;
	directory
		.ancestors()
		.find(|directory| directory.join("flake.nix").exists())
		.map(Path::to_owned)
}

/// Where `old` is written below `directory`, in any encoding.
fn locate(directory: &Path, attributes: &Attributes, old: &Hash, new: &Hash) -> Vec<Location> {
	// Longer spellings first, so that a prefix is part of what is replaced.
	let mut spellings = Vec::new();
	for (format, prefix) in [
		(HashFormat::Sri, true),
		(HashFormat::Nix32, true),
		(HashFormat::Base16, true),
		(HashFormat::Nix32, false),
		(HashFormat::Base16, false),
		(HashFormat::Base64, false),
	] {
		spellings.push((old.to_string(format, prefix), new.to_string(format, prefix)));
	}
	if let Some(written) = attributes.get("outputHash")
		&& !written.is_empty()
		&& !spellings.iter().any(|(old, _)| old == written)
		&& let Ok((_, format)) = hash::parse_any_returning_format(written, Some(old.algo), true)
	{
		spellings.insert(
			0,
			(
				written.clone(),
				new.to_string(format, written.contains(':')),
			),
		);
	}
	let mut locations = Vec::new();
	let mut pending = vec![directory.to_owned()];
	while let Some(directory) = pending.pop() {
		let Ok(entries) = fs::read_dir(&directory) else {
			continue;
		};
		for entry in entries.flatten() {
			let path = entry.path();
			let name = entry.file_name();
			let name = name.to_string_lossy();
			let Ok(metadata) = entry.metadata() else {
				continue;
			};
			if metadata.is_dir() {
				if !matches!(
					name.as_ref(),
					".git" | ".jj" | ".hg" | "target" | "node_modules"
				) {
					pending.push(path);
				}
				continue;
			}
			let source = [".nix", ".json", ".lock", ".toml", ".yaml", ".yml"]
				.iter()
				.any(|extension| name.ends_with(extension));
			if !source || !metadata.is_file() || metadata.len() > LARGEST_SOURCE {
				continue;
			}
			let Ok(text) = fs::read_to_string(&path) else {
				continue;
			};
			for (index, line) in text.lines().enumerate() {
				let found = spellings
					.iter()
					.find_map(|(old, new)| Some((line.find(old.as_str())?, old, new)));
				if let Some((at, old, new)) = found {
					locations.push(Location {
						file: path.clone(),
						line: index + 1,
						column: line[..at].chars().count() + 1,
						old: old.clone(),
						new: new.clone(),
					});
				}
			}
		}
	}
	locations.sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));
	locations
}

fn source(attributes: &Attributes) -> String {
	["urls", "url", "rev", "tag"]
		.iter()
		.filter_map(|name| {
			Some((
				name,
				attributes.get(*name).filter(|value| !value.is_empty())?,
			))
		})
		.fold((String::new(), false), |(mut text, seen), (name, value)| {
			let url = name.starts_with("url");
			if !(url && seen) {
				if !text.is_empty() {
					text.push(' ');
				}
				if !url {
					text.push_str(name);
					text.push(' ');
				}
				text.push_str(value);
			}
			(text, seen || url)
		})
		.0
}

/// Where a fixed output comes from, for lists of sources.
pub(super) fn source_of(store: &dyn Store, drv: &StorePath) -> Result<String, Failure> {
	let source = attributes(store, drv)?.map(|attributes| source(&attributes));
	Ok(match source {
		Some(source) if !source.is_empty() => source,
		_ => "its derivation does not name a source in an attribute".into(),
	})
}

fn show(item: &Checked, asked: bool, substitutes: bool) {
	println!("{}", item.drv.to_absolute_path());
	let source = source(&item.attributes);
	println!(
		"  source    {}",
		if source.is_empty() {
			"not named by an attribute"
		} else {
			&source
		}
	);
	if let Some(output) = &item.output {
		println!("  output    {}", output.to_absolute_path());
	}
	match &item.origin {
		Origin::Absent if substitutes => {
			println!("  present   no; a build fetches it, or a substituter provides it")
		}
		Origin::Absent => println!("  present   no; a build fetches it"),
		Origin::Same => println!("  present   yes, fetched by this derivation"),
		Origin::SameSource(drv) => println!(
			"  present   yes, fetched from the same source by {}",
			drv.to_absolute_path()
		),
		Origin::Changed(drv, changes) => {
			println!("  present   yes, but fetched from another source; the old content is reused");
			println!("            fetched by {}", drv.to_absolute_path());
			for (name, then, now) in changes {
				let value =
					|value: &Option<String>| value.clone().unwrap_or_else(|| "(not set)".into());
				println!("            {name} was {}", value(then));
				println!("            {}  is  {}", " ".repeat(name.len()), value(now));
			}
			if !asked {
				println!("            --verify fetches it again and compares");
			}
		}
		Origin::Unknown(reason) => {
			println!("  present   yes, and reused; what it was fetched from is unknown: {reason}")
		}
	}
	match &item.verified {
		Verified::Not => {}
		Verified::Matches { from, evidence } => {
			println!(
				"  verified  fetched now from the address the derivation names, and the hash is right"
			);
			println!(
				"            from      {from}{}",
				match evidence {
					Evidence::OnlyAddress => "",
					Evidence::Log => ", as the log of the build says",
					Evidence::Download =>
						", downloaded to compare, as the build does not show that it used it",
				}
			);
		}
		Verified::Mirror { from, named } => {
			println!("  verified  no, a mirror has this content, and the source is not shown to");
			println!("            from      {from}");
			println!("            source    {named}");
		}
		Verified::Unproven(reason) => {
			println!(
				"  verified  not known: the hash is right, but not where the content is from:"
			);
			println!("            {reason}");
		}
		Verified::Failed(error) => {
			println!(
				"  verified  no, fetching failed (substituters and hashed mirrors were not used):"
			);
			for line in error.lines() {
				println!("            {line}");
			}
		}
		Verified::Mismatch {
			specified,
			got,
			mode,
			locations,
			searched,
			..
		} => {
			println!("  verified  no, the source has another hash");
			println!("            specified {specified}");
			println!("            got       {got}");
			println!("  hash      {mode}");
			match (locations.as_slice(), searched) {
				([], Some(directory)) => println!(
					"  written   not found below {}; it may be computed or come from an input",
					directory.display()
				),
				([], None) => println!(
					"  written   unknown: the expression is not from a directory on this machine"
				),
				(locations, _) => {
					if locations.len() > 1 {
						println!(
							"  written   in {}; check which belong to this source",
							plural(locations.len(), "place", "places")
						);
					}
					for location in locations {
						println!(
							"  written   {}:{}:{}",
							location.file.display(),
							location.line,
							location.column
						);
						println!("            replace   {}", location.old);
						println!("            with      {}", location.new);
					}
				}
			}
		}
	}
}

fn to_json(item: &Checked) -> Value {
	let mut value = json!({
		"drvPath": item.drv.to_absolute_path(),
		"output": item.output.as_ref().map(StorePath::to_absolute_path),
		"source": SOURCE
			.iter()
			.filter_map(|name| Some(((*name).to_owned(), json!(item.attributes.get(*name)?))))
			.collect::<serde_json::Map<_, _>>(),
		"origin": item.origin.name(),
		"reusesOldContent": match &item.origin {
			Origin::Changed(..) => json!(true),
			Origin::Unknown(_) => Value::Null,
			_ => json!(false),
		},
	});
	match &item.origin {
		Origin::SameSource(drv) => value["fetchedBy"] = drv.to_absolute_path().into(),
		Origin::Changed(drv, changes) => {
			value["fetchedBy"] = drv.to_absolute_path().into();
			value["changes"] = changes
				.iter()
				.map(|(name, then, now)| json!({"attribute": name, "then": then, "now": now}))
				.collect();
		}
		Origin::Unknown(reason) => value["reason"] = reason.as_str().into(),
		_ => {}
	}
	value["verification"] = match &item.verified {
		Verified::Not => Value::Null,
		Verified::Matches { from, evidence } => json!({
			"result": "matches",
			"fetchedFrom": from,
			"evidence": evidence.name(),
			"substitution": false,
		}),
		Verified::Mirror { from, named } => json!({
			"result": "mirror",
			"fetchedFrom": from,
			"reason": named,
			"substitution": false,
		}),
		Verified::Unproven(reason) => json!({
			"result": "unproven",
			"fetchedFrom": null,
			"reason": reason,
		}),
		Verified::Failed(error) => {
			json!({"result": "failed", "error": error, "substitution": false})
		}
		Verified::Mismatch {
			specified,
			got,
			mode,
			established,
			locations,
			searched,
		} => json!({
			"result": "mismatch",
			"specified": specified,
			"got": got,
			"mode": mode,
			"modeEstablished": established,
			"searched": searched,
			"locations": locations.iter().map(|location| json!({
				"file": location.file,
				"line": location.line,
				"column": location.column,
				"old": location.old,
				"new": location.new,
			})).collect::<Vec<_>>(),
		}),
	};
	value
}
