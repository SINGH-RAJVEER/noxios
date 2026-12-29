//! New-style `nix` commands. Unsupported library operations fail explicitly.
mod archive;
mod args;
mod command_store;
mod completion;
mod config;
mod develop;
mod devenv;
mod edit;
pub mod execution;
mod expression;
mod flake_init;
pub(crate) mod flakes;
mod formatter;
pub mod hash;
mod help;
mod inspection;
mod keys;
mod native;
mod operations;
mod prefetch;
mod profile;
pub(crate) mod pure;
mod registry;
pub(crate) mod repl;
mod search;
mod shebang;
mod store_extra;
mod table;
pub mod target;
mod transfer;
mod upgrade;
mod why;

use crate::cli::{Failure, apply_common_flag, print_setting_warnings};
use nix_compat::nixcpp::settings::Settings;
use std::collections::BTreeMap;
use std::process::ExitCode;

fn unsupported(operation: &str) -> Failure {
	Failure::Error(format!("nix {operation} is not supported by noxi yet"))
}

pub(super) struct Parsed {
	pub command: &'static str,
	pub settings: Settings,
	pub flags: BTreeMap<String, Vec<Vec<String>>>,
	/// The command's own flags in the order they were given.
	pub sequence: Vec<(String, Vec<String>)>,
	pub operands: Vec<String>,
	/// Source argument base directory for commands invoked through a shebang.
	pub command_base: Option<std::path::PathBuf>,
}
impl Parsed {
	pub fn eval_dir(&self) -> std::io::Result<std::path::PathBuf> {
		match &self.command_base {
			Some(path) => Ok(path.clone()),
			None => std::env::current_dir(),
		}
	}

	pub fn has(&self, name: &str) -> bool {
		self.flags.contains_key(name)
	}
	pub fn value(&self, name: &str) -> Option<&str> {
		self.flags.get(name)?.last()?.first().map(String::as_str)
	}
	pub fn unsupported(&self, names: &[&str]) -> Result<(), Failure> {
		for name in names {
			if self.has(name) {
				return Err(unsupported(&format!("{} --{name}", self.command)));
			}
		}
		Ok(())
	}
}
struct Program {
	settings: Settings,
	command_path: &'static str,
	flags: BTreeMap<String, Vec<Vec<String>>>,
}
struct Handler {
	command: &'static str,
	flags: BTreeMap<String, Vec<Vec<String>>>,
	sequence: Vec<(String, Vec<String>)>,
	operands: Vec<String>,
}
impl args::Handler<Program> for Handler {
	fn flag(&mut self, ctx: &mut Program, name: &str, values: Vec<String>) -> Result<(), Failure> {
		match name {
			"recreate-lock-file" => warn(
				"'--recreate-lock-file' is deprecated and will be removed in a future version; use 'nix flake update' instead.",
			),
			"no-registries" => warn("'--no-registries' is deprecated; use '--no-use-registries'"),
			"update-input" => warn(
				"'--update-input' is a deprecated alias for 'flake update' and will be removed in a future version.",
			),
			_ => {}
		}
		hash::check_flag(&ctx.settings, self.command, name, &values)?;
		if name == "pretty" {
			self.flags.remove("no-pretty");
		}
		if name == "no-pretty" {
			self.flags.remove("pretty");
		}
		if name == "no-link" {
			self.flags.remove("out-link");
		}
		if name == "out-link" {
			self.flags.remove("no-link");
		}
		if name == "command" && values.is_empty() {
			return Err(Failure::Usage(
				"--command requires at least one argument".into(),
			));
		}
		if name == "set-env-var" {
			if self
				.flags
				.get("set-env-var")
				.is_some_and(|items| items.iter().any(|v| v[0] == values[0]))
			{
				return Err(Failure::Usage(format!(
					"Duplicate definition of environment variable '{}' with '--set-env-var' is ambiguous",
					values[0]
				)));
			}
			if ["unset-env-var", "unset"]
				.into_iter()
				.filter_map(|key| self.flags.get(key))
				.flatten()
				.any(|v| v[0] == values[0])
			{
				return Err(Failure::Usage(format!(
					"Cannot set environment variable '{}' that is unset with '--unset-env-var'",
					values[0]
				)));
			}
		}
		if matches!(name, "unset-env-var" | "unset")
			&& self
				.flags
				.get("set-env-var")
				.is_some_and(|items| items.iter().any(|v| v[0] == values[0]))
		{
			return Err(Failure::Usage(format!(
				"Cannot unset environment variable '{}' that is set with '--set-env-var'",
				values[0]
			)));
		}
		if name == "impure" {
			ctx.settings
				.set("pure-eval", "false")
				.map_err(|e| e.to_string())?;
		}
		self.sequence.push((name.into(), values.clone()));
		self.flags.entry(name.into()).or_default().push(values);
		Ok(())
	}
	fn args(&mut self, _: &mut Program, _: &str, values: Vec<String>) -> Result<(), Failure> {
		self.operands.extend(values);
		Ok(())
	}
}
impl args::Program for Program {
	type Handler = Handler;
	fn handler(&mut self, command: &'static args::Command) -> Handler {
		self.command_path = command.path;
		noxi_telemetry::process::set_command(command.path);
		Handler {
			command: command.path,
			flags: BTreeMap::new(),
			sequence: Vec::new(),
			operands: Vec::new(),
		}
	}
	fn warn(&mut self, message: &str) {
		warn(message);
	}
	fn global_flag(
		&mut self,
		flag: &'static args::Flag,
		values: Vec<String>,
	) -> Result<(), Failure> {
		match flag.name {
			"help" | "version" => {}
			// These take effect once the whole command line is read.
			"offline" | "no-net" => {}
			"print-build-logs" => nix_compat::log::set_print_build_logs(true),
			"refresh" => {
				// `nix`'s `--refresh` handling in `main.cc`.
				for name in [
					"tarball-ttl",
					"narinfo-cache-negative-ttl",
					"narinfo-cache-positive-ttl",
					"narinfo-cache-meta-ttl",
				] {
					self.settings.set(name, "0").map_err(|e| e.to_string())?;
				}
			}
			_ => apply_setting_flag(&mut self.settings, flag, values.clone())?,
		}
		self.flags.entry(flag.name.into()).or_default().push(values);
		Ok(())
	}
}

/// The global flags of `nix` that the legacy commands do not have.
const NIX_ONLY_FLAGS: &[&str] = &[
	"help",
	"version",
	"offline",
	"no-net",
	"refresh",
	"print-build-logs",
];

fn warn(message: &str) {
	nix_compat::log::logger::warn(message);
}

/// Apply one of `MixCommonArgs`' flags: the logging flags, `--max-jobs`,
/// `--option`, whose invalid values are only warned about, and the flags
/// generated from the settings.
fn apply_setting_flag(
	settings: &mut Settings,
	flag: &'static args::Flag,
	values: Vec<String>,
) -> Result<(), Failure> {
	let canonical = format!("--{}", flag.name);
	let mut iter = values.into_iter();
	if let Some(result) = apply_common_flag(&canonical, &mut iter, settings) {
		return result;
	}
	if flag.name == "option" {
		let (name, value) = (
			iter.next().unwrap_or_default(),
			iter.next().unwrap_or_default(),
		);
		if let Err(error) = settings.set(&name, &value) {
			warn(&error.to_string());
		}
		return Ok(());
	}
	match settings.apply_flag(&canonical, || iter.next()) {
		Some(result) => result.map_err(|e| Failure::Usage(e.to_string())),
		None => Err(unsupported(&canonical)),
	}
}

/// Change the settings that say how to use the network if it is not `wanted`
/// or there is none, as `main.cc` does: those that were not
/// overridden.
fn limit_network(settings: &mut Settings, wanted: bool) {
	if wanted {
		if have_internet() {
			return;
		}
		warn("you don't have Internet access; disabling some network-dependent features");
	}
	let forever = u32::MAX.to_string();
	for (name, value) in [
		("substitute", "false"),
		("tarball-ttl", &forever),
		("filetransfer-retry-attempts", "0"),
		("connect-timeout", "1"),
		("narinfo-cache-meta-ttl", &forever),
	] {
		settings.assume(name, value);
	}
}

fn gate(settings: &Settings, feature: &str) -> Result<(), Failure> {
	if settings.experimental_features().contains(feature) {
		return Ok(());
	}
	Err(Failure::Error(nix_compat::nixcpp::hash::missing_feature(
		feature,
	)))
}

/// `haveInternet`: a non-loopback IPv4 address, a non-loopback and
/// non-link-local IPv6 address, or a proxy variable.
fn have_internet() -> bool {
	let mut addrs: *mut libc::ifaddrs = std::ptr::null_mut();
	// SAFETY: getifaddrs fills in a list that freeifaddrs releases below.
	if unsafe { libc::getifaddrs(&mut addrs) } != 0 {
		return true;
	}
	let mut found = false;
	let mut cursor = addrs;
	while !cursor.is_null() && !found {
		// SAFETY: cursor walks the list getifaddrs returned.
		let ifa = unsafe { &*cursor };
		cursor = ifa.ifa_next;
		if ifa.ifa_addr.is_null() {
			continue;
		}
		// SAFETY: the family says which sockaddr type the address is.
		match i32::from(unsafe { (*ifa.ifa_addr).sa_family }) {
			libc::AF_INET => {
				let addr = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
				found = u32::from_be(addr.sin_addr.s_addr) != libc::INADDR_LOOPBACK;
			}
			libc::AF_INET6 => {
				let addr = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
				let ip = std::net::Ipv6Addr::from(addr.sin6_addr.s6_addr);
				found = !ip.is_loopback() && !ip.is_unicast_link_local();
			}
			_ => {}
		}
	}
	// SAFETY: addrs came from getifaddrs.
	unsafe { libc::freeifaddrs(addrs) };
	// CppNix's upper-case proxy names are empty, so only these count.
	found
		|| ["http_proxy", "https_proxy", "ftp_proxy", "all_proxy"]
			.iter()
			.any(|name| std::env::var_os(name).is_some())
}

/// `NixMultiCommand::run` without a subcommand.
fn requires_subcommand(path: &str) -> Failure {
	let mut names: Vec<&str> = args::Command::subcommands(path).collect();
	names.sort_by_key(|name| format!("{name}`"));
	let list: Vec<String> = names.iter().map(|name| format!("  · {name}")).collect();
	Failure::Usage(format!(
		"nix {path} requires a sub-command. Available sub-commands:\n\n{}",
		list.join("\n")
	))
}

fn supported_flags(command: &str) -> &'static [&'static str] {
	match command {
		"config show" => &["json"],
		"why-depends" => &[
			"all",
			"precise",
			"derivation",
			"expr",
			"file",
			"arg",
			"argstr",
			"include",
			"impure",
		],
		"daemon" => &[
			"stdio",
			"socket-path",
			"force-trusted",
			"force-untrusted",
			"default-trust",
			"process-ops",
		],
		"repl" => &["expr", "file", "impure", "include", "arg", "argstr"],
		"bundle" => &[
			"bundler", "no-link", "out-link", "expr", "file", "impure", "arg", "argstr", "include",
		],
		"upgrade-nix" => &["dry-run", "profile", "nix-store-paths-url"],
		"key generate-secret" => &["key-name"],
		"nar ls" => &[
			"recursive",
			"long",
			"directory",
			"json",
			"pretty",
			"no-pretty",
		],
		"store prefetch-file" => &[
			"executable",
			"expected-hash",
			"hash-type",
			"json",
			"name",
			"pretty",
			"no-pretty",
			"unpack",
		],
		"store sign" => &["key-file", "recursive", "all", "derivation"],
		"store copy-sigs" => &["substituter", "recursive", "all", "derivation"],
		"store copy-log" => &["from", "to"],
		"store make-content-addressed" => &[
			"from",
			"to",
			"json",
			"pretty",
			"no-pretty",
			"recursive",
			"all",
			"derivation",
		],
		"store build-trace info" => &[
			"arg",
			"argstr",
			"expr",
			"file",
			"include",
			"impure",
			"json",
			"pretty",
			"no-pretty",
			"recursive",
			"all",
			"derivation",
		],
		"store repair" | "store dump-path" => &["recursive", "all", "derivation"],
		"profile add" | "profile upgrade" => &[
			"profile", "priority", "expr", "file", "arg", "argstr", "include", "impure", "all",
			"regex", "dry-run",
		],
		"profile list" => &["profile", "json", "pretty", "no-pretty"],
		"profile remove" => &["profile", "all", "regex"],
		"profile history" | "profile diff-closures" => &["profile"],
		"profile rollback" => &["profile", "dry-run", "to"],
		"profile wipe-history" => &["profile", "dry-run", "older-than"],
		"registry add" | "registry remove" | "registry pin" => &["registry"],
		"develop" => &[
			"arg",
			"argstr",
			"expr",
			"file",
			"include",
			"impure",
			"command",
			"ignore-env",
			"ignore-environment",
			"keep-env-var",
			"keep",
			"unset-env-var",
			"unset",
			"set-env-var",
			"profile",
			"phase",
			"unpack",
			"configure",
			"build",
			"check",
			"install",
			"installcheck",
			"redirect",
		],
		"print-dev-env" => &[
			"arg", "argstr", "expr", "file", "include", "impure", "json", "profile", "redirect",
		],
		"derivation add" => &["dry-run"],
		"derivation show" => &[
			"arg",
			"argstr",
			"expr",
			"file",
			"include",
			"impure",
			"recursive",
		],
		"log" => &["arg", "argstr", "expr", "file", "include", "impure"],
		"copy" => &[
			"all",
			"out-link",
			"profile",
			"substitute-on-destination",
			"to",
			"from",
			"no-check-sigs",
			"arg",
			"argstr",
			"expr",
			"file",
			"include",
			"impure",
		],
		"env shell" | "run" => &[
			"arg",
			"argstr",
			"expr",
			"file",
			"include",
			"impure",
			"command",
			"ignore-env",
			"ignore-environment",
			"keep-env-var",
			"keep",
			"unset-env-var",
			"unset",
			"set-env-var",
		],
		"eval" => &[
			"apply",
			"arg",
			"argstr",
			"eval-store",
			"expr",
			"file",
			"include",
			"impure",
			"override-flake",
			"inputs-from",
			"raw",
			"json",
			"pretty",
			"no-pretty",
			"read-only",
			"write-to",
		],
		"build" => &[
			"commit-lock-file",
			"stdin",
			"arg",
			"argstr",
			"eval-store",
			"expr",
			"file",
			"include",
			"impure",
			"override-flake",
			"json",
			"dry-run",
			"no-link",
			"out-link",
			"print-out-paths",
			"profile",
			"rebuild",
			"repair",
		],
		"path-info" => &[
			"derivation",
			"stdin",
			"json",
			"json-format",
			"recursive",
			"size",
			"closure-size",
			"human-readable",
			"sigs",
			"all",
		],
		"store add" | "store add-path" | "store add-file" => {
			&["name", "mode", "hash-algo", "dry-run"]
		}
		"store ls" => &["recursive", "long", "directory", "json"],
		"store delete" => &[
			"recursive",
			"ignore-liveness",
			"skip-alive",
			"skip-live",
			"also-referrers",
		],
		"store gc" => &["dry-run", "max"],
		"store verify" => &["all", "recursive", "no-contents", "no-trust", "sigs-needed"],
		"store info" => &["json", "pretty", "no-pretty"],
		"search" => &[
			"arg",
			"argstr",
			"expr",
			"file",
			"include",
			"impure",
			"json",
			"pretty",
			"no-pretty",
			"exclude",
			"override-input",
			"override-flake",
			"inputs-from",
			"no-registries",
			"no-write-lock-file",
			"no-update-lock-file",
			"reference-lock-file",
			"output-lock-file",
			"recreate-lock-file",
			"update-input",
		],
		// The check evaluates in pure mode unless told otherwise.
		"flake check" => &["impure"],
		"flake metadata" | "flake info" => &["eval-store"],
		"flake init" | "flake new" => &["template"],
		"flake clone" => &["dest"],
		"edit" => &[
			"arg",
			"argstr",
			"expr",
			"file",
			"include",
			"impure",
			"override-input",
			"override-flake",
			"inputs-from",
			"no-registries",
			"no-write-lock-file",
			"no-update-lock-file",
			"reference-lock-file",
			"output-lock-file",
			"recreate-lock-file",
			"update-input",
		],
		"fmt" | "formatter run" | "formatter build" => &[
			"arg",
			"argstr",
			"include",
			"impure",
			"json",
			"pretty",
			"no-pretty",
			"out-link",
			"no-link",
			"override-input",
			"override-flake",
			"inputs-from",
			"no-registries",
			"no-write-lock-file",
			"no-update-lock-file",
			"reference-lock-file",
			"output-lock-file",
			"recreate-lock-file",
			"update-input",
			"expr",
			"file",
		],
		_ => &[],
	}
}

pub fn main(mut settings: Settings, mut args: Vec<String>) -> Result<ExitCode, Failure> {
	// `main.cc` selects the progress bar, without build logs, before
	// parsing; the verbosity is `lvlNotice` when its bar is drawn.
	nix_compat::log::logger::set_log_format(nix_compat::log::logger::LogFormat::Bar);
	if nix_compat::log::logger::is_tty() {
		nix_compat::log::set_verbosity(nix_compat::log::VerbosityLevel::Notice as u64);
	}
	if let Ok(path) = std::env::var("NIX_PATH") {
		settings
			.set("nix-path", &noxi_eval::parse_nix_path(&path).join(" "))
			.map_err(|e| e.to_string())?;
	}
	let mut why = None;
	if settings.native_cli() && std::env::var_os("NIX_GET_COMPLETIONS").is_none() {
		match args.as_slice() {
			_ if args.is_empty() || args == ["--help"] || args == ["-h"] => {
				println!(
					"Usage: noxi <command>\n\nProject commands: flake, develop, print-dev-env, env (up, task)\nPackage commands: build, eval, run, shell, search, package, locate, profile, store, why\nInspection commands: store why-alive, store reclaim, store expire, store touch, build-replay, build-diff, fod check, offline check, build-load, builders\nFlake commands: inputs ambient, inputs compare, inputs duplicates, inputs releases, outputs show, outputs check\nCode commands: lint, names, fix --with, types check, lsp\nSystem commands: system, install, snapshot, settings, telemetry, explain"
				);
				return Ok(ExitCode::SUCCESS);
			}
			[command, ..] if command == "why" => match why::arguments(&mut args)? {
				Some(request) => why = Some(request),
				None => return Ok(ExitCode::SUCCESS),
			},
			_ if native::handles(&args) => return native::run(settings, args),
			[group, action, rest @ ..] if group == "env" => match action.as_str() {
				"init" if rest.is_empty() => return devenv::init(std::path::Path::new(".")),
				"show" | "lock" if rest.is_empty() => {
					return devenv::command(settings, action, rest);
				}
				"update" if rest.iter().all(|arg| !arg.starts_with('-')) => {
					return devenv::command(settings, action, rest);
				}
				"shell"
					if rest.is_empty()
						|| rest
							.first()
							.is_some_and(|arg| arg == "--command" || arg == "-c") =>
				{
					args.splice(..2, ["develop".into()]);
				}
				"up" | "task" => {
					if devenv::discover(&std::env::current_dir()?).is_none() {
						return Err(Failure::Error("could not find devenv.nix".into()));
					}
					// The graph runs inside the development shell, which names it.
					let executable = std::env::current_exe()?;
					let executable = executable
						.to_str()
						.ok_or_else(|| Failure::Error("noxi's path is not UTF-8".into()))?;
					let inner = [
						"develop",
						"--command",
						executable,
						"env",
						"__supervise",
						action.as_str(),
					]
					.map(str::to_owned);
					args.splice(..2, inner);
				}
				"__supervise" => return devenv::supervisor::run(rest),
				_ => {}
			},
			[group, action, rest @ ..]
				if group == "flake"
					&& matches!(action.as_str(), "lock" | "update")
					&& (rest.is_empty()
						|| action == "update" && rest.iter().all(|arg| !arg.starts_with('-')))
					&& devenv::discover(&std::env::current_dir()?).is_some() =>
			{
				return devenv::command(settings, action, rest);
			}
			_ => {}
		}
	}
	let mut program = Program {
		settings,
		command_path: "",
		flags: BTreeMap::new(),
	};
	if let Ok(index) = std::env::var("NIX_GET_COMPLETIONS") {
		return complete(program, args, &index);
	}
	let (args, command_base) = shebang::expand(args)?;
	// CppNix ignores usage errors when help was requested.
	let parsed = match args::parse(&mut program, args) {
		Err(Failure::Usage(_)) if program.flags.contains_key("help") => None,
		parsed => Some(parsed?),
	};
	print_setting_warnings(&mut program.settings);
	if let Some(parsed) = &parsed {
		for feature in &parsed.flag_features {
			gate(&program.settings, feature)?;
		}
	}
	if program.flags.contains_key("help") {
		return help::show_flag(program.command_path);
	}
	let parsed = parsed.expect("parsed without help");
	if program.flags.contains_key("version") {
		if nix_compat::log::verbosity() > nix_compat::log::VerbosityLevel::Info as u64 {
			return Err(unsupported("--version with --verbose"));
		}
		println!("nix (Nix) 2.35.2");
		return Ok(ExitCode::SUCCESS);
	}
	let mut levels = parsed.levels;
	let top = levels
		.first()
		.ok_or_else(|| Failure::Usage("no subcommand specified".into()))?;
	if let Some(feature) = top.command.feature {
		gate(&program.settings, feature)?;
	}
	let network = !program.flags.contains_key("offline") && !program.flags.contains_key("no-net");
	limit_network(&mut program.settings, network);
	let level = levels.pop().expect("a selected command");
	if level.command.is_multi() {
		return Err(requires_subcommand(level.command.path));
	}
	let supported = supported_flags(level.command.path);
	for name in level.handler.flags.keys() {
		// Every command reading `--arg` takes the other automatic arguments.
		let auto_arg = matches!(name.as_str(), "arg-from-file" | "arg-from-stdin")
			&& supported.contains(&"arg");
		if !level.command.path.starts_with("hash ")
			&& !auto_arg
			&& !supported.contains(&name.as_str())
			&& !(matches!(
				level.command.path,
				"eval"
					| "build"
					| "develop"
					| "print-dev-env"
					| "env shell"
					| "run"
					| "profile add"
					| "profile upgrade"
			) && [
				"no-registries",
				"reference-lock-file",
				"output-lock-file",
				"no-write-lock-file",
				"no-update-lock-file",
				"override-input",
				"update-input",
				"recreate-lock-file",
			]
			.contains(&name.as_str()))
			&& !(level.command.path.starts_with("flake ")
				&& [
					"flake",
					"impure",
					"all-systems",
					"commit-lock-file",
					"pretty",
					"no-pretty",
					"inputs-from",
					"override-flake",
					"no-registries",
					"dry-run",
					"to",
					"no-check-sigs",
					"out-link",
					"print-out-paths",
					"legacy",
					"no-build",
					"json",
					"reference-lock-file",
					"output-lock-file",
					"no-write-lock-file",
					"no-update-lock-file",
					"override-input",
					"update-input",
					"recreate-lock-file",
				]
				.contains(&name.as_str()))
		{
			return Err(unsupported(&format!("{} --{name}", level.command.path)));
		}
	}
	let mut flags = program.flags;
	for (name, values) in level.handler.flags {
		flags.insert(name, values);
	}
	let parsed = Parsed {
		command: level.command.path,
		settings: program.settings,
		flags,
		sequence: level.handler.sequence,
		operands: level.handler.operands,
		command_base,
	};
	// The narinfo disk cache reads its lifetimes from the global settings.
	noxi_store::narinfo_disk_cache::configure(&parsed.settings);
	native::record_settings(&parsed.settings);
	if parsed.command.starts_with("hash ") {
		return hash::run(parsed);
	}
	if parsed.command == "config show" {
		return config::show(parsed);
	}
	// Plain `Command`s that never open a store; `nar cat` opens its own.
	if parsed.command.starts_with("nar ") {
		return archive::run(parsed);
	}
	if parsed.command.starts_with("key ") {
		return keys::run(parsed);
	}
	ensure_diverted_root(&parsed)?;
	match parsed.command {
		"help" | "help-stores" => help::run(parsed),
		"why-depends" | "daemon" | "config check" | "repl" | "bundle" => operations::run(parsed),
		"upgrade-nix" => upgrade::run(parsed),
		command if command.starts_with("nar ") => archive::run(parsed),
		command if command.starts_with("key ") => keys::run(parsed),
		"eval" if let Some(request) = why => why::run(parsed, request),
		"eval" => expression::eval(parsed),
		"build" => expression::build(parsed),
		"path-info" => command_store::path_info(parsed),
		"derivation add" => inspection::add(parsed),
		"derivation show" => inspection::show(parsed),
		"log" => inspection::log(parsed),
		"copy" => transfer::copy(parsed),
		"env shell" => execution::shell(parsed),
		"run" => execution::run(parsed),
		"develop" => develop::develop(parsed),
		"print-dev-env" => develop::print_dev_env(parsed),
		"search" => search::run(parsed),
		"fmt" | "formatter run" | "formatter build" => formatter::run(parsed),
		"edit" => edit::run(parsed),
		command if command.starts_with("profile ") => profile::run(parsed),
		command if command.starts_with("registry ") => registry::run(parsed),
		command if command.starts_with("flake ") => flakes::run(parsed),
		command if command.starts_with("store ") => command_store::run(parsed),
		command => Err(unsupported(command)),
	}
}

fn complete(mut program: Program, mut args: Vec<String>, index: &str) -> Result<ExitCode, Failure> {
	let index = index
		.parse::<usize>()
		.ok()
		.and_then(|value| value.checked_sub(1))
		.filter(|value| *value < args.len())
		.ok_or_else(|| Failure::Usage("invalid NIX_GET_COMPLETIONS index".into()))?;
	// `RootArgs::parseCmdline` lowers the verbosity to `lvlError` for
	// completion, which silences the fetchers' notices and warnings too.
	nix_compat::log::set_verbosity(nix_compat::log::VerbosityLevel::Error as u64);
	noxi_flakeref::error::set_notice_handler(|_| {});
	noxi_flakeref::error::set_warning_handler(|_| {});
	let prefix = args.remove(index);
	let settings = program.settings.clone();
	let mut kind = "normal";
	let mut candidates = Vec::new();
	// A completer's error is reported after the completions found before it.
	let mut status = ExitCode::SUCCESS;
	let before = &args[..index];
	let input_flag = before
		.last()
		.is_some_and(|arg| matches!(arg.as_str(), "--override-input" | "--update-input"));
	if input_flag {
		// The completer's argument and the remaining values of its flag are
		// skipped, while all installables before and after it are retained.
		let takes_ref = args.remove(index - 1) == "--override-input";
		if takes_ref && index - 1 < args.len() {
			args.remove(index - 1);
		}
		if let Some(parsed) = completion_command(&mut program, args) {
			status = flakes::complete_inputs(&parsed, &prefix, &mut candidates)?;
		}
	} else if let Ok(parsed) = args::parse_prefix(&mut program, before.to_vec()) {
		let level = parsed.levels.last();
		let command = level.map(|level| level.command);
		if prefix.starts_with('-') {
			candidates = completion::flags(&parsed.levels, &program.settings, &prefix);
		} else if command.is_none_or(args::Command::is_multi) {
			let parent = command.map_or("", |command| command.path);
			candidates.extend(
				args::Command::subcommands(parent)
					.filter(|name| name.starts_with(&prefix))
					.map(|name| (name.to_owned(), String::new())),
			);
		} else if command.is_some_and(|command| {
			matches!(
				command.path,
				"profile remove" | "profile upgrade" | "flake update"
			)
		}) {
			let mut full_program = Program {
				settings,
				command_path: "",
				flags: BTreeMap::new(),
			};
			if let Some(parsed) = completion_command(&mut full_program, args) {
				if parsed.command == "flake update" {
					status = flakes::complete_inputs(&parsed, &prefix, &mut candidates)?;
				} else {
					candidates = profile::complete(&parsed, &prefix)?;
				}
			}
		} else if level.and_then(args::Level::next_arg).is_some_and(|arg| {
			matches!(
				arg.label,
				"installable" | "installables" | "package" | "dependency"
			)
		}) {
			let mut full_program = Program {
				settings,
				command_path: "",
				flags: BTreeMap::new(),
			};
			// The completed word fills its argument, so a command still
			// missing one completes nothing.
			args.insert(index, prefix.clone());
			let parsed = completion_command(&mut full_program, args);
			(kind, candidates) = completion::installable(parsed, &prefix);
		}
	} else if let Some((value_kind, values, missing)) =
		completion::flag_value(&mut program, before, &prefix)
	{
		let given = args.len() - index;
		args.insert(index, prefix.clone());
		args.extend(std::iter::repeat_n(
			String::new(),
			missing.saturating_sub(given),
		));
		if !completion::rejects_line(&settings, args) {
			(kind, candidates) = (value_kind, values);
		}
	}
	candidates.sort();
	candidates.dedup();
	println!("{kind}");
	for (name, description) in candidates {
		println!("{name}\t{description}");
	}
	Ok(status)
}

fn completion_command(program: &mut Program, args: Vec<String>) -> Option<Parsed> {
	let mut parsed = args::parse(program, args).ok()?;
	let level = parsed.levels.pop()?;
	program.flags.extend(level.handler.flags);
	Some(Parsed {
		command: level.command.path,
		settings: program.settings.clone(),
		flags: std::mem::take(&mut program.flags),
		sequence: level.handler.sequence,
		operands: level.handler.operands,
		command_base: None,
	})
}

/// Modern Nix creates a missing diverted root. The shared legacy opener
/// requires one to exist; validate its existing ancestor before creating it.
fn ensure_diverted_root(parsed: &Parsed) -> Result<(), Failure> {
	let uri = crate::store::store_uri(parsed.value("store"), &parsed.settings);
	let Some((scheme, query)) = uri.split_once('?') else {
		return Ok(());
	};
	if !matches!(scheme, "local" | "local://" | "auto") {
		return Ok(());
	}
	if query.split('&').any(|p| p == "read-only=true") {
		return Ok(());
	}
	let Some(root) = query.split('&').find_map(|p| p.strip_prefix("root=")) else {
		return Ok(());
	};
	if root.is_empty() {
		return Ok(());
	}
	// Store parameters are percent-encoded.
	let root = nix_compat::nixcpp::url::percent_decode(root)
		.map_err(|error| Failure::Error(error.to_string()))?;
	let root =
		crate::instantiate::absolute_path(&std::env::current_dir()?, std::path::Path::new(&root));
	if root.exists() {
		return Ok(());
	}
	let ancestor = root
		.ancestors()
		.find(|p| p.exists())
		.ok_or_else(|| Failure::Error("store root has no existing ancestor".into()))?
		.canonicalize()?;
	if root.starts_with("/nix") || ancestor.starts_with("/nix") {
		return Err(Failure::Error(format!(
			"store root '{}' must be a directory outside /nix",
			root.display()
		)));
	}
	std::fs::create_dir_all(root)?;
	Ok(())
}
