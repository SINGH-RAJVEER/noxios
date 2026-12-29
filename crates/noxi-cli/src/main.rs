use std::{env, path::PathBuf, process::ExitCode};

mod locate;
mod package;
mod telemetry;
mod types;

// The mimalloc global allocator is declared once, in `noxi-commands`, which
// this binary links through `noxi-system`.

fn main() -> ExitCode {
	noxi_commands::cli::guarded(run)
}

/// Run a native operation, which does not go through `noxi_commands::cli`.
fn tracked(name: &'static str, command: impl FnOnce() -> ExitCode) -> ExitCode {
	noxi_telemetry::process::begin(name, true);
	let code = command();
	noxi_telemetry::process::finish(noxi_telemetry::process::outcome_of(code));
	code
}

fn run() -> ExitCode {
	noxi_telemetry::usage::set_release(env!("CARGO_PKG_VERSION"));
	if noxi_telemetry::usage::run_sender_if_asked() {
		return ExitCode::SUCCESS;
	}
	if env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("settings")) {
		return settings(env::args_os().skip(2).collect());
	}
	// The native system operations take their own argument vectors.
	let mut native = env::args().skip(1);
	match native.next().as_deref() {
		Some("flake") if env::args().skip(2).any(|arg| arg == "--flake") => {
			let args: Vec<_> = native.collect();
			if matches!(args.first().map(String::as_str), Some("lock" | "update")) {
				return tracked("flake lock", || noxi_system::flake::main(args));
			}
		}
		Some("__noxi_exec_in_store") => {
			return noxi_commands::nix::execution::helper(native.collect());
		}
		Some("system") => {
			return tracked("system", || {
				noxi_system::interruptible(|| noxi_system::rebuild::main(native.collect()))
			});
		}
		Some("snapshot") => {
			return tracked("snapshot", || {
				noxi_system::interruptible(|| noxi_system::snapshot::main(native.collect()))
			});
		}
		Some("install") => {
			return tracked("install", || {
				noxi_system::install::main(
					native.collect(),
					&mut std::io::stdout(),
					&mut std::io::stderr(),
				)
			});
		}
		Some("telemetry") => return telemetry::main(native.collect()),
		Some("explain") => return tracked("explain", || explain(native.collect())),
		Some("locate") => return tracked("locate", || locate::main(native.collect())),
		Some(locate::NIX_ENV) => {
			return noxi_commands::cli::main("nix-env", |settings, args| {
				// The first argument only selected this branch.
				noxi_commands::nix_env::main(settings, args.into_iter().skip(1).collect())
			});
		}
		Some("package") => return tracked("package", || package::main(native.collect())),
		Some("types") => return tracked("types", || types::main(native.collect())),
		Some(command @ ("lint" | "names" | "fix" | "lsp")) => {
			let name = match command {
				"lint" => "lint",
				"names" => "names",
				"fix" => "fix",
				_ => "lsp",
			};
			return tracked(name, || noxi_analysis::main(command, native.collect()));
		}
		_ => {}
	}
	if env::args().skip(1).eq(["--version"]) {
		println!("noxi {} (preview)", env!("CARGO_PKG_VERSION"));
		return ExitCode::SUCCESS;
	}
	noxi_commands::cli::main_native(noxi_commands::nix::main)
}

fn settings(args: Vec<std::ffi::OsString>) -> ExitCode {
	use std::os::unix::process::CommandExt as _;

	let (program, args) = match args.split_first() {
		Some((mode, rest)) if mode == "tui" => ("noxios-settings-tui", rest),
		Some((mode, rest)) if mode == "gui" => ("noxios-settings-gui", rest),
		_ => ("noxios-settings", args.as_slice()),
	};
	let installed = PathBuf::from("/run/current-system/sw/bin").join(program);
	let executable = if installed.is_file() {
		installed
	} else {
		PathBuf::from(program)
	};
	let error = std::process::Command::new(executable).args(args).exec();
	eprintln!("noxi settings: cannot start {program}: {error}");
	ExitCode::FAILURE
}

/// `noxi explain CODE`: the documentation of a diagnostic code.
fn explain(args: Vec<String>) -> ExitCode {
	let [id] = args.as_slice() else {
		eprintln!("usage: noxi explain CODE");
		return ExitCode::from(2);
	};
	match noxi_events::codes::lookup(id) {
		Some(code) => {
			println!("{}: {}\n\n{}", code.id, code.summary, code.explanation);
			ExitCode::SUCCESS
		}
		None => {
			eprintln!("error: no diagnostic code '{id}'");
			ExitCode::FAILURE
		}
	}
}
