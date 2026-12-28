//! `noxi build-diff`: what a second build of a derivation makes differently.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nix_compat::store_path::StorePath;
use noxi_build::artifact_diff::{self, Builds, Cause, Certainty, Finding, Period};
use noxi_build::local::resolve_derivation;
use noxi_build::replay::Record;
use noxi_build::second_build::{Second, Watch};
use noxi_store::{BuildMode, DerivedPath, Store, ValidPathInfo};
use serde_json::{Value, json};

use super::super::command_store::print_json;
use super::super::expression;
use super::{Arguments, build_dir, now, plural};
use crate::cli::Failure;

pub(super) const USAGE: &str = "Usage: noxi build-diff [--json] [--keep] INSTALLABLE...
       noxi build-diff [--json] --paths FIRST SECOND

Build a derivation again and show what comes out differently, looking inside
archives, compressed files, ELF objects and Python bytecode, and why where
there is evidence. A derivation that was never built is built twice.

  --paths  compare two files or directories instead
  --keep   keep what the second build made, for a closer look
  --json   print JSON

The exit status is 104 if something differs. That two builds are the same does
not show that all are.";

/// The status of CppNix for a build that is not deterministic.
const DIFFERENT: u8 = 104;

/// The comparison of one output.
struct Output {
	name: String,
	path: String,
	/// Why it was not compared, or what differs.
	result: Result<Vec<Finding>, String>,
	kept: Option<PathBuf>,
}

fn period(info: Option<&ValidPathInfo>) -> Option<Period> {
	// A path from elsewhere says when it was copied, not when it was built. A
	// build registers its outputs as it ends, at most a day after it began.
	info.filter(|info| info.ultimate).map(|info| Period {
		start: info.registration_time - 86400,
		end: info.registration_time + 1,
	})
}

pub(super) fn run(mut args: Arguments) -> Result<ExitCode, Failure> {
	let mut outputs = Vec::new();
	if args.has("paths") {
		outputs.push(compare_paths(&args)?);
	} else {
		args.parsed
			.settings
			.set("keep-failed", "true")
			.map_err(|e| e.to_string())?;
		let targets = match expression::targets(&args.parsed)? {
			Ok(targets) => targets,
			Err(code) => return Ok(code),
		};
		let mut derivations = Vec::new();
		for path in &targets.paths {
			match path {
				DerivedPath::Built { drv, .. } => derivations.push(drv.clone()),
				DerivedPath::Opaque(path) if path.name().ends_with(".drv") => {
					derivations.push(path.clone())
				}
				DerivedPath::Opaque(path) => {
					return Err(Failure::Error(format!(
						"'{}' is not a derivation; '--paths' compares two paths",
						path.to_absolute_path()
					)));
				}
			}
		}
		for drv in derivations {
			outputs.extend(rebuild(&args, targets.store.as_ref(), &drv)?);
		}
	}
	report(&args, &outputs)
}

fn compare_paths(args: &Arguments) -> Result<Output, Failure> {
	let [first, second] = args.parsed.operands.as_slice() else {
		return Err(Failure::Usage(
			"'--paths' needs exactly two files or directories".into(),
		));
	};
	let cwd = std::env::current_dir()?;
	let opened = super::super::command_store::open(&args.parsed)?;
	let (real_store, _) = super::locations(&opened);
	let mut periods = [None; 2];
	let mut real = Vec::new();
	for (operand, period_of) in [first, second].into_iter().zip(&mut periods) {
		let path = crate::instantiate::absolute_path(&cwd, Path::new(operand));
		// A result link stands for what it points to; a store path may be
		// elsewhere on disk.
		let store_path = crate::paths::follow_links_to_store_path(&cwd, operand).ok();
		let whole = store_path.filter(|store_path| {
			!path.starts_with(nix_compat::store_path::store_dir())
				|| path == Path::new(&store_path.to_absolute_path())
		});
		match whole {
			Some(store_path) => {
				*period_of = period(opened.store.query_path_info(&store_path)?.as_ref());
				real.push(real_store.join(store_path.to_string()));
			}
			None => real.push(path),
		}
	}
	let builds = Builds {
		periods,
		build_dirs: vec!["/build".into()],
	};
	Ok(Output {
		name: "paths".into(),
		path: format!("{first} and {second}"),
		result: Ok(artifact_diff::compare(&real[0], &real[1], &builds)
			.map_err(|e| Failure::Error(e.to_string()))?),
		kept: None,
	})
}

/// The derivation that was built for `drv`, which is another one if some of
/// its inputs have paths that depend on their contents. Nothing if it is not
/// known.
fn resolved(store: &dyn Store, drv: &StorePath) -> Result<Option<StorePath>, Failure> {
	let derivation = store.read_build_derivation(drv)?;
	if derivation.is_fixed()
		|| derivation.basic.input_derivations().is_empty()
		|| !(derivation.is_deferred()
			|| derivation.is_impure()
			|| derivation.has_floating_outputs()
			|| !derivation.dynamic.is_empty())
	{
		return Ok(Some(drv.clone()));
	}
	let resolved = resolve_derivation(drv, &derivation, |input, _| {
		let known = || -> Result<_, Failure> {
			let Some(input) = resolved(store, input)? else {
				return Ok(None);
			};
			Ok(Some(
				store
					.query_partial_derivation_output_map(&input)?
					.into_iter()
					.filter_map(|(name, path)| Some((name, path?)))
					.collect(),
			))
		};
		Ok(known().ok().flatten())
	});
	Ok(match resolved {
		Ok(Some((path, _))) if store.is_valid_path(&path)? => Some(path),
		_ => None,
	})
}

/// Build `drv` again and compare its outputs.
fn rebuild(args: &Arguments, store: &dyn Store, drv: &StorePath) -> Result<Vec<Output>, Failure> {
	store.build_paths(&[DerivedPath::Built {
		drv: drv.clone(),
		outputs: Default::default(),
	}])?;
	let derivation = store.read_build_derivation(drv)?;
	let uncompared = |reason: &str| -> Vec<Output> {
		derivation
			.basic
			.outputs()
			.names()
			.map(|name| Output {
				name: name.to_string(),
				path: format!("{}^{name}", drv.to_absolute_path()),
				result: Err(reason.to_owned()),
				kept: None,
			})
			.collect()
	};
	if derivation.is_impure() {
		return Ok(uncompared(
			"its derivation is impure, and each build of one is a new output",
		));
	}
	let Some(drv) = &resolved(store, drv)? else {
		return Ok(uncompared(
			"the path of an input depends on its contents, and the derivation that was built with it is not in the store any more",
		));
	};
	let target = [DerivedPath::Built {
		drv: drv.clone(),
		outputs: Default::default(),
	}];
	let mut paths = BTreeMap::new();
	for (name, path) in store.query_partial_derivation_output_map(drv)? {
		let Some(path) = path else {
			return Ok(uncompared("the path of its first build is not known"));
		};
		paths.insert(name, path);
	}
	let mut infos = BTreeMap::new();
	for (name, path) in &paths {
		infos.insert(name.clone(), store.query_path_info(path)?);
	}
	let builds_in = build_dir(&args.parsed)?;
	let (real_store, state_dir) =
		super::locations(&super::super::command_store::open(&args.parsed)?);
	let real = |path: &StorePath| real_store.join(path.to_string());
	let check = |path: &StorePath| {
		let mut name = real(path).into_os_string();
		name.push(".check");
		PathBuf::from(name)
	};
	// A check says nothing of an output whose path depends on its contents:
	// one that differs has another path, and nothing to be compared with.
	let floating = derivation.has_floating_outputs();
	let watch = Watch::start();
	let start = now();
	let result = store.build_paths_with_mode(&target, BuildMode::Check);
	let second = Period {
		start,
		end: now() + 1,
	};
	let fresh = |path: &Path| {
		use std::os::unix::fs::MetadataExt;
		fs::symlink_metadata(path).is_ok_and(|metadata| metadata.ctime() >= start)
	};
	let compare = |name: &String, other: &Path| {
		let builds = Builds {
			periods: [period(infos[name].as_ref()), Some(second)],
			build_dirs: vec![
				args.parsed
					.settings
					.get("sandbox-build-dir")
					.unwrap_or("/build")
					.to_owned(),
				builds_in.to_string_lossy().into_owned(),
			],
		};
		artifact_diff::compare(&real(&paths[name]), other, &builds).map_err(|e| e.to_string())
	};
	let error = match result {
		Ok(()) => {
			let mut outputs = Vec::new();
			for (name, path) in &paths {
				let (result, made) = if !floating {
					// The check compared it, or its hash is given.
					(Ok(Vec::new()), None)
				} else {
					match watch.take(path) {
						Some(Second::Same) => (Ok(Vec::new()), None),
						Some(Second::Kept(made)) => (compare(name, &made), Some(made)),
						Some(Second::Lost(error)) => (
							Err(format!(
								"the second build made another output, which could not be kept: {error}"
							)),
							None,
						),
						None => (
							Err(
								"its path depends on its contents, and the store that built it again does not say which path it got"
									.into(),
							),
							None,
						),
					}
				};
				let kept = args.has("keep");
				if let Some(made) = &made
					&& !kept
					&& noxi_store::delete_path(made).is_err()
				{
					nix_compat::log::logger::warn(&format!(
						"cannot remove what the second build left: {}",
						made.display()
					));
				}
				outputs.push(Output {
					name: name.clone(),
					path: path.to_absolute_path(),
					result,
					kept: made.filter(|_| kept),
				});
			}
			return Ok(outputs);
		}
		Err(error) => error,
	};
	if !paths.values().any(|path| fresh(&check(path))) {
		return Err(error.into());
	}
	// The builder stops at the first output that differs. The others are with
	// the record noxi keeps of a failed build.
	let mut unread = noxi_build::replay::not_kept(&drv.to_absolute_path());
	let record = Record::find(&state_dir, &drv.to_absolute_path())
		.map_err(|error| unread = Some(error.to_string()))
		.unwrap_or_default()
		.records
		.into_iter()
		.find(|record| record.time() as i64 >= start);
	let kept = record.as_ref().map(Record::outputs).unwrap_or_default();
	let mut outputs = Vec::new();
	for (name, path) in &paths {
		let info = infos[name].as_ref();
		let (second_path, result) = if fresh(&check(path)) {
			(Some(check(path)), Ok(()))
		} else {
			match kept.get(name).cloned().flatten() {
				Some(_) if info.is_some_and(|info| info.ca.is_some()) => (
					None,
					Err(
						"its path depends on its contents, and the second build ended at another output before it had one"
							.into(),
					),
				),
				Some(path) => (Some(path), Ok(())),
				None => (
					None,
					Err(match &unread {
						Some(reason) => format!(
							"the second build ended at another output, and what it made of this one was not kept: {reason}"
						),
						None => "the second build ended at another output, and no copy of this one was found".to_owned(),
					}),
				),
			}
		};
		let result =
			result.and_then(|()| compare(name, second_path.as_deref().expect("found above")));
		outputs.push(Output {
			name: name.clone(),
			path: path.to_absolute_path(),
			result,
			kept: second_path.filter(|_| args.has("keep")),
		});
	}
	if !args.has("keep") {
		let mut left = Vec::new();
		for path in paths.values().map(check).filter(|path| fresh(path)) {
			if noxi_store::delete_path(&path).is_err() {
				left.push(path.display().to_string());
			}
		}
		if let Some(record) = record {
			let build = record.directory.join("build");
			let directory = record.directory.display().to_string();
			if record.remove().is_err() {
				left.push(directory);
			} else {
				// The build said it kept the directory for this comparison.
				nix_compat::log::logger::log(
					nix_compat::log::VerbosityLevel::Error,
					&format!(
						"note: removed build directory \"{}\" again; --keep keeps it",
						build.display()
					),
				);
			}
		}
		if !left.is_empty() {
			nix_compat::log::logger::warn(&format!(
				"cannot remove what the second build left: {}",
				left.join(", ")
			));
		}
	}
	Ok(outputs)
}

fn report(args: &Arguments, outputs: &[Output]) -> Result<ExitCode, Failure> {
	let mut causes: BTreeMap<Cause, usize> = BTreeMap::new();
	for finding in outputs
		.iter()
		.filter_map(|output| output.result.as_ref().ok())
		.flatten()
	{
		*causes.entry(finding.cause).or_default() += 1;
	}
	let unknown = outputs.iter().any(|output| output.result.is_err());
	let different = !causes.is_empty();
	if args.has("json") {
		let value = json!({
			// Not known if nothing differs in what could be compared.
			"different": if unknown && !different { Value::Null } else { different.into() },
			"outputs": outputs.iter().map(|output| {
				let mut value = json!({
					"name": output.name,
					"path": output.path,
					"compared": output.result.is_ok(),
					"kept": output.kept,
				});
				match &output.result {
					Ok(findings) => {
						value["identical"] = findings.is_empty().into();
						value["differences"] = findings.iter().map(|finding| json!({
							"path": finding.path,
							"cause": finding.cause.name(),
							"certain": finding.cause != Cause::Unexplained
								&& finding.certainty == Certainty::Certain,
							"detail": finding.detail,
							"first": finding.first,
							"second": finding.second,
						})).collect();
					}
					Err(reason) => {
						value["identical"] = Value::Null;
						value["reason"] = reason.as_str().into();
					}
				}
				value
			}).collect::<Vec<_>>(),
			"causes": causes
				.iter()
				.map(|(cause, count)| (cause.name().to_owned(), json!(count)))
				.collect::<serde_json::Map<_, _>>(),
		});
		print_json(&args.parsed, &value)?;
	} else {
		for (index, output) in outputs.iter().enumerate() {
			if index > 0 {
				println!();
			}
			let findings = match &output.result {
				Ok(findings) => findings,
				Err(reason) => {
					say!("{}  not compared: {reason}", output.path);
					continue;
				}
			};
			if findings.is_empty() {
				say!(
					"{}  the same{}",
					output.path,
					if args.has("paths") {
						" files, contents, links and executable bits"
					} else {
						" in two builds"
					}
				);
				continue;
			}
			say!(
				"{}  {}",
				output.path,
				plural(findings.len(), "difference", "differences")
			);
			if let Some(kept) = &output.kept {
				say!("  second build kept at {}", kept.display());
			}
			let mut sorted: Vec<&Finding> = findings.iter().collect();
			sorted.sort_by_key(|finding| finding.cause);
			for finding in sorted {
				println!();
				say!(
					"  {}{}  {}",
					finding.cause.name(),
					if finding.certainty == Certainty::Likely {
						" (likely)"
					} else {
						""
					},
					finding.path
				);
				say!("    {}", finding.detail);
				if !finding.first.is_empty() || !finding.second.is_empty() {
					say!("    first   {}", finding.first);
					say!("    second  {}", finding.second);
				}
			}
		}
		if different {
			let causes: Vec<String> = causes
				.iter()
				.map(|(cause, count)| format!("{count} {}", cause.name()))
				.collect();
			println!("\nin all: {}", causes.join(", "));
		}
	}
	Ok(if different {
		ExitCode::from(DIFFERENT)
	} else if unknown {
		ExitCode::FAILURE
	} else {
		ExitCode::SUCCESS
	})
}
