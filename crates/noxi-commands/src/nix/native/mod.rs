//! Commands of `noxi` that CppNix does not have. They are recognised before
//! the `nix` command line is parsed, so the tables taken from the reference
//! and the output of the commands in them stay as they are.

/// Print one line on standard output, whatever characters names of files,
/// phases and addresses in it have.
macro_rules! say {
	($($argument:tt)*) => {
		println!("{}", $crate::nix::native::plain(&format!($($argument)*)))
	};
}

/// Print one line on standard error, like `say!`.
macro_rules! warn_line {
	($($argument:tt)*) => {
		eprintln!("{}", $crate::nix::native::plain(&format!($($argument)*)))
	};
}

mod ambient;
mod build_load;
mod builders;
mod compare;
mod diff;
mod duplicates;
mod flake_edit;
mod fod;
#[cfg(test)]
mod held;
mod known;
mod liveness;
mod offline;
mod outputs;
mod publish;
mod releases;
mod replay;
mod scratch;
mod seal;
mod trial;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nix_compat::nixcpp::settings::Settings;
use nix_compat::store_path::store_dir;
use noxi_store::LocalStoreConfig;

use super::args::{self, Command, Flag};
use super::{Parsed, Program, ensure_diverted_root};
use crate::cli::{Failure, print_setting_warnings};

/// `text` with control characters written as escapes, so that it is one line
/// and cannot command the terminal.
pub(in crate::nix) fn plain(text: &str) -> String {
	let mut plain = String::with_capacity(text.len());
	for c in text.chars() {
		if c.is_control() && c != '\t' {
			plain.extend(c.escape_default());
		} else {
			plain.push(c);
		}
	}
	plain
}

/// `plain` for a message of several lines, which may have colours.
fn plain_lines(text: &str) -> String {
	let mut shown = String::with_capacity(text.len());
	let mut rest = text;
	while let Some(at) = rest.find(['\n', '\x1b']) {
		shown += &plain(&rest[..at]);
		rest = &rest[at..];
		let colour = rest.strip_prefix("\x1b[").and_then(|codes| {
			let end = codes.find(|c: char| !c.is_ascii_digit() && c != ';')?;
			codes[end..].starts_with('m').then_some(end + 3)
		});
		let length = colour.unwrap_or(1);
		if colour.is_some() || rest.starts_with('\n') {
			shown += &rest[..length];
		} else {
			shown += &plain(&rest[..length]);
		}
		rest = &rest[length..];
	}
	shown + &plain(rest)
}

/// A flag of a native command: its name and what follows it.
#[derive(Clone, Copy, PartialEq)]
enum Takes {
	Nothing,
	Value,
	/// Every remaining argument.
	Rest,
}

struct Native {
	/// The words that select the command.
	words: &'static [&'static str],
	usage: &'static str,
	flags: &'static [(&'static str, Takes)],
	/// Whether the operands are installables, which `nix build`'s evaluation
	/// flags apply to.
	installables: bool,
	run: fn(Arguments) -> Result<ExitCode, Failure>,
}

const COMMANDS: &[Native] = &[
	Native {
		words: &["store", "why-alive"],
		usage: liveness::WHY_ALIVE_USAGE,
		flags: &[("json", Takes::Nothing), ("all", Takes::Nothing)],
		installables: false,
		run: liveness::why_alive,
	},
	Native {
		words: &["store", "reclaim"],
		usage: liveness::RECLAIM_USAGE,
		flags: &[
			("json", Takes::Nothing),
			("all", Takes::Nothing),
			("delete", Takes::Nothing),
			("include-current", Takes::Nothing),
			("include-system", Takes::Nothing),
		],
		installables: false,
		run: liveness::reclaim,
	},
	Native {
		words: &["store", "expire"],
		usage: liveness::expire::EXPIRE_USAGE,
		flags: &[
			("older-than", Takes::Value),
			("match", Takes::Value),
			("generations", Takes::Nothing),
			("keep-latest", Takes::Value),
			("delete", Takes::Nothing),
			("json", Takes::Nothing),
		],
		installables: false,
		run: liveness::expire::expire,
	},
	Native {
		words: &["store", "touch"],
		usage: liveness::expire::TOUCH_USAGE,
		flags: &[],
		installables: false,
		run: liveness::expire::touch,
	},
	Native {
		words: &["inputs", "ambient"],
		usage: ambient::USAGE,
		flags: &[
			("json", Takes::Nothing),
			("key-file", Takes::Value),
			("show-values", Takes::Nothing),
			("project", Takes::Value),
		],
		installables: false,
		run: ambient::record,
	},
	Native {
		words: &["inputs", "compare"],
		usage: compare::USAGE,
		flags: &[("json", Takes::Nothing)],
		installables: false,
		run: compare::run,
	},
	Native {
		words: &["inputs", "duplicates"],
		usage: duplicates::USAGE,
		flags: &[
			("json", Takes::Nothing),
			("flake", Takes::Value),
			("test", Takes::Nothing),
			("all-systems", Takes::Nothing),
			("apply", Takes::Nothing),
			("apply-changed", Takes::Nothing),
		],
		installables: false,
		run: duplicates::run,
	},
	Native {
		words: &["inputs", "releases"],
		usage: releases::USAGE,
		flags: &[
			("json", Takes::Nothing),
			("flake", Takes::Value),
			("migrate", Takes::Nothing),
			("change", Takes::Value),
			("url", Takes::Value),
			("apply", Takes::Nothing),
		],
		installables: false,
		run: releases::run,
	},
	Native {
		words: &["outputs", "show"],
		usage: outputs::SHOW_USAGE,
		flags: &[
			("json", Takes::Nothing),
			("all-systems", Takes::Nothing),
			("legacy", Takes::Nothing),
			("time-limit", Takes::Value),
		],
		installables: false,
		run: outputs::show,
	},
	Native {
		words: &["outputs", "check"],
		usage: outputs::CHECK_USAGE,
		flags: &[
			("json", Takes::Nothing),
			("all-systems", Takes::Nothing),
			("legacy", Takes::Nothing),
			("time-limit", Takes::Value),
			("no-build", Takes::Nothing),
		],
		installables: false,
		run: outputs::check,
	},
	Native {
		words: &["build-diff"],
		usage: diff::USAGE,
		flags: &[
			("json", Takes::Nothing),
			("keep", Takes::Nothing),
			("paths", Takes::Nothing),
		],
		installables: true,
		run: diff::run,
	},
	Native {
		words: &["fod", "check"],
		usage: fod::USAGE,
		flags: &[
			("json", Takes::Nothing),
			("verify", Takes::Nothing),
			("recursive", Takes::Nothing),
		],
		installables: true,
		run: fod::check,
	},
	Native {
		words: &["offline", "check"],
		usage: offline::USAGE,
		flags: &[
			("json", Takes::Nothing),
			("stage", Takes::Nothing),
			("execute", Takes::Nothing),
		],
		installables: false,
		run: offline::check,
	},
	Native {
		words: &["build-replay"],
		usage: replay::USAGE,
		flags: &[
			("json", Takes::Nothing),
			("prune", Takes::Nothing),
			("rerun", Takes::Nothing),
			("builder", Takes::Nothing),
			("phase", Takes::Value),
			("command", Takes::Rest),
		],
		installables: true,
		run: replay::run,
	},
	Native {
		words: &["build-load"],
		usage: build_load::USAGE,
		flags: &[("json", Takes::Nothing), ("history", Takes::Nothing)],
		installables: false,
		run: build_load::run,
	},
	Native {
		words: &["builders", "status"],
		usage: builders::STATUS_USAGE,
		flags: &[("json", Takes::Nothing), ("history", Takes::Nothing)],
		installables: false,
		run: builders::status,
	},
	Native {
		words: &["builders", "drain"],
		usage: builders::DRAIN_USAGE,
		flags: &[("wait", Takes::Nothing)],
		installables: false,
		run: builders::drain,
	},
	Native {
		words: &["builders", "undrain"],
		usage: builders::UNDRAIN_USAGE,
		flags: &[],
		installables: false,
		run: builders::undrain,
	},
	Native {
		words: &["builders", "probe"],
		usage: builders::PROBE_USAGE,
		flags: &[("json", Takes::Nothing), ("limit", Takes::Value)],
		installables: false,
		run: builders::probe,
	},
	Native {
		words: &["builders", "memory"],
		usage: builders::MEMORY_USAGE,
		flags: &[("pass-for", Takes::Value)],
		installables: false,
		run: builders::memory,
	},
	Native {
		words: &["builders", "policy"],
		usage: builders::POLICY_USAGE,
		flags: &[],
		installables: false,
		run: builders::policy,
	},
];

/// The flags of `nix build` that say which installables are meant.
const INSTALLABLE_FLAGS: &[&str] = &[
	"arg",
	"argstr",
	"arg-from-file",
	"arg-from-stdin",
	"expr",
	"file",
	"impure",
	"include",
	"inputs-from",
	"no-registries",
	"no-update-lock-file",
	"no-write-lock-file",
	"override-flake",
	"override-input",
	"reference-lock-file",
];

/// The command line of a native command.
struct Arguments {
	/// The global flags, settings and installables, as `nix build` reads them.
	parsed: Parsed,
	/// The command's own flags.
	own: BTreeMap<&'static str, Vec<String>>,
	/// The other flags as they were given, for commands that run `noxi`.
	globals: Vec<String>,
}

impl Arguments {
	fn has(&self, name: &str) -> bool {
		self.own.contains_key(name)
	}

	/// The value of a flag of the command.
	fn value(&self, name: &str) -> Option<&str> {
		self.own.get(name)?.first().map(String::as_str)
	}
}

fn global_flag(arg: &str) -> Option<&'static Flag> {
	args::lookup_flag::<()>(&[], arg).map(|(flag, _)| flag)
}

/// The native command `args` select, with the position of each of its words.
fn select(args: &[String]) -> Option<(&'static Native, Vec<usize>)> {
	let mut words = Vec::new();
	let mut index = 0;
	while words.len() < 2 && index < args.len() {
		if args[index].starts_with('-') {
			// Flags of the command itself follow all of its words.
			let Some(arity) = global_flag(&args[index]).and_then(|flag| flag.arity) else {
				break;
			};
			index += 1 + arity;
			continue;
		}
		words.push(index);
		index += 1;
	}
	COMMANDS
		.iter()
		.find(|command| {
			words.len() >= command.words.len()
				&& command
					.words
					.iter()
					.zip(&words)
					.all(|(word, index)| *word == args[*index])
		})
		.map(|command| (command, words[..command.words.len()].to_vec()))
}

pub(super) fn handles(args: &[String]) -> bool {
	args.first()
		.is_some_and(|arg| arg == offline::WORKFLOW || arg == ambient::WORKFLOW)
		|| select(args).is_some()
}

pub(super) use ambient::record_settings;

pub(super) fn run(settings: Settings, mut args: Vec<String>) -> Result<ExitCode, Failure> {
	if args.first().is_some_and(|arg| arg == offline::WORKFLOW) {
		return offline::workflow(settings, args);
	}
	if args.first().is_some_and(|arg| arg == ambient::WORKFLOW) {
		return ambient::workflow(settings, args);
	}
	let (command, words) = select(&args).expect("checked by handles");
	for index in words.into_iter().rev() {
		args.remove(index);
	}
	let build = Command::find("build").expect("in the table");
	// The remaining command line, with the command's own flags taken out.
	let mut forwarded = vec!["build".to_owned()];
	let mut operands = Vec::new();
	let mut own = BTreeMap::new();
	let mut args = args.into_iter();
	while let Some(arg) = args.next() {
		if arg == "--" {
			operands.extend(args.by_ref());
			break;
		}
		if !arg.starts_with('-') || arg == "-" {
			operands.push(arg);
			continue;
		}
		if arg == "--help" || arg == "-h" {
			println!("{}", command.usage);
			return Ok(ExitCode::SUCCESS);
		}
		if let Some((name, takes)) = command
			.flags
			.iter()
			.find(|(name, _)| arg.strip_prefix("--") == Some(name))
		{
			let values = match takes {
				Takes::Nothing => Vec::new(),
				Takes::Value => vec![args.next().ok_or_else(|| {
					Failure::Usage(format!("flag '{arg}' requires 1 argument(s)"))
				})?],
				Takes::Rest => {
					let rest: Vec<String> = args.by_ref().collect();
					if rest.is_empty() {
						return Err(Failure::Usage(format!(
							"{arg} requires at least one argument"
						)));
					}
					rest
				}
			};
			own.insert(*name, values);
			continue;
		}
		let flag = global_flag(&arg).or_else(|| {
			args::find_flag(build.flags, &arg)
				.filter(|flag| command.installables && INSTALLABLE_FLAGS.contains(&flag.name))
		});
		// A group of short global flags, such as `-Lv`.
		let group = arg.len() > 2
			&& !arg.starts_with("--")
			&& arg[1..]
				.chars()
				.all(|c| global_flag(&format!("-{c}")).is_some_and(|flag| flag.arity == Some(0)));
		let Some(arity) = flag.map(|flag| flag.arity).or(group.then_some(Some(0))) else {
			return Err(Failure::Usage(format!("unrecognised flag '{arg}'")));
		};
		forwarded.push(arg);
		forwarded.extend(args.by_ref().take(arity.unwrap_or(usize::MAX)));
	}
	let globals = forwarded[1..].to_vec();
	forwarded.push("--".into());
	forwarded.extend(operands);

	let mut program = Program {
		settings,
		command_path: "",
		flags: BTreeMap::new(),
	};
	let mut line = args::parse(&mut program, forwarded)?;
	print_setting_warnings(&mut program.settings);
	let level = line.levels.pop().expect("the build command");
	program.flags.extend(level.handler.flags);
	let mut parsed = Parsed {
		command: level.command.path,
		settings: program.settings,
		flags: program.flags,
		sequence: level.handler.sequence,
		operands: level.handler.operands,
		command_base: None,
	};
	// `offline check` uses no network itself, and its runs of the command
	// decide for themselves.
	if command.words != ["offline", "check"] {
		super::limit_network(
			&mut parsed.settings,
			!parsed.flags.contains_key("offline") && !parsed.flags.contains_key("no-net"),
		);
	}
	noxi_store::narinfo_disk_cache::configure(&parsed.settings);
	ensure_diverted_root(&parsed)?;
	let result = (command.run)(Arguments {
		parsed,
		own,
		globals,
	});
	if !matches!(
		command.words[0],
		"store" | "offline" | "fod" | "build-diff" | "build-replay"
	) {
		return result;
	}
	// Errors name files and addresses too.
	result.map_err(|failure| match failure {
		Failure::Usage(message) => Failure::Usage(plain_lines(&message)),
		Failure::Error(message) => Failure::Error(plain_lines(&message)),
		Failure::Exit(status, message) => Failure::Exit(status, plain_lines(&message)),
	})
}

/// Where the files and the state of a store are on this host.
fn locations(opened: &crate::store::OpenStore) -> (PathBuf, PathBuf) {
	let config = config(opened);
	(config.real_store_dir, config.state_dir)
}

/// The directories of a store on this host.
fn config(opened: &crate::store::OpenStore) -> LocalStoreConfig {
	if let Some(local) = opened.store.local_store() {
		return local.config().clone();
	}
	// A daemon store whose files are below a root has its state there.
	let root = opened.real_store_dir.as_ref().and_then(|real| {
		let root = real.to_str()?.strip_suffix(store_dir())?;
		(!root.is_empty()).then(|| Path::new(root))
	});
	let mut config = root.map_or_else(LocalStoreConfig::system, LocalStoreConfig::with_root);
	if let Some(real) = &opened.real_store_dir {
		config.real_store_dir.clone_from(real);
	}
	config
}

/// Where builds of the store run and failed ones are kept.
fn build_dir(parsed: &Parsed) -> Result<PathBuf, Failure> {
	Ok(match parsed.settings.get("build-dir") {
		Some(directory) if !directory.is_empty() => PathBuf::from(directory),
		_ => locations(&super::command_store::open(parsed)?)
			.1
			.join("builds"),
	})
}

/// Seconds since 1970.
fn now() -> i64 {
	std::time::UNIX_EPOCH
		.elapsed()
		.map_or(0, |time| time.as_secs() as i64)
}

/// `count` with the singular or plural of a word.
fn plural(count: usize, one: &str, many: &str) -> String {
	format!("{count} {}", if count == 1 { one } else { many })
}

fn size(bytes: u64) -> String {
	noxi_store::gc::render_size(bytes as i64, false)
}

/// A time as the local date and minute.
fn local_time(seconds: i64) -> String {
	// SAFETY: `tm` is plain data that `localtime_r` fills in.
	let mut tm: libc::tm = unsafe { std::mem::zeroed() };
	let time = seconds as libc::time_t;
	// SAFETY: both pointers are valid for the call.
	if unsafe { libc::localtime_r(&time, &mut tm) }.is_null() {
		return format!("@{seconds}");
	}
	format!(
		"{:04}-{:02}-{:02} {:02}:{:02}",
		tm.tm_year + 1900,
		tm.tm_mon + 1,
		tm.tm_mday,
		tm.tm_hour,
		tm.tm_min
	)
}
