//! Desktop front-end for noxios-settings.
//!
//! noxios-settings-gui opens the system settings window.
//! The binary is also sudo's askpass
//! helper: a system rebuild runs `sudo -A` with `SUDO_ASKPASS` pointing back
//! here, and sudo starts this program with the password prompt as its only
//! argument.

use std::os::unix::process::CommandExt as _;
use std::process::{Command, ExitCode};

use anyhow::{Context as _, Result};
use clap::Parser as _;
use gpui_kit::component::Root;
use gpui_kit::{
	App, AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size,
};
use noxios_settings_config::{Config, Target};
use noxios_settings_core::rebuild::{ASKPASS_ENV, ASKPASS_LIBRARY_PATH_ENV};
use noxios_settings_core::search::SourceChoice;
use noxios_settings_core::telemetry::{self, Interface, Telemetry};
use noxios_settings_core::{Engine, Escalation, Session};
use tracing_subscriber::EnvFilter;

use crate::app::{self, SettingsApp};
use crate::{askpass, rendering};

#[derive(clap::Parser)]
#[command(
	version = noxios_settings_config::release_version(),
	about = "noxios Settings desktop GUI",
	after_help = "Run noxi settings --help or noxi settings tui from a terminal."
)]
struct Args {
	#[arg(long, short = 't', value_parser = ["home-manager", "hm", "home", "nixos", "system", "nixos-system"])]
	target: Option<String>,
	/// Search this nixpkgs channel instead of the nixpkgs your flake.lock pins.
	#[arg(long, short = 'c')]
	channel: Option<String>,
	/// Start with bundled Lavapipe and skip hardware renderer selection.
	#[arg(long)]
	software_rendering: bool,
}

pub(crate) fn main() -> ExitCode {
	// Before the command line is parsed: sudo passes the prompt text as the
	// only argument, which is no subcommand.
	if std::env::var_os(ASKPASS_ENV).is_some() {
		tracing_subscriber::fmt()
			.with_env_filter(EnvFilter::from_default_env())
			.with_writer(std::io::stderr)
			.init();
		restore_library_path();
		let prompt = std::env::args().nth(1).unwrap_or_default();
		return askpass::run(&prompt);
	}

	let args = Args::parse();
	tracing_subscriber::fmt()
		.with_env_filter(
			EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("error")),
		)
		.with_writer(std::io::stderr)
		.init();
	let result = if args.software_rendering {
		rendering::use_software().and_then(|()| run(args))
	} else {
		run(args)
	};
	match result {
		Ok(()) => ExitCode::SUCCESS,
		Err(error) => {
			eprintln!("noxios-settings-gui: {error:#}");
			ExitCode::FAILURE
		}
	}
}

/// Runs this program again with the `LD_LIBRARY_PATH` sudo stripped, so the
/// password window can load Vulkan and the windowing libraries. The loader
/// only reads the variable at startup, which is why setting it is not enough.
fn restore_library_path() {
	let Some(saved) = std::env::var_os(ASKPASS_LIBRARY_PATH_ENV) else {
		return;
	};
	if std::env::var_os("LD_LIBRARY_PATH").as_ref() == Some(&saved) {
		return;
	}
	let Ok(exe) = std::env::current_exe() else {
		return;
	};
	let error = Command::new(exe)
		.args(std::env::args_os().skip(1))
		.env("LD_LIBRARY_PATH", saved)
		.exec();
	eprintln!("noxios-settings: restarting with the library path failed: {error}");
}

fn run(args: Args) -> Result<()> {
	anyhow::ensure!(
		["WAYLAND_DISPLAY", "DISPLAY"]
			.iter()
			.any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty())),
		"no graphical session is available. Run `noxi settings tui` from this console"
	);
	// gpui drives the window on its own executor; everything in noxios-settings-engine
	// is tokio, so it gets a runtime of its own for the life of the app.
	let runtime = tokio::runtime::Builder::new_multi_thread()
		.enable_all()
		.thread_name("noxios-settings-worker")
		.build()
		.context("starting the async runtime")?;
	let handle = runtime.handle().clone();

	let mut config = Config::load_or_default()?;
	if let Some(target) = args.target {
		config.target = if matches!(target.as_str(), "home-manager" | "hm" | "home") {
			Target::HomeManager
		} else {
			Target::NixosSystem
		};
	}
	let choice = args.channel.map_or(SourceChoice::Locked, |channel| {
		config.channel.clone_from(&channel);
		SourceChoice::Channel(channel)
	});
	let engine = Engine::for_interface(config)?;
	let helper = std::env::current_exe().context("locating the noxios-settings executable")?;
	let notice = telemetry::notice();
	let telemetry = Telemetry::new(Interface::Gui);
	let (session, build_rx) = Session::new(engine);
	let session = session
		.with_telemetry(telemetry)
		.with_runtime(handle.clone())
		.with_escalation(Escalation::Askpass(helper));

	gpui_kit::application()
		.with_assets(gpui_kit::assets::Assets)
		.run(move |cx: &mut App| {
			gpui_kit::init(cx);
			app::bind_keys(cx);
			let bounds = Bounds::centered(None, size(px(1180.), px(760.)), cx);
			cx.spawn(async move |cx| {
				let opened = cx.open_window(
					WindowOptions {
						window_bounds: Some(WindowBounds::Windowed(bounds)),
						app_id: Some("noxios-settings".into()),
						titlebar: Some(TitlebarOptions {
							title: Some("noxios Settings".into()),
							..TitlebarOptions::default()
						}),
						..WindowOptions::default()
					},
					|window, cx| {
						let view = cx.new(|cx| {
							let mut app = SettingsApp::new(session, build_rx, handle, window, cx);
							app.source_choice = choice;
							app.prepare_catalog(cx);
							app
						});
						cx.new(|cx| Root::new(view, window, cx))
					},
				);
				match (opened, notice) {
					(Err(error), _) => {
						rendering::retry_window(&error);
						eprintln!("noxios-settings-gui: opening the window failed: {error:#}");
						std::process::exit(1);
					}
					(Ok(_), None) => telemetry.started(),
					(Ok(window), Some(notice)) => {
						// Only a notice that is on the screen counts as shown.
						if window
							.update(cx, |_, window, cx| app::show_notice(notice, window, cx))
							.is_ok()
						{
							telemetry::acknowledge();
						}
					}
				}
			})
			.detach();
		});

	telemetry.shutdown();
	drop(runtime);
	Ok(())
}
