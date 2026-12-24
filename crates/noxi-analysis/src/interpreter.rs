//! Which program runs the code in a Nix string.
//!
//! The first of these that says something decides, from the string outwards:
//! the `#!` line, the extension of the file's name, and the name of the
//! attribute or function that gets the string. Only names that are known to
//! hold shell code count as such: `javascript`, `testScript` and `transcript`
//! do not.

use noxi_eval::syntax::ast::{self, AstNode, HasEntry};

use crate::scope::{call, static_attr};

/// What runs the code in a string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Context {
	/// A derivation's builder: a phase or hook, or `runCommand`. The
	/// derivation's attributes and outputs are shell variables.
	Builder,
	/// A shell script that does not run in a builder.
	Script,
	/// Another language.
	Foreign,
	/// Nothing says what it is.
	Other,
}

/// The language of a file with this extension, if that is known.
fn extension(name: &str) -> Option<Context> {
	let name = name.trim_matches(['"', '\'']);
	let (_, extension) = name.rsplit_once('.')?;
	match extension {
		"sh" | "bash" | "dash" | "ksh" | "zsh" | "envrc" => Some(Context::Script),
		// Not data such as YAML, which may be meant for `envsubst`.
		"js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "tsx" | "coffee" | "py" | "pl" | "pm"
		| "rb" | "lua" | "php" | "tcl" | "exp" | "awk" | "sed" | "jq" | "sql" | "fish" | "nu"
		| "elv" | "ps1" | "xsh" | "R" | "jl" | "hs" | "ml" | "scm" | "rkt" | "el" | "lisp"
		| "clj" | "ex" | "exs" | "erl" | "go" | "rs" | "c" | "h" | "cc" | "cpp" | "hpp"
		| "java" | "kt" | "kts" | "scala" | "groovy" | "gradle" | "cs" | "swift" | "zig"
		| "nim" | "nix" | "vim" | "ps" | "cmake" | "tf" | "applescript" => Some(Context::Foreign),
		_ => None,
	}
}

fn is_shell(program: &str) -> bool {
	matches!(
		program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.' || c == '-'),
		"sh" | "bash" | "dash" | "ash" | "ksh" | "mksh" | "zsh" | "rbash" | "busybox"
	)
}

/// What the `#!` line of a string says.
fn shebang(string: ast::Str<'_>) -> Option<Context> {
	// The first lines as they are written, with the interpolations in them.
	let text = string.text();
	let text = text
		.strip_prefix("''")
		.or_else(|| text.strip_prefix('"'))?
		.trim_start();
	let mut lines = text.split('\n');
	let line = lines.next()?.strip_prefix("#!")?;
	let named = |word: &str| {
		// `${pkgs.nodejs}/bin/node`, `${runtimeShell}`, `${lib.getExe bash}`
		let word = word.trim_end_matches(['"', '\'', '}', ')']);
		word.rsplit(['/', '.', ' ', '{', '(', '"'])
			.next()
			.unwrap_or_default()
			.to_owned()
	};
	let words = words(line);
	let mut rest = words.iter().map(String::as_str);
	let mut word = rest.next()?;
	if named(word) == "env" {
		word = rest.find(|word| !word.starts_with('-') && !word.contains('='))?;
	}
	let mut program = named(word);
	if program == "nix-shell" || program == "nix" {
		// `#! nix-shell -i python3 -p ...`, `#! nix shell ... --command sh`
		let options: Vec<&str> = line
			.split_whitespace()
			.chain(
				lines
					.map_while(|line| line.trim_start().strip_prefix("#!"))
					.flat_map(str::split_whitespace),
			)
			.collect();
		let chosen = options
			.iter()
			.position(|word| matches!(*word, "-i" | "--command" | "-c" | "--interpreter"))
			.and_then(|at| options.get(at + 1));
		program = match chosen {
			Some(word) => named(word),
			None if program == "nix-shell" => "bash".to_owned(),
			None => return Some(Context::Other),
		};
	}
	if is_shell(&program) || program.ends_with("shell") || program.ends_with("Shell") {
		return Some(Context::Script);
	}
	// `#!${interpreter}` can be anything.
	Some(match word.ends_with('}') && !word.contains("getExe") {
		true => Context::Other,
		false => Context::Foreign,
	})
}

/// The words of a line; an interpolation is part of one.
fn words(line: &str) -> Vec<String> {
	let mut words = vec![String::new()];
	let mut depth = 0;
	for c in line.trim().chars() {
		match c {
			'{' => depth += 1,
			'}' => depth -= 1,
			_ => {}
		}
		if c.is_whitespace() && depth <= 0 {
			words.push(String::new());
		} else if let Some(word) = words.last_mut() {
			word.push(c);
		}
	}
	words.retain(|word| !word.is_empty());
	words
}

/// Words before `Script` that name another language, or a use that has one.
const FOREIGN_SCRIPTS: &[&str] = &[
	"action", "apple", "coffee", "elm", "fish", "ghost", "initial", "java", "js", "live", "lua",
	"node", "perl", "php", "post", "pure", "python", "re", "ruby", "sql", "test", "type", "user",
	"vim",
];

/// Whether an attribute holds a shell script, or several: `script`,
/// `startScript`, `start-script`, `activationScripts.name`.
fn is_script(name: &str) -> bool {
	let name = name.trim_matches('"');
	let stem = name.strip_suffix('s').unwrap_or(name);
	let Some(stem) = (match stem {
		"script" => Some(""),
		_ => ["Script", "-script", "_script"]
			.iter()
			.find_map(|suffix| stem.strip_suffix(suffix)),
	}) else {
		return false;
	};
	// The last word: `nixosTest` ends in `test`.
	let word = stem
		.rfind(|c: char| c.is_ascii_uppercase() || c == '-' || c == '_')
		.map_or(stem, |at| &stem[at..])
		.trim_start_matches(['-', '_'])
		.to_ascii_lowercase();
	!FOREIGN_SCRIPTS.contains(&word.as_str())
}

/// The code that an attribute with this path holds; `None` for `text`, which
/// is code or not depending on what it is part of.
fn attribute(path: &[&str]) -> Option<Context> {
	let name = path.last().copied().unwrap_or_default();
	if name.ends_with("Phase") || name.ends_with("Hook") || name == "buildCommand" {
		return Some(Context::Builder);
	}
	// `preFixup`, `postInstall`, but not `prefix`, `postgresql` or
	// `postScript`.
	let phase = |prefix: &str| {
		name.strip_prefix(prefix)
			.is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_uppercase()))
	};
	if (phase("pre") || phase("post")) && !name.starts_with("postScript") {
		return Some(Context::Builder);
	}
	let command = |name: &str| {
		matches!(name, "command" | "commands")
			|| name.ends_with("Command")
			|| name.ends_with("Commands")
	};
	if path.iter().any(|name| is_script(name)) || command(name) {
		return Some(Context::Script);
	}
	(name != "text").then_some(Context::Other)
}

/// The value of a string without interpolations.
fn literal(expr: ast::Expr<'_>) -> Option<&str> {
	match crate::eval::strip_parens(expr) {
		ast::Expr::Str(string) => {
			let text = string.text();
			(!text.contains("${")).then(|| text.trim_matches(['"', '\'']))
		}
		_ => None,
	}
}

/// What the name of a file that `set` describes says: `{ name = "x.js"; text
/// = ...; }`.
fn described(set: ast::AttrSet<'_>) -> Option<Context> {
	set.entries().find_map(|entry| {
		let ast::Entry::AttrpathValue(binding) = entry else {
			return None;
		};
		let name = binding.attrpath()?;
		if !matches!(name.text(), "name" | "destination" | "target") {
			return None;
		}
		extension(literal(binding.value()?)?)
	})
}

/// What a function does with a string it gets: `None` if that says nothing.
fn function(name: &str, arguments: &[ast::Expr<'_>], text: bool) -> Option<Context> {
	if name.starts_with("runCommand") {
		return (!text).then_some(Context::Builder);
	}
	if name == "writeShellApplication" {
		return Some(Context::Script);
	}
	if !name.starts_with("write") && name != "toFile" {
		return None;
	}
	if let Some(found) = arguments
		.first()
		.and_then(|argument| literal(*argument))
		.and_then(extension)
	{
		return Some(found);
	}
	let shell = ["writeShellScript", "writeScript", "writeBash", "writeDash"]
		.iter()
		.any(|prefix| name.starts_with(prefix));
	// `writeText`, `writers.writePython3` and the like: a file of its own.
	Some(match shell {
		true => Context::Script,
		false => Context::Other,
	})
}

/// What runs the code in `string`.
pub fn context(string: ast::Str<'_>) -> Context {
	if let Some(found) = shebang(string) {
		return found;
	}
	let mut text = false;
	let mut current = string.any().parent();
	while let Some(parent) = current {
		if let Some(found) = parent.cast::<ast::Str>().and_then(shebang) {
			return found;
		}
		if let Some(binding) = parent.cast::<ast::AttrpathValue>() {
			let path: Vec<&str> = binding
				.attrpath()
				.into_iter()
				.flat_map(|path| path.attrs())
				.map(|attr| attr.text())
				.collect();
			// `etc."x.js".text`, `{ name = "x.js"; text = ...; }`
			let named = match path.as_slice() {
				[.., file, "text"] => extension(file),
				["text"] => parent
					.parent()
					.and_then(|set| set.cast::<ast::AttrSet>())
					.and_then(described),
				[.., file] => extension(file),
				[] => None,
			};
			if let Some(found) = named.or_else(|| attribute(&path)) {
				return found;
			}
			text = true;
		}
		if let Some(apply) = parent.cast::<ast::Apply>()
			&& let (Some(name), arguments) = call(apply)
			&& let Some(found) = function(name, &arguments, text)
		{
			return found;
		}
		if parent.cast::<ast::Lambda>().is_some() || parent.cast::<ast::LetIn>().is_some() {
			return Context::Other;
		}
		current = parent.parent();
	}
	Context::Other
}

/// Whether a `systemd` service in `set` may get the variable `name` from
/// `serviceConfig`.
pub fn service_sets(set: ast::AttrSet<'_>, name: &str) -> bool {
	fn sets(key: &str, value: Option<ast::Expr<'_>>, name: &str) -> bool {
		match key {
			"EnvironmentFile" | "PassEnvironment" => true,
			"Environment" => value.is_none_or(|value| {
				value.text().contains(&format!("{name}="))
					|| value.any().descendants().any(|node| {
						node.cast::<ast::Ident>().is_some()
							|| node.cast::<ast::Interpol>().is_some()
					})
			}),
			_ => false,
		}
	}
	set.entries().any(|entry| {
		let binding = match entry {
			ast::Entry::AttrpathValue(binding) => binding,
			ast::Entry::Inherit(inherit) => {
				return inherit
					.attrs()
					.any(|attr| static_attr(&attr).as_deref() == Some("serviceConfig"));
			}
		};
		let path: Vec<ast::Attr<'_>> = binding
			.attrpath()
			.into_iter()
			.flat_map(|path| path.attrs())
			.collect();
		let Some(at) = path
			.iter()
			.position(|attr| static_attr(attr).as_deref() == Some("serviceConfig"))
		else {
			return false;
		};
		if let Some(key) = path.get(at + 1) {
			return static_attr(key).is_none_or(|key| sets(&key, binding.value(), name));
		}
		// Settings that are not written out here can have any name.
		let Some(ast::Expr::AttrSet(settings)) = binding.value().map(crate::eval::strip_parens)
		else {
			return true;
		};
		settings.entries().any(|entry| match entry {
			ast::Entry::AttrpathValue(setting) => setting
				.attrpath()
				.and_then(|path| path.attrs().next())
				.and_then(|attr| static_attr(&attr))
				.is_none_or(|key| sets(&key, setting.value(), name)),
			ast::Entry::Inherit(inherit) => inherit
				.attrs()
				.any(|attr| static_attr(&attr).is_none_or(|key| sets(&key, None, name))),
		})
	})
}

#[cfg(test)]
mod tests {
	use super::{Context, context};
	use noxi_eval::syntax::ast::{self, AstNode};

	/// What runs the last string that starts in `source`.
	fn runs(source: &str) -> Context {
		let tree = crate::db::parse(source).unwrap();
		let string = tree
			.expr()
			.descendants()
			.filter_map(|node| node.cast::<ast::Str>())
			.last()
			.unwrap();
		context(string)
	}

	#[test]
	fn the_interpreter_is_what_the_file_says() {
		use Context::{Builder, Foreign, Other, Script};
		for (source, expected) in [
			("{ installPhase = ''echo a long line''; }", Builder),
			("{ preBuild = lib.optionalString x ''echo a''; }", Builder),
			("runCommand \"x\" { } ''echo a long line''", Builder),
			("{ script = ''echo a''; }", Script),
			("{ system.activationScripts.x.text = ''echo''; }", Script),
			("{ startScript = ''echo a''; startCommand = 1; }", Script),
			("{ scripts.build = ''echo a''; }", Script),
			("pkgs.writeScriptBin \"x\" ''echo a long line''", Script),
			("writeShellApplication { text = ''echo a''; }", Script),
			// The `#!` line decides, whatever the name says.
			("{ x = ''#!/bin/sh\necho''; }", Script),
			("{ x = ''\n#!${stdenv.shell}\necho''; }", Script),
			("{ x = ''#!${pkgs.bash}/bin/bash -e\necho''; }", Script),
			("{ x = ''#!${lib.getExe pkgs.bash}\necho''; }", Script),
			(
				"{ x = ''#!/usr/bin/env nix-shell\n#!nix-shell -p a\n''; }",
				Script,
			),
			("writeScript \"x\" ''\n#!/usr/bin/env node\na''", Foreign),
			(
				"writeScript \"x\" ''\n#!/usr/bin/env -S deno run\na''",
				Foreign,
			),
			(
				"writeScript \"x\" ''\n#!${pkgs.nodejs}/bin/node\na''",
				Foreign,
			),
			("{ script = ''#!/usr/bin/python3\na''; }", Foreign),
			(
				"{ script = ''#!/usr/bin/env nix-shell\n#! nix-shell -i python3 -p a\na''; }",
				Foreign,
			),
			("{ script = ''#!${interpreter} -u\na''; }", Other),
			(
				"{ script = ''#!/bin/node\n${lib.optionalString x ''a''}''; }",
				Foreign,
			),
			// Then the extension of the file.
			("writeScript \"x.js\" ''const a long line''", Foreign),
			("writeText \"x.sh\" ''echo a long line''", Script),
			("{ etc.\"x.fish\".text = ''set x''; }", Foreign),
			(
				"writeTextFile { name = \"x.py\"; text = ''import x''; }",
				Foreign,
			),
			(
				"{ installPhase = ''${writeText \"x\" ''a file''}''; }",
				Other,
			),
			(
				"{ installPhase = [ (writeText \"x\" ''a file'') ]; }",
				Other,
			),
			(
				"{ installPhase = [ (writers.writePython3 \"x\" { } ''import x'') ]; }",
				Other,
			),
			// Names that only look like it.
			("{ javascript = ''a''; }", Other),
			("{ userScript = ''a''; }", Other),
			("{ userscript = ''a''; }", Other),
			("{ testScript = ''a''; }", Other),
			("{ initialScript = ''a''; }", Other),
			("{ transcript = ''a''; }", Other),
			("{ subscription = ''a''; }", Other),
			("{ postScript = ''a''; }", Other),
			("{ description = ''a''; }", Other),
			("{ recommended = ''a''; }", Other),
		] {
			assert_eq!(runs(source), expected, "{source}");
		}
	}
}
