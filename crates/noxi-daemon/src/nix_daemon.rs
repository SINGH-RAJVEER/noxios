//! The `nix-daemon` command. The `nix-daemon` executable runs it, and so
//! does `nix` when it is called `nix-daemon`, as CppNix's `nix` is.

use crate::connection::{Trust, process_monitored_connection};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::{DaemonSettings, server};
use nix_compat::nixcpp::settings::Settings;
use noxi_store::LocalStoreConfig;

/// Run `nix-daemon` with this process's arguments.
pub fn main() -> ExitCode {
	noxi_build::recursive::set_server(crate::connection::serve_recursive);
	match run() {
		Ok(()) => ExitCode::SUCCESS,
		Err(error) => {
			eprintln!("error: {error}");
			ExitCode::FAILURE
		}
	}
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
	let mut settings = Settings::load(|name| std::env::var(name).ok())?;
	let mut args = std::env::args().skip(1);
	let mut store_uri = None;
	let mut stdio = false;
	let mut force_trust = None;
	while let Some(arg) = args.next() {
		match arg.as_str() {
			"--store" => {
				store_uri = Some(args.next().ok_or("--store requires an argument")?);
			}
			"--daemon" => {}
			"--stdio" => stdio = true,
			"--force-trusted" | "--force-untrusted" | "--default-trust" => {
				require_feature(&settings, "daemon-trust-override")?;
				force_trust = match arg.as_str() {
					"--force-trusted" => Some(Trust::Trusted),
					"--force-untrusted" => Some(Trust::NotTrusted),
					_ => None,
				};
			}
			"--process-ops" => {
				require_feature(&settings, "mounted-ssh-store")?;
			}

			"--version" => {
				println!("nix-daemon (Nix) 2.35.2");
				return Ok(());
			}
			"--help" => {
				println!(
					"usage: nix-daemon [--daemon | --stdio] [--store STORE] [settings flags]\nNIX_DAEMON_SOCKET_PATH selects the listening Unix socket; systemd may supply listening descriptors."
				);
				return Ok(());
			}
			flag => settings
				.apply_flag(flag, || args.next())
				.ok_or_else(|| format!("unrecognised flag '{flag}'"))??,
		}
	}
	for warning in settings.finish() {
		eprintln!("warning: {warning}");
	}
	let uri = store_uri
		.or_else(|| settings.get("store").map(str::to_owned))
		.or_else(|| std::env::var("NIX_REMOTE").ok())
		.unwrap_or_default();
	let overlay = noxi_store::local_overlay::parse(&uri, &settings)?;
	let config = match &overlay {
		Some(overlay) => overlay.store.clone(),
		None => local_config(&uri)?,
	};
	let socket = std::env::var_os("NIX_DAEMON_SOCKET_PATH")
		.map(PathBuf::from)
		.unwrap_or_else(|| config.state_dir.join("daemon-socket/socket"));
	let mut settings = DaemonSettings::from_config(config, &settings)?;
	settings.force_trust = force_trust;
	settings.overlay = overlay;
	// The build hook is told which store the daemon builds in, and the
	// store's `system-features` are those of its builds.
	if !uri.is_empty()
		&& let Ok(reference) = nix_compat::nixcpp::store_reference::StoreReference::parse(
			&uri,
			&Default::default(),
			&std::env::current_dir()?,
			&mut Vec::new(),
		) {
		settings.build.store_uri = Some(reference.render(true));
		if let Some(features) = reference.params.get("system-features") {
			settings.build.exact_system_features = true;
			settings.build.system_features =
				features.split_whitespace().map(str::to_owned).collect();
		}
	}
	// As `initNix` does, SIGINT, SIGTERM and SIGHUP interrupt the command:
	// a worker for one client stops its builds, as when the client's build
	// hook ends, and the accept loop returns at once.
	noxi_build::interrupt::install();
	if stdio {
		noxi_telemetry::diag::init("noxi-daemon");
		let store = settings.open_store()?;
		let result = process_monitored_connection(
			std::io::stdin(),
			std::io::stdout(),
			libc::STDIN_FILENO,
			&store,
			&settings,
			force_trust.unwrap_or(Trust::Trusted),
		);
		noxi_telemetry::diag::finish();
		result?;
	} else {
		// This process only forks workers, each of which records for itself.
		noxi_telemetry::process::abandon();
		let listeners = server::listeners(&socket)?;
		// `daemonLoop` serves from the root directory.
		std::env::set_current_dir("/")?;
		server::serve_listeners(listeners, &settings)?;
	}
	Ok(())
}

fn require_feature(settings: &Settings, feature: &str) -> Result<(), Box<dyn std::error::Error>> {
	if !settings.experimental_features().contains(feature) {
		return Err(format!("experimental Nix feature '{feature}' is disabled; add '--extra-experimental-features {feature}' to enable it").into());
	}
	Ok(())
}

fn local_config(uri: &str) -> Result<LocalStoreConfig, Box<dyn std::error::Error>> {
	use nix_compat::nixcpp::store_reference::{StoreReference, Variant};
	let reference = StoreReference::parse(
		uri,
		&Default::default(),
		&std::env::current_dir()?,
		&mut Vec::new(),
	)?;
	let authority_root = match &reference.variant {
		Variant::Auto | Variant::Local => None,
		Variant::Specified { scheme, authority } if scheme == "local" && authority.is_empty() => {
			None
		}
		Variant::Specified { scheme, authority } if scheme == "local" => {
			Some(nix_compat::nixcpp::url::percent_decode(authority)?)
		}
		_ => return Err(format!("daemon backing store '{uri}' is not supported").into()),
	};
	if let Some(dir) = reference.params.get("store") {
		nix_compat::store_path::configure_store_dir(dir)?;
	}
	let root = reference.params.get("root").or(authority_root.as_ref());
	let mut config = match root.filter(|root| !root.is_empty() && *root != "/") {
		Some(root) => LocalStoreConfig::diverted(Path::new(root))?,
		None => LocalStoreConfig::system(),
	};
	if let Some(real) = reference.params.get("real") {
		config.real_store_dir = std::path::absolute(real)?;
	}
	Ok(config)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn default_store_uses_system_paths_without_opening_it() {
		for uri in ["", "auto", "local", "local?root=/"] {
			let config = local_config(uri).unwrap();
			assert_eq!(config.real_store_dir, Path::new("/nix/store"));
			assert_eq!(
				config.state_dir,
				std::env::var_os("NIX_STATE_DIR")
					.map(PathBuf::from)
					.unwrap_or_else(|| PathBuf::from("/nix/var/nix"))
			);
		}
	}
}
