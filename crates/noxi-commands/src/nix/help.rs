//! Modern command help from the pinned CppNix manual.
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::process::ExitCode;

use super::{Parsed, args::ALIASES};
use crate::cli::Failure;

pub fn run(parsed: Parsed) -> Result<ExitCode, Failure> {
	if parsed.command == "help-stores" {
		show(&["help-stores"], false)
	} else {
		show(
			&parsed
				.operands
				.iter()
				.map(String::as_str)
				.collect::<Vec<_>>(),
			false,
		)
	}
}

pub(super) fn show_flag(command_path: &str) -> Result<ExitCode, Failure> {
	show(&command_path.split_whitespace().collect::<Vec<_>>(), true)
}

fn show(mut subcommand: &[&str], flag: bool) -> Result<ExitCode, Failure> {
	if let [word] = subcommand
		&& let Some((_, _, replacement)) = ALIASES.iter().find(|(name, _, _)| name == word)
	{
		subcommand = replacement;
	}
	let name = if subcommand.is_empty() {
		// The explicit help command has already consumed the root command
		// operand, so CppNix omits it from that synopsis.
		if flag { "nix" } else { "nix-help-root" }.to_owned()
	} else {
		format!("nix3-{}", subcommand.join("-"))
	};
	// CppNix generates these pages from __dump-cli and renders them with
	// Lowdown. Embed the redirected output and its raw Markdown counterpart
	// so help works without an evaluator, a store, or a reference executable.
	let archive = include_bytes!("help-pages.json.zst");
	let decoded = zstd::stream::decode_all(&archive[..])?;
	let pages: BTreeMap<&str, [std::borrow::Cow<str>; 2]> =
		serde_json::from_slice(&decoded).map_err(|error| Failure::Error(error.to_string()))?;
	let [plain, markdown] = pages.get(name.as_str()).ok_or_else(|| {
		Failure::Usage(format!("Nix has no subcommand '{}'", subcommand.concat()))
	})?;
	let text = if std::env::var("_NIX_TEST_RAW_MARKDOWN").as_deref() == Ok("1") {
		markdown
	} else {
		plain
	};
	io::stdout().lock().write_all(text.as_bytes())?;
	Ok(ExitCode::SUCCESS)
}
