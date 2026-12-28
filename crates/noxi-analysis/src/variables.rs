//! Which variables shell code sets.
//!
//! There are two questions. [`assigned`] finds assignments that are certain:
//! `make f=1` and a comment set nothing. It supports the guess that
//! `${name}` was meant for the shell. [`may_set`] also takes everything that
//! could set the variable, because it keeps a diagnostic back that says that
//! nothing does.

use crate::quoting::is_value;

/// Whether the shell can have a variable `s`.
pub fn is_name(s: &str) -> bool {
	!s.is_empty()
		&& s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
		&& !s.starts_with(|c: char| c.is_ascii_digit())
}

/// The name at the start of `text`, and what follows it.
fn split_name(text: &str) -> Option<(&str, &str)> {
	let end = text
		.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
		.unwrap_or(text.len());
	let (name, rest) = text.split_at(end);
	is_name(name).then_some((name, rest))
}

/// The variable that the word `name=...`, `name+=...` or `name[...]=...` sets.
fn assignment(word: &str) -> Option<&str> {
	let (name, rest) = split_name(word)?;
	let rest = match rest.strip_prefix('[') {
		Some(index) => index.split_once(']')?.1,
		None => rest,
	};
	(rest.starts_with('=') || rest.starts_with("+=")).then_some(name)
}

/// The words between which commands start: `if f=1; then`.
fn is_reserved(word: &str) -> bool {
	matches!(
		word,
		"if" | "then" | "elif" | "else" | "do" | "while" | "until" | "!" | "{" | "}" | "time"
	)
}

/// The variables that arithmetic sets: `a = 1`, `a += 1`, `a++` or `--a`.
fn arithmetic(code: &str) -> Vec<(usize, &str)> {
	let mut found = Vec::new();
	let mut at = 0;
	while let Some(c) = code[at..].chars().next() {
		let Some((name, rest)) = split_name(&code[at..]) else {
			// `0x1f` is not a name.
			at += match c.is_ascii_digit() {
				true => code[at..]
					.find(|c: char| !c.is_ascii_alphanumeric())
					.unwrap_or(code.len() - at),
				false => c.len_utf8(),
			};
			continue;
		};
		let before = code[..at].trim_end();
		let after = rest.trim_start();
		let operator = after.trim_start_matches(['+', '-', '*', '/', '%', '&', '|', '^', '<', '>']);
		let compares = operator.starts_with("==")
			|| matches!(&after[..after.len() - operator.len()], "<" | ">");
		if after.starts_with("++")
			|| after.starts_with("--")
			|| before.ends_with("++")
			|| before.ends_with("--")
			|| operator.starts_with('=') && !compares
		{
			found.push((at, name));
		}
		at += name.len();
	}
	found
}

/// The variables that `${name:=word}` and `${name=word}` set.
fn defaults(code: &str) -> impl Iterator<Item = (usize, &str)> {
	code.match_indices("${").filter_map(|(at, _)| {
		let (name, rest) = split_name(&code[at + 2..])?;
		(rest.starts_with(":=") || rest.starts_with('=')).then_some((at, name))
	})
}

/// The variables that one command without separators in it sets.
fn command<'t>(words: &[&'t str]) -> Vec<&'t str> {
	let words = &words[words.iter().take_while(|word| is_reserved(word)).count()..];
	let assignments: Vec<&str> = words.iter().map_while(|word| assignment(word)).collect();
	let Some((program, arguments)) = words[assignments.len()..].split_first() else {
		return assignments;
	};
	// `a=1 command` sets `a` for the command only.
	let names = || {
		arguments
			.iter()
			.take_while(|word| !word.starts_with(['<', '>']))
			.filter(|word| is_name(word))
			.copied()
	};
	match *program {
		"for" | "select" => names().take(1).collect(),
		"getopts" => names().last().into_iter().collect(),
		"read" | "mapfile" | "readarray" => names().collect(),
		"export" | "declare" | "typeset" | "readonly" | "local" | "let" => arguments
			.iter()
			.filter_map(|word| assignment(word).or_else(|| is_name(word).then_some(*word)))
			.collect(),
		"printf" => match arguments {
			["-v", name, ..] if is_name(name) => vec![*name],
			_ => Vec::new(),
		},
		// `builtin read a`
		"command" | "builtin" => command(arguments),
		_ => Vec::new(),
	}
}

/// The variables that a script sets, each with its offset. `commands` is the script without quoted text and comments.
pub fn assigned(commands: &str, script: &str) -> Vec<(usize, String)> {
	let mut found: Vec<(usize, String)> = defaults(script)
		.map(|(at, name)| (at, name.to_owned()))
		.collect();
	// `((`, but not the `$((` of a value, which may also set variables.
	for (start, _) in commands.match_indices("((") {
		let code = &commands[start + 2..];
		let code = &code[..code.find("))").unwrap_or(0)];
		found.extend(
			arithmetic(code)
				.into_iter()
				.map(|(at, name)| (start + 2 + at, name.to_owned())),
		);
	}
	for part in commands.split(['\n', ';', '&', '|', '(', ')', '`']) {
		let words: Vec<&str> = part.split_whitespace().collect();
		found.extend(command(&words).into_iter().map(|name| {
			let at = name.as_ptr() as usize - commands.as_ptr() as usize;
			(at, name.to_owned())
		}));
	}
	found
}

/// Builtins and functions of `stdenv` that set a variable they get by name.
const SETTERS: &[&str] = &[
	"for",
	"read",
	"let",
	"local",
	"export",
	"declare",
	"typeset",
	"readonly",
	"select",
	"mapfile",
	"readarray",
	"getopts",
	"concatTo",
	"appendToVar",
	"prependToVar",
	"addToSearchPath",
	"addToSearchPathWithCustomDelimiter",
	"mapOffset",
	"coproc",
];

/// Whether `text` opens a file and stores its descriptor in `name`:
/// `exec {name}>file`.
fn stores_descriptor(text: &str, name: &str) -> bool {
	text.match_indices(name).any(|(at, _)| {
		text[..at].ends_with('{')
			&& text[at + name.len()..]
				.strip_prefix('}')
				.is_some_and(|rest| rest.starts_with(['<', '>']))
	})
}

/// Whether `script` may set `name`, in quoted text and comments as well.
pub fn may_set(script: &str, name: &str) -> bool {
	if !script.contains(name) {
		return false;
	}
	let script = script.replace("\\\n", " ");
	let is = |word: &str| {
		let word = word.trim_matches(['"', '\'']);
		word == name || assignment(word) == Some(name)
	};
	// `let` and `((...))` take any expression.
	let calculates = |code: &str| arithmetic(code).iter().any(|(_, found)| *found == name);
	defaults(&script).any(|(_, found)| found == name)
		|| stores_descriptor(&script, name)
		|| script
			.split("((")
			.skip(1)
			.any(|code| calculates(&code[..code.find("))").unwrap_or(code.len())]))
		|| script
			.split(['\n', ';', '(', ')', '|', '&', '{', '}', '`'])
			.any(|command| {
				let words: Vec<&str> = command.split_whitespace().collect();
				words.iter().enumerate().any(|(i, word)| {
					let rest = &words[i + 1..];
					assignment(word) == Some(name)
						|| word
							.strip_prefix(name)
							.is_some_and(|rest| rest.starts_with('['))
						// `${readAll} name`: the function may set what it is given.
						|| (SETTERS.contains(word) || i == 0 && is_value(word))
							&& rest.iter().any(|word| is(word))
						|| *word == "let" && calculates(&rest.join(" "))
						|| *word == "printf"
							&& rest.windows(2).any(|pair| pair[0] == "-v" && is(pair[1]))
						// `wait -p name`, also as `wait -np name`.
						|| *word == "wait"
							&& rest.windows(2).any(|pair| {
								pair[0].starts_with('-') && pair[0].ends_with('p') && is(pair[1])
							})
				})
			})
}

#[cfg(test)]
mod tests {
	use super::{assigned, may_set};

	#[test]
	fn assignments_are_told_from_arguments() {
		for (code, names) in [
			("a=1 b=2", vec!["a", "b"]),
			("a=1 make b=2 -D c=3", vec![]),
			("if a=$(x); then b+=1; else c[0]=1; fi", vec!["a", "b", "c"]),
			("export a=1 b; local -r c=2 d", vec!["a", "b", "c", "d"]),
			("for a in b c=1; do d=1; done", vec!["a", "d"]),
			("while IFS= read -r a b < c; do x; done", vec!["a", "b"]),
			("getopts ab opt; printf -v a %s b", vec!["opt", "a"]),
			(
				"(( a = 1, b++, c == 1, --d, e <= 2, f <<= 1 ))",
				vec!["a", "b", "d", "f"],
			),
			("x $((a += 1)) : ${b:=1} ${c:-1}", vec!["b", "a"]),
			("f() { a=1; }; { b=1; }", vec!["a", "b"]),
			("a==1 a=1/x", vec!["a", "a"]),
			("[ a = 1 ]; test a=1; echo a=1", vec![]),
		] {
			let found: Vec<String> = assigned(code, code).into_iter().map(|(_, n)| n).collect();
			assert_eq!(found, names, "{code}");
		}
	}

	#[test]
	fn an_assignment_has_a_place() {
		assert_eq!(
			assigned("x; export a=1 b=2", ""),
			[(10, "a".to_owned()), (14, "b".to_owned())]
		);
	}

	#[test]
	fn everything_that_may_set_a_variable_counts() {
		for code in [
			"(( v = 1 + 2 ))",
			"(( v++ ))",
			"for ((v=0; v<3; v++)); do x; done",
			"let 'v = 1'",
			"let v+=1",
			"concatTo v a b",
			"appendToVar v x",
			"local -n v=x",
			"env v=1 make",
			"echo ${v:=1}",
			"printf -v v x",
			"v[1]=2",
			"\u{fffc} v",
			"exec {v}>log",
			"exec {v}<&-",
			"wait -n -p v",
			"wait -np v",
			"coproc v { x; }",
		] {
			assert!(may_set(code, "v"), "{code}");
		}
		for code in [
			"(( a = v ))",
			"echo v",
			"[ v = 1 ]",
			"vv=1",
			"(( v == 1 ))",
			"make v",
			"\u{fffc}/bin/x v",
			"echo a{v} > log",
			"wait v",
		] {
			assert!(!may_set(code, "v"), "{code}");
		}
	}
}
