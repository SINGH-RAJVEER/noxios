//! `nix-build`, following CppNix 2.35.2's `src/nix/nix-build/nix-build.cc`
//! without its `nix-shell` mode.
//!
//! It accepts `nix-instantiate`'s evaluation arguments plus `--out-link`/`-o`,
//! `--no-out-link`, `--dry-run` and the obsolete `--indirect`,
//! `--add-drv-link` and `--drv-link`, and `--check` and `--repair`. Each derivation found is built for its
//! `outputName`, made a GC root named after the out link, and its output path
//! printed. An argument may also name a store derivation, `PATH.drv!OUTPUT`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use nix_compat::nixcpp::settings::Settings;
use nix_compat::store_path::StorePath;
use noxi_store::{BuildMode, DerivedPath};

use crate::cli::{Failure, print_setting_warnings};
use crate::instantiate::{self, absolute_path};
use crate::paths::{print_missing, select_derivations, take_store_derivations};

/// Run `nix-build` with the arguments after the program name.
pub fn main(settings: Settings, args: Vec<String>) -> Result<ExitCode, Failure> {
	let mut out_link = Some("./result".to_owned());
	let mut dry_run = false;
	let mut mode = BuildMode::Normal;
	let mut unsupported = None;
	let mut options = instantiate::parse_args_with(args, settings, |flag, rest| {
		let value = |rest: &mut dyn Iterator<Item = String>| {
			rest.next()
				.ok_or_else(|| format!("flag '{flag}' requires 1 argument"))
		};
		Some(match flag {
			"--version" => {
				println!("nix-build (Nix) 2.35.2");
				if nix_compat::log::verbosity() > nix_compat::log::VerbosityLevel::Info as u64 {
					let env = |name: &str| std::env::var(name).ok();
					let conf = env("NIX_CONF_DIR").unwrap_or_else(|| "/etc/nix".to_owned());
					let state = env("NIX_STATE_DIR").unwrap_or_else(|| "/nix/var/nix".to_owned());
					let settings = Settings::load(env).unwrap_or_default();
					let values =
						noxi_build::config_values::values(&settings, true).unwrap_or_default();
					println!(
						"System type: {}",
						noxi_build::config_values::text(&values["system"]["value"], "system")
					);
					let platforms = values["extra-platforms"]["value"]
						.as_array()
						.into_iter()
						.flatten()
						.filter_map(serde_json::Value::as_str)
						.collect::<Vec<_>>();
					println!("Additional system types: {}", platforms.join(", "));
					println!("Features: gc, signed-caches");
					println!("System configuration file: {conf}/nix.conf");
					println!(
						"User configuration files: {}",
						nix_compat::nixcpp::settings::user_config_files(&env).join(":")
					);
					println!("Store directory: {}", nix_compat::store_path::store_dir());
					println!("State directory: {state}");
				}
				nix_compat::log::logger::stop();
				std::process::exit(0);
			}
			"--add-drv-link" | "--indirect" => Ok(()),
			"--drv-link" => value(rest).map(drop),
			"--no-out-link" | "--no-link" => {
				out_link = None;
				Ok(())
			}
			"--out-link" | "-o" => value(rest).map(|link| out_link = Some(link)),
			"--dry-run" => {
				dry_run = true;
				Ok(())
			}
			"--help" => crate::cli::show_man_page_or_exit("nix-build"),
			"--check" => {
				mode = BuildMode::Check;
				Ok(())
			}
			"--repair" => {
				mode = BuildMode::Repair;
				Ok(())
			}
			"--run-env" | "--pure" | "--impure" => {
				unsupported = Some(flag.to_owned());
				Ok(())
			}
			"--eval" | "--eval-only" | "--strict" | "--json" | "--xml" | "--add-root"
			| "--find-file" => Err(format!("unrecognised flag '{flag}'")),
			_ => return None,
		})
	})
	.map_err(Failure::Usage)?;
	if let Some(flag) = unsupported {
		return Err(Failure::Error(format!(
			"nix-build {flag} is not supported by noxi yet"
		)));
	}
	print_setting_warnings(&mut options.settings);
	options.repair = mode == BuildMode::Repair;
	options.reuse = true;
	if !options.from_args && options.inputs.is_empty() {
		options.inputs.push(".".to_owned());
	}
	// CppNix opens the store before it looks for store derivations among
	// the arguments, so they are store paths of the store's directory.
	crate::store::configure_store_dir(&crate::store::store_uri(
		options.store.as_deref(),
		&options.settings,
	))?;
	let cwd = std::env::current_dir()?;
	let arguments = if options.from_args {
		Vec::new()
	} else {
		take_store_derivations(&cwd, &mut options.inputs)
	};
	let (store, derivations) = match select_derivations(&options, &cwd, &arguments)? {
		Ok(selected) => selected,
		Err(code) => return Ok(code),
	};

	let paths: Vec<DerivedPath> = derivations
		.iter()
		.map(|(drv, output)| DerivedPath::Built {
			drv: drv.clone(),
			outputs: BTreeSet::from([output.clone()]),
		})
		.collect();
	print_missing(store.as_ref(), &store.query_missing(&paths)?)?;
	if dry_run {
		return Ok(ExitCode::SUCCESS);
	}
	store.build_paths_with_mode(&paths, mode)?;

	// `--no-out-link` makes the roots in a temporary directory that is
	// removed afterwards, as CppNix does.
	let temp = match &out_link {
		Some(_) => None,
		None => Some(tempfile::Builder::new().prefix("nix-build-").tempdir()?),
	};
	let out_link = match (&out_link, &temp) {
		(Some(link), _) => absolute_path(&cwd, Path::new(link)),
		(None, Some(temp)) => temp.path().join("result"),
		(None, None) => unreachable!(),
	};
	let mut counters: BTreeMap<StorePath, usize> = BTreeMap::new();
	let mut out_paths = Vec::new();
	for (drv, output) in &derivations {
		let next = counters.len();
		let counter = *counters.entry(drv.clone()).or_insert(next);
		let mut link = out_link.clone().into_os_string();
		if counter > 0 {
			link.push(format!("-{}", counter + 1));
		}
		if output != "out" {
			link.push(format!("-{output}"));
		}
		let out_path = store
			.known_derivation_outputs(drv)?
			.remove(output)
			.ok_or_else(|| {
				Failure::Error(format!(
					"derivation '{}' does not have an output named '{output}'",
					drv.to_absolute_path()
				))
			})?;
		store.add_perm_root(&out_path, Path::new(&link))?;
		out_paths.push(out_path);
	}
	let mut stdout = io::stdout().lock();
	for path in out_paths {
		writeln!(stdout, "{}", path.to_absolute_path())?;
	}
	Ok(ExitCode::SUCCESS)
}
