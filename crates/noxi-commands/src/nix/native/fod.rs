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
use noxi_glue::fetch::http::Download;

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

--verify asks for neither substituters nor hashed mirrors. If the output is the
file as downloaded, it also downloads the addresses the derivation names itself
and compares. Otherwise it can only repeat what the fetcher says in its log.

The exit status is 102 if a hash is wrong, 1 if a source cannot be fetched from
an address its derivation names, also if the fetcher says that another one has
it, 2 if the hash is right but where the content came from is not known, and 0
if the hash is right and the fetcher says it used an address the derivation
names.";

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
		addresses: Vec<Address>,
	},
	/// The hash is right, and the fetcher says that it used `from`, which the
	/// derivation names. Nothing else shows that.
	Reported {
		from: String,
		addresses: Vec<Address>,
	},
	/// The hash is right, and the fetcher says that the content came from
	/// `from`, after the addresses the derivation names failed.
	Mirror {
		from: String,
		addresses: Vec<Address>,
	},
	/// The hash is right, but where the content came from is not known.
	Unproven {
		reason: String,
		addresses: Vec<Address>,
	},
	Mismatch {
		specified: String,
		got: String,
		mode: String,
		/// What the specified hash is of, if that was found out.
		established: bool,
		locations: Vec<Location>,
		searched: Option<PathBuf>,
	},
	/// The build failed.
	Failed(String),
	/// It could not start, as its inputs could not be had.
	NoInputs(String),
}

/// How the address the content came from is known.
#[derive(Clone, Copy, PartialEq)]
enum Evidence {
	/// `builtin:fetchurl` was given nothing else to try.
	OnlyAddress,
	/// It was downloaded once more, by this command, and compared.
	Download,
}

impl Evidence {
	fn name(self) -> &'static str {
		match self {
			Self::OnlyAddress => "only-address",
			Self::Download => "download",
		}
	}
}

/// What this command found out about an address a derivation names.
#[derive(Clone, Copy, PartialEq)]
enum State {
	/// It has the content.
	Verified,
	/// It answered with something else than the output.
	Differs,
	/// It does not answer, or not with a file.
	Failed,
	/// Nothing says what it has.
	NotCompared,
	/// It was not asked, as another one has the content.
	NotTried,
}

impl State {
	fn name(self) -> &'static str {
		match self {
			Self::Verified => "verified",
			Self::Differs => "differs",
			Self::Failed => "failed",
			Self::NotCompared => "not-compared",
			Self::NotTried => "not-tried",
		}
	}
}

struct Address {
	url: String,
	state: State,
	detail: String,
}

impl Address {
	fn new(url: &str, state: State, detail: impl Into<String>) -> Self {
		Self {
			url: url.to_owned(),
			state,
			detail: detail.into(),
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
	} else if any(|v| {
		matches!(
			v,
			Verified::Failed(_) | Verified::NoInputs(_) | Verified::Mirror { .. }
		)
	}) {
		ExitCode::FAILURE
	} else if any(|v| matches!(v, Verified::Unproven { .. })) {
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
							"it was made by another derivation, '{}', and this one does not name its source in an attribute",
							deriver.to_absolute_path()
						))
					} else if changes.is_empty() {
						Origin::SameSource(deriver.clone())
					} else {
						Origin::Changed(deriver.clone(), changes)
					}
				}
				None => Origin::Unknown(format!(
					"it was made by '{}', which is not a fixed-output derivation",
					deriver.to_absolute_path()
				)),
			});
		}
		Some(deriver) => format!(
			"it was made by '{}', which is not in the store any more",
			deriver.to_absolute_path()
		),
		None => "the store does not record what made it".into(),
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
		return Ok(Verified::NoInputs(error.to_string()));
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
		// A daemon may substitute regardless of what its client asks. A check
		// always builds.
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
		if !built && mode == BuildMode::Normal {
			return Ok(Verified::Unproven {
				reason: "the store does not record that it built the output itself, so a substituter may have provided it".into(),
				addresses: Vec::new(),
			});
		}
		// Only a store in this process is sure to have used these settings.
		let direct = derivation.basic.command() == "builtin:fetchurl"
			&& unsubstituted.local_store().is_some();
		return Ok(came_from(args, drv, attributes, direct, start));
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
	let (mode, established) = hash_mode(args, &old, attributes);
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

fn is_recursive(attributes: &Attributes) -> bool {
	matches!(
		attributes.get("outputHashMode").map(String::as_str),
		Some("recursive" | "nar")
	)
}

/// Whether `url` is one of the addresses `mirror`, a `mirror://SITE/FILE`,
/// stands for by the list of mirrors its fetcher is given, or nothing if there
/// is no such list.
fn is_mirror_of(
	args: &Arguments,
	attributes: &Attributes,
	mirror: &str,
	url: &str,
) -> Option<bool> {
	let (site, file) = mirror.strip_prefix("mirror://")?.split_once('/')?;
	// The fetcher sees the variable only if its derivation asks for it.
	let name = format!("NIX_MIRRORS_{site}");
	let given = attributes
		.get("impureEnvVars")
		.filter(|names| names.split_whitespace().any(|listed| listed == name))
		.and_then(|_| std::env::var(&name).ok());
	let listed = || {
		let list = Path::new(attributes.get("mirrorsListFile")?);
		let real = super::super::command_store::open(&args.parsed)
			.map(|opened| super::locations(&opened).0)
			.ok()?;
		let list = list
			.strip_prefix(nix_compat::store_path::store_dir())
			.map_or(list.to_owned(), |rest| real.join(rest));
		let list = fs::read_to_string(list).ok()?;
		// `declare -a _mirror_SITE=(ADDRESS 'ADDRESS'...)`
		let (_, rest) = list.split_once(&format!("_mirror_{site}=("))?;
		Some(rest.split_once(')')?.0.to_owned())
	};
	let sites = given.filter(|sites| !sites.is_empty()).or_else(listed)?;
	Some(sites.split_whitespace().any(|address| {
		url.strip_prefix(address.trim_matches(['\'', '"']))
			.is_some_and(|rest| rest == file)
	}))
}

/// The hash a flat output must have.
fn flat_hash(attributes: &Attributes) -> Option<Hash> {
	if is_recursive(attributes) {
		return None;
	}
	let algo = attributes
		.get("outputHashAlgo")
		.and_then(|algo| HashAlgo::try_from(algo.as_str()).ok());
	hash::parse_any(attributes.get("outputHash")?, algo, true).ok()
}

/// Ask `url` for the file with the hash `expected`.
fn compare(args: &Arguments, url: &str, expected: &Hash) -> Address {
	let mut digest = Digesting::new(expected.algo);
	match download(args, url, &mut digest) {
		Download::Whole(_) => {
			let got = digest.finish(expected.algo);
			if got == *expected {
				Address::new(url, State::Verified, "it has the content now")
			} else {
				Address::new(
					url,
					State::Differs,
					format!(
						"it has another file now, {}",
						got.to_string(HashFormat::Sri, true)
					),
				)
			}
		}
		Download::TooLong => Address::new(
			url,
			State::NotCompared,
			format!(
				"it was not compared, as it is larger than {} MiB",
				LARGEST_PROBE >> 20
			),
		),
		Download::GivenUp(reason) => Address::new(
			url,
			State::NotCompared,
			format!("it was not compared: {reason}"),
		),
		Download::Failed(error) => Address::new(url, State::Failed, format!("it failed: {error}")),
	}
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
) -> Verified {
	if direct && let Some(url) = attributes.get("url") {
		return Verified::Matches {
			from: url.clone(),
			evidence: Evidence::OnlyAddress,
			addresses: vec![Address::new(url, State::Verified, "the build used it")],
		};
	}
	let named = named(attributes);
	let log = announced(args, drv, start);
	let said = log.as_ref().ok().and_then(|urls| urls.last()).cloned();
	// The `mirror://` address the one the fetcher used belongs to, if any.
	let mirror = said.as_ref().and_then(|url| {
		named
			.iter()
			.find(|name| is_mirror_of(args, attributes, name, url) == Some(true))
	});
	let mut addresses = Vec::new();
	let expected = flat_hash(attributes);
	let mut found = None;
	for name in &named {
		let asked = if is_plain(name) {
			Some(*name)
		} else {
			said.as_deref().filter(|_| mirror == Some(name))
		};
		addresses.push(match (asked, &expected) {
			(None, _) => Address::new(
				name,
				State::NotCompared,
				"it is not an address this command can download",
			),
			(Some(_), _) if found.is_some() => {
				Address::new(name, State::NotTried, "it was not tried")
			}
			(Some(_), None) => Address::new(
				name,
				State::NotCompared,
				"it was not compared, as the output is not the file as downloaded",
			),
			(Some(url), Some(expected)) => {
				let mut address = compare(args, url, expected);
				if address.state == State::Verified {
					found = Some(url.to_owned());
				}
				if url != *name {
					address.detail = format!("by its mirror {url}: {}", address.detail);
					address.url = (*name).to_owned();
				}
				address
			}
		});
	}
	if let Some(from) = found {
		return Verified::Matches {
			from,
			evidence: Evidence::Download,
			addresses,
		};
	}
	let unproven = |reason: String, addresses| Verified::Unproven { reason, addresses };
	let from = match (said, log) {
		(Some(from), _) => from,
		(None, Err(error)) => {
			return unproven(
				format!("the log of the build cannot be read ({error})"),
				addresses,
			);
		}
		(None, Ok(_)) if named.is_empty() => {
			return unproven(
				"its fetcher does not say in the log where it had the content from, and the derivation names no address".into(),
				addresses,
			);
		}
		(None, Ok(_)) => {
			return unproven(
				"its fetcher does not say in the log where it had the content from".into(),
				addresses,
			);
		}
	};
	// The build does not check what its fetcher says.
	if let Some(address) = addresses
		.iter()
		.find(|address| address.url == from || mirror == Some(&address.url.as_str()))
	{
		let transformed = attributes
			.get("postFetch")
			.is_some_and(|script| !script.trim().is_empty());
		return match address.state {
			State::Failed => unproven(
				format!("the fetcher says it used {from}, which does not have it now"),
				addresses,
			),
			State::Differs if !transformed => unproven(
				format!(
					"the fetcher says it used {from}, which has another file than the output: the fetcher changed what it downloaded, or had it from elsewhere"
				),
				addresses,
			),
			_ => Verified::Reported { from, addresses },
		};
	}
	// It is not one the derivation names. Whether those are gone is known from
	// asking them, or from the fetcher having gone on after them.
	let before = log_before(args, drv, start, &from);
	let mut gone = !addresses.is_empty();
	for address in &mut addresses {
		let tried = before.iter().any(|url| {
			*url == address.url || is_mirror_of(args, attributes, &address.url, url) == Some(true)
		});
		if tried && address.state == State::NotCompared {
			address.state = State::Failed;
			address.detail = "the fetcher says it tried it and went on".into();
		}
		gone &= tried || address.state == State::Failed;
	}
	if gone {
		return Verified::Mirror { from, addresses };
	}
	let by_mirror = named.iter().any(|name| {
		name.starts_with("mirror://") && is_mirror_of(args, attributes, name, &from).is_none()
	});
	unproven(
		format!(
			"the fetcher says it used {from}, {}",
			if by_mirror {
				"and which addresses the mirror:// one stands for is not known"
			} else {
				"which the derivation does not name"
			}
		),
		addresses,
	)
}

/// The addresses the fetcher of `drv` announced before `last`.
fn log_before(args: &Arguments, drv: &StorePath, start: SystemTime, last: &str) -> Vec<String> {
	let mut urls = announced(args, drv, start).unwrap_or_default();
	urls.truncate(urls.iter().position(|url| url == last).unwrap_or(0));
	urls
}

/// The addresses the fetcher of `drv` says it tried, in their order, by the
/// log of its build that began at `start`. The fetchers of nixpkgs announce
/// each address before they try it.
fn announced(args: &Arguments, drv: &StorePath, start: SystemTime) -> Result<Vec<String>, String> {
	// A daemon's logs are files on this host too, as for `nix log`.
	let log_dir = super::super::command_store::open(&args.parsed)
		.map(|opened| super::config(&opened).log_dir)
		.map_err(|_| "the store cannot be opened")?;
	let log = super::super::inspection::build_log_in(&log_dir, drv, Some(start))
		.map_err(|_| format!("reading below '{}' failed", log_dir.display()))?
		.ok_or_else(|| format!("this build left none below '{}'", log_dir.display()))?;
	let mut addresses = Vec::new();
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
			addresses.push(url.to_owned());
		}
	}
	Ok(addresses)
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

/// Say what `old` is the hash of, and whether that was found out.
fn hash_mode(args: &Arguments, old: &Hash, attributes: &Attributes) -> (String, bool) {
	let recursive = is_recursive(attributes);
	let declared = if recursive {
		"the derivation hashes its output as a file tree (recursive)"
	} else {
		"the derivation hashes its output as one file (flat)"
	};
	if old.digest.iter().all(|byte| *byte == 0) {
		return (
			format!(
				"{declared}; the specified hash is the placeholder for an unknown one, which an empty string also stands for"
			),
			true,
		);
	}
	let urls: Vec<&str> = named(attributes)
		.into_iter()
		.filter(|url| is_plain(url))
		.collect();
	if urls.is_empty() {
		return (
			format!(
				"{declared}; what the specified hash is of cannot be established without a plain URL to download"
			),
			false,
		);
	}
	let mut findings = Vec::new();
	let mut compared = false;
	for url in &urls {
		match probe(args, old, url) {
			Probe::Flat if recursive => {
				return (
					format!(
						"{declared}, but the specified hash is of the file as downloaded (flat): it belongs in fetchurl or builtins.fetchurl, or is what nix-prefetch-url prints without --unpack"
					),
					true,
				);
			}
			Probe::Flat => {
				return (
					format!(
						"{declared}, and {url} still has a file with the specified hash; the fetcher changes what it downloads, and the hash must be of the result, which is the one it got"
					),
					true,
				);
			}
			Probe::Tree if recursive => {
				return (
					format!(
						"{declared}, and {url} still has a file whose tree has the specified hash; the fetcher makes something else of it, and the hash must be of the result, which is the one it got"
					),
					true,
				);
			}
			Probe::Tree => {
				return (
					format!(
						"{declared}, but the specified hash is of the download as a file tree of one file (recursive): it is what nix hash path prints for it"
					),
					true,
				);
			}
			Probe::Unpacked if recursive => {
				return (
					format!(
						"{declared}, and the specified hash is of the unpacked contents (recursive) of {url}; this fetcher does not unpack it, or changes what it unpacked, and the hash must be of the result, which is the one it got"
					),
					true,
				);
			}
			Probe::Unpacked => {
				return (
					format!(
						"{declared}, but the specified hash is of the unpacked contents (recursive): it belongs in fetchzip, fetchTarball or fetchFromGitHub, or is what nix-prefetch-url prints with --unpack"
					),
					true,
				);
			}
			Probe::Other(tried) => {
				compared = true;
				findings.push(format!("not of {tried}, for {url}"));
			}
			Probe::Unknown(reason) => findings.push(format!("not known for {url}: {reason}")),
		}
	}
	(
		format!(
			"{declared}; what the specified hash is of was not established ({}){}",
			findings.join("; "),
			if compared {
				". The source has other contents now, the hash was never right, or the fetcher changes what it downloads"
			} else {
				""
			}
		),
		false,
	)
}

/// What a hash turned out to be of, for one address.
enum Probe {
	/// The file as downloaded.
	Flat,
	/// The file as a tree of one file.
	Tree,
	Unpacked,
	/// None of these.
	Other(String),
	Unknown(String),
}

fn probe(args: &Arguments, old: &Hash, url: &str) -> Probe {
	// The download goes to a file as it arrives, hashed on the way.
	let mut file = match tempfile::NamedTempFile::new() {
		Ok(file) => file,
		Err(error) => return Probe::Unknown(format!("making a temporary file: {error}")),
	};
	let mut flat = Digesting::new(old.algo);
	let length = match download(args, url, &mut Both(&mut flat, file.as_file_mut())) {
		Download::Whole(length) => length,
		Download::TooLong => {
			return Probe::Unknown(format!(
				"it is larger than {} MiB, so it was not hashed",
				LARGEST_PROBE >> 20
			));
		}
		Download::GivenUp(error) | Download::Failed(error) => return Probe::Unknown(error),
	};
	if flat.finish(old.algo) == *old {
		return Probe::Flat;
	}
	if nar_digest(old.algo, file.path()).as_ref() == Some(old) {
		return Probe::Tree;
	}
	let tried = "the file as downloaded, the file as a tree";
	let zip = {
		let mut start = [0; 2];
		fs::File::open(file.path())
			.and_then(|mut file| file.read_exact(&mut start))
			.is_ok_and(|()| start == *b"PK")
	};
	if zip && length > LARGEST_ZIP {
		return Probe::Other(format!(
			"{tried}; its unpacked contents were not tried, as it is a ZIP archive larger than 256 MiB"
		));
	}
	if let Ok(archive) = fs::File::open(file.path())
		&& let Ok((mount, _)) = noxi_glue::fetch::unpack_file(archive)
	{
		if nar_digest(old.algo, &mount.root).as_ref() == Some(old) {
			return Probe::Unpacked;
		}
		return Probe::Other(format!("{tried}, its unpacked contents"));
	}
	Probe::Other(tried.into())
}

/// Write what `url` holds to `writer`, up to [`LARGEST_PROBE`] bytes.
fn download(args: &Arguments, url: &str, writer: &mut dyn Write) -> Download {
	if let Some(path) = url.strip_prefix("file://") {
		let copied = fs::File::open(path)
			.and_then(|file| io::copy(&mut file.take(LARGEST_PROBE + 1), writer));
		return match copied {
			Ok(copied) if copied <= LARGEST_PROBE => Download::Whole(copied),
			Ok(_) => Download::TooLong,
			Err(error) if error.kind() == io::ErrorKind::NotFound => {
				Download::Failed(error.to_string())
			}
			Err(error) => Download::GivenUp(format!("reading it: {error}")),
		};
	}
	let stall = args
		.parsed
		.settings
		.get("stalled-download-timeout")
		.and_then(|seconds| seconds.parse().ok())
		.unwrap_or(300);
	noxi_glue::fetch::http::download_to(
		url,
		writer,
		LARGEST_PROBE,
		(stall != 0).then(|| Duration::from_secs(stall)),
	)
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
	say!(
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
		Origin::Same => println!("  present   yes, made by this derivation, as the store records"),
		Origin::SameSource(drv) => println!(
			"  present   yes, made by {}, which names the same source",
			drv.to_absolute_path()
		),
		Origin::Changed(drv, changes) => {
			println!(
				"  present   yes, but made by a derivation that names another source; the old content is reused"
			);
			println!("            made by {}", drv.to_absolute_path());
			for (name, then, now) in changes {
				let value =
					|value: &Option<String>| value.clone().unwrap_or_else(|| "(not set)".into());
				say!("            {name} was {}", value(then));
				say!("            {}  is  {}", " ".repeat(name.len()), value(now));
			}
			if !asked {
				println!("            --verify fetches it again and compares");
			}
		}
		Origin::Unknown(reason) => {
			say!("  present   yes, and reused; what it was fetched from is unknown: {reason}")
		}
	}
	let others = |addresses: &[Address], but: &str| {
		for address in addresses.iter().filter(|address| address.url != but) {
			say!("            source    {}: {}", address.url, address.detail);
		}
	};
	match &item.verified {
		Verified::Not => {}
		Verified::Matches {
			from,
			evidence,
			addresses,
		} => {
			match evidence {
				Evidence::OnlyAddress => say!(
					"  verified  fetched now from the address the derivation names, and the hash is right"
				),
				Evidence::Download => say!(
					"  verified  the hash is right, and an address the derivation names has this content now"
				),
			}
			say!("            from      {from}");
			others(addresses, from);
		}
		Verified::Reported { from, addresses } => {
			say!("  verified  the hash is right, and the fetcher says it came from");
			say!("            from      {from}");
			others(addresses, "");
		}
		Verified::Mirror { from, addresses } => {
			say!(
				"  verified  no: the hash is right, but the fetcher says it came from another address than the derivation names"
			);
			say!("            from      {from}");
			others(addresses, "");
		}
		Verified::Unproven { reason, addresses } => {
			say!("  verified  not known: the hash is right, but not where the content is from:");
			say!("            {reason}");
			others(addresses, "");
		}
		Verified::Failed(error) => {
			say!(
				"  verified  no, the build that fetches it failed (it was asked to use no substituters and no hashed mirrors):"
			);
			for line in error.lines() {
				say!("            {line}");
			}
		}
		Verified::NoInputs(error) => {
			say!("  verified  not tried, as the inputs of the derivation could not be had:");
			for line in error.lines() {
				say!("            {line}");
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
			say!("  verified  no, what the build fetched has another hash");
			say!("            specified {specified}");
			say!("            got       {got}");
			say!("  hash      {mode}");
			match (locations.as_slice(), searched) {
				([], Some(directory)) => say!(
					"  written   not found in the Nix, JSON, lock, TOML and YAML files below {}; it may be computed or come from an input",
					directory.display()
				),
				([], None) => say!(
					"  written   not looked for: the installables name no directory of expressions on this machine"
				),
				(locations, _) => {
					if locations.len() > 1 {
						say!(
							"  written   in {}; check which belong to this source",
							plural(locations.len(), "place", "places")
						);
					}
					for location in locations {
						say!(
							"  written   {}:{}:{}",
							location.file.display(),
							location.line,
							location.column
						);
						say!("            replace   {}", location.old);
						say!("            with      {}", location.new);
					}
				}
			}
		}
	}
}

fn addresses_json(addresses: &[Address]) -> Vec<Value> {
	addresses
		.iter()
		.map(|address| {
			json!({
				"url": address.url,
				"state": address.state.name(),
				"detail": address.detail,
			})
		})
		.collect()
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
		Verified::Matches {
			from,
			evidence,
			addresses,
		} => json!({
			"result": "matches",
			"fetchedFrom": from,
			"evidence": evidence.name(),
			"addresses": addresses_json(addresses),
			"substitution": false,
		}),
		Verified::Reported { from, addresses } => json!({
			"result": "reported",
			"fetchedFrom": from,
			"evidence": "build-log",
			"addresses": addresses_json(addresses),
			"substitution": false,
		}),
		Verified::Mirror { from, addresses } => json!({
			"result": "mirror",
			"fetchedFrom": from,
			"evidence": "build-log",
			"addresses": addresses_json(addresses),
			"substitution": false,
		}),
		Verified::Unproven { reason, addresses } => json!({
			"result": "unproven",
			"fetchedFrom": null,
			"reason": reason,
			"addresses": addresses_json(addresses),
		}),
		Verified::Failed(error) => {
			json!({"result": "failed", "at": "fetch", "error": error, "substitution": false})
		}
		Verified::NoInputs(error) => {
			json!({"result": "failed", "at": "inputs", "error": error, "substitution": null})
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
