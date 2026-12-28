//! Expand modern Nix shebang arguments before command-line parsing.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use crate::cli::Failure;

pub(super) fn expand(args: Vec<String>) -> Result<(Vec<String>, Option<PathBuf>), Failure> {
	let Some(script) = args.first().filter(|arg| !arg.starts_with('-')) else {
		return Ok((args, None));
	};
	if !Path::new(script).is_file() {
		return Ok((args, None));
	}
	let Ok(file) = File::open(script) else {
		return Ok((args, None));
	};
	let mut reader = BufReader::new(file);
	let mut magic = [0; 2];
	if reader.read_exact(&mut magic).is_err() || magic != *b"#!" {
		return Ok((args, None));
	}
	if noxi_eval::ambient::observer().is_some() {
		let script =
			crate::instantiate::absolute_path(&std::env::current_dir()?, Path::new(script));
		noxi_eval::ambient::reads("read", &script, &std::fs::read(&script));
	}
	let mut lines = reader.split(b'\n');
	let _ = lines.next();
	let mut content = String::new();
	for line in lines {
		let line = line?;
		if !line.first().is_some_and(|c| b"#/\\%@*-(".contains(c)) {
			break;
		}
		let line = String::from_utf8_lossy(&line);
		if let Some(nix) = line
			.trim_end()
			.strip_prefix("#!")
			.and_then(|line| line.trim_start().strip_prefix("nix"))
		{
			if let Some(argument) = nix.strip_prefix(' ').or_else(|| nix.strip_prefix(": ")) {
				content.push_str(argument);
				content.push('\n');
			} else if nix.is_empty() {
				content.push('\n');
			}
		}
	}
	let base = Path::new(script).parent().unwrap_or(Path::new(""));
	let base = crate::instantiate::absolute_path(&std::env::current_dir()?, base);
	let mut expanded = words(&content)?;
	expanded.extend(args);
	Ok((expanded, Some(base)))
}

fn words(mut input: &str) -> Result<Vec<String>, Failure> {
	let mut result = Vec::new();
	let mut unquoted = String::new();
	while let Some(c) = input.chars().next() {
		match c {
			' ' | '\t' | '\r' | '\n' => {
				if !unquoted.is_empty() {
					result.push(std::mem::take(&mut unquoted));
				}
			}
			'`' => {
				let Some(quoted) = input.strip_prefix("``") else {
					return Err(Failure::Error(
						"single backtick is not a supported syntax in the nix shebang.".into(),
					));
				};
				let (word, rest) = quoted_word(quoted)?;
				result.push(word);
				unquoted.clear();
				input = rest;
				continue;
			}
			'$' | '*' | '~' | '<' | '>' | '|' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '\''
			| '"' | '\\' => {
				return Err(Failure::Error(format!(
					"unsupported unquoted character in nix shebang: {c}. Use double backticks to escape?"
				)));
			}
			'#' if unquoted.is_empty() => {
				return Err(Failure::Error(
					"unquoted nix shebang argument cannot start with #. Use double backticks to escape?".into(),
				));
			}
			_ => unquoted.push(c),
		}
		input = &input[c.len_utf8()..];
	}
	if !unquoted.is_empty() {
		result.push(unquoted);
	}
	Ok(result)
}

fn quoted_word(mut input: &str) -> Result<(String, &str), Failure> {
	let mut word = String::new();
	while let Some(index) = input.find('`') {
		let backticks = input[index..].bytes().take_while(|c| *c == b'`').count();
		if backticks == 2 {
			let before = &input[..index];
			word.push_str(before.strip_suffix(' ').unwrap_or(before));
			return Ok((word, &input[index + 2..]));
		}
		// Three or more backticks escape the first and keep the remainder.
		word.push_str(&input[..index]);
		word.push_str(&input[index + usize::from(backticks > 2)..index + backticks]);
		input = &input[index + backticks..];
	}
	Err(Failure::Error(
		"unterminated quoted string in nix shebang".into(),
	))
}
