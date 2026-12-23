//! The regular expressions of `nix search`: CppNix compiles them with
//! Boost's POSIX extended syntax, ignores ASCII case, and matches bytes.
//!
//! The pattern is translated for the `regex` crate, whose own syntax reads
//! `a+?`, `(?i)`, and most escapes in another way or not at all.

use noxi_eval::builtins::collating_byte;
use regex::bytes::{Regex, RegexBuilder};

const NOTHING_TO_REPEAT: &str =
	"Invalid preceding regular expression prior to repetition operator.";
const BAD_REPEAT: &str = "Missing } in quantified repetition.";
const BAD_SET: &str = "Invalid character class name, collating name, or character range.";
const OPEN_SET: &str = "Unmatched [ or [^ in character class declaration.";
const BAD_ESCAPE: &str = "Invalid or unterminated escape sequence.";

/// Where a pattern is wrong, worded as Boost does.
fn invalid<T>(pattern: &str, at: usize, what: &str) -> Result<T, String> {
	// A position inside a character is moved in front of it.
	let at = (0..=at.min(pattern.len()))
		.rev()
		.find(|at| pattern.is_char_boundary(*at))
		.unwrap_or_default();
	let (before, after) = pattern.split_at(at);
	Err(format!(
		"{what}  The error occurred while parsing the regular expression: '{before}>>>HERE>>>{after}'."
	))
}

/// A named class as it is written between brackets. Boost also takes the
/// letters of the escapes, and any case.
fn class(name: &str, negated: bool) -> Option<String> {
	let not = if negated { "^" } else { "" };
	let name = name.to_ascii_lowercase();
	Some(match name.as_str() {
		"h" => format!(r"[{not} \t]"),
		"v" => format!(r"[{not}\n\x0b\x0c\r]"),
		_ => {
			let name = match name.as_str() {
				"d" => "digit",
				"s" => "space",
				"w" => "word",
				"l" => "lower",
				"u" => "upper",
				"alnum" | "alpha" | "blank" | "cntrl" | "digit" | "graph" | "lower" | "print"
				| "punct" | "space" | "upper" | "word" | "xdigit" => name.as_str(),
				_ => return None,
			};
			format!("[:{not}{name}:]")
		}
	})
}

/// The class of an escape such as `\d`; the upper case letter negates it.
fn escaped_class(letter: u8) -> Option<String> {
	b"dswluhv"
		.contains(&letter.to_ascii_lowercase())
		.then(|| class(&char::from(letter).to_string(), letter.is_ascii_uppercase()))
		.flatten()
}

struct Parser<'a> {
	pattern: &'a str,
	bytes: &'a [u8],
	at: usize,
	out: String,
	/// Whether a quantifier may follow.
	repeatable: bool,
	open: usize,
}

impl Parser<'_> {
	fn fail<T>(&self, at: usize, what: &str) -> Result<T, String> {
		invalid(self.pattern, at, what)
	}

	fn next(&mut self) -> Option<u8> {
		let byte = self.bytes.get(self.at).copied();
		self.at += usize::from(byte.is_some());
		byte
	}

	fn rest_starts_with(&self, text: &str) -> bool {
		self.bytes[self.at..].starts_with(text.as_bytes())
	}

	fn literal(&mut self, byte: u8) {
		self.out.push_str(&format!(r"\x{byte:02x}"));
		self.repeatable = true;
	}

	/// The text up to `end`, which is skipped.
	fn until(&mut self, end: &str) -> Option<String> {
		let rest = &self.bytes[self.at..];
		let length = rest
			.windows(end.len())
			.position(|window| window == end.as_bytes())?;
		self.at += length + end.len();
		Some(String::from_utf8_lossy(&rest[..length]).into_owned())
	}

	/// Up to `most` digits in `radix`, as one byte.
	fn number(&mut self, radix: u32, most: usize) -> Option<u8> {
		let digits = self.bytes[self.at..]
			.iter()
			.take(most)
			.take_while(|byte| char::from(**byte).is_digit(radix))
			.count();
		let text = std::str::from_utf8(&self.bytes[self.at..self.at + digits]).ok()?;
		self.at += digits;
		u8::from_str_radix(text, radix).ok()
	}

	fn escape(&mut self) -> Result<(), String> {
		let start = self.at - 1;
		let Some(escaped) = self.next() else {
			return self.fail(self.at, "Incomplete escape sequence found.");
		};
		if let Some(class) = escaped_class(escaped) {
			self.out.push_str(&format!("[{class}]"));
			self.repeatable = true;
			return Ok(());
		}
		let byte = match escaped {
			b'b' | b'B' | b'<' | b'>' => {
				self.out.push('\\');
				self.out.push(escaped.into());
				self.repeatable = false;
				return Ok(());
			}
			b'A' | b'`' => {
				self.out.push_str(r"\A");
				self.repeatable = false;
				return Ok(());
			}
			b'z' | b'\'' => {
				self.out.push_str(r"\z");
				self.repeatable = false;
				return Ok(());
			}
			b'Z' => {
				self.out.push_str(r"(?:\n*\z)");
				self.repeatable = false;
				return Ok(());
			}
			b'Q' => {
				let quoted = self.until(r"\E").unwrap_or_else(|| {
					let rest = self.pattern[self.at..].to_owned();
					self.at = self.bytes.len();
					rest
				});
				for byte in quoted.bytes() {
					self.literal(byte);
				}
				return Ok(());
			}
			b'p' | b'P' => {
				let name = if self.rest_starts_with("{") {
					self.at += 1;
					self.until("}")
				} else {
					self.next().map(|byte| char::from(byte).to_string())
				};
				let Some(class) = name.and_then(|name| class(&name, escaped == b'P')) else {
					return self.fail(start, BAD_SET);
				};
				self.out.push_str(&format!("[{class}]"));
				self.repeatable = true;
				return Ok(());
			}
			b'x' if self.rest_starts_with("{") => {
				self.at += 1;
				self.until("}")
					.and_then(|digits| u8::from_str_radix(&digits, 16).ok())
			}
			b'x' => self.number(16, 2),
			// The digits after the zero may be missing.
			b'0' => {
				let digits = self.at;
				self.number(8, 3).or((self.at == digits).then_some(0))
			}
			b'1'..=b'9' => return self.fail(start, "Invalid octal escape sequence."),
			b'c' => self.next().map(|byte| byte % 32),
			b'N' => None,
			b'a' => Some(0x07),
			b'e' => Some(0x1b),
			b'f' => Some(0x0c),
			b'n' => Some(b'\n'),
			b'r' => Some(b'\r'),
			b't' => Some(b'\t'),
			byte => Some(byte),
		};
		match byte {
			Some(byte) => {
				self.literal(byte);
				Ok(())
			}
			None => self.fail(start, BAD_ESCAPE),
		}
	}

	/// One character of a bracket expression, which can start or end a range.
	fn set_member(&mut self) -> Result<u8, String> {
		for (open, close) in [("[.", ".]"), ("[=", "=]")] {
			if self.rest_starts_with(open) {
				let start = self.at;
				self.at += open.len();
				let name = self.until(close);
				return match name.as_deref().map(|name| (name.as_bytes(), name)) {
					Some(([byte], _)) => Ok(*byte),
					Some((_, name)) => match collating_byte(name) {
						Some(byte) => Ok(byte),
						None => self.fail(start, BAD_SET),
					},
					None => self.fail(self.bytes.len(), OPEN_SET),
				};
			}
		}
		match self.next() {
			Some(byte) => Ok(byte),
			None => self.fail(self.bytes.len(), OPEN_SET),
		}
	}

	/// A bracket expression whose `[` was read. Apart from the classes, a
	/// backslash in it is an ordinary character.
	fn set(&mut self) -> Result<(), String> {
		self.out.push('[');
		if self.rest_starts_with("^") {
			self.at += 1;
			self.out.push('^');
		}
		let first = self.at;
		loop {
			let start = self.at;
			if start > first && self.rest_starts_with("]") {
				self.at += 1;
				self.out.push(']');
				self.repeatable = true;
				return Ok(());
			}
			if self.rest_starts_with("[:") {
				self.at += 2;
				let Some(name) = self.until(":]") else {
					return self.fail(self.bytes.len(), OPEN_SET);
				};
				let (name, negated) = match name.strip_prefix('^') {
					Some(name) => (name, true),
					None => (name.as_str(), false),
				};
				let Some(class) = class(name, negated) else {
					return self.fail(start, BAD_SET);
				};
				self.out.push_str(&class);
				continue;
			}
			if self.rest_starts_with("\\")
				&& let Some(class) = self.bytes.get(start + 1).copied().and_then(escaped_class)
			{
				self.at += 2;
				self.out.push_str(&class);
				continue;
			}
			// A `-` stands for itself only at either end.
			if start > first && self.rest_starts_with("-") && !self.rest_starts_with("-]") {
				return self.fail(start, BAD_SET);
			}
			let low = self.set_member()?;
			self.out.push_str(&format!(r"\x{low:02x}"));
			if self.rest_starts_with("-") && !self.rest_starts_with("-]") {
				self.at += 1;
				let high = self.set_member()?;
				if high < low {
					return self.fail(self.at, BAD_SET);
				}
				self.out.push_str(&format!(r"-\x{high:02x}"));
			}
		}
	}

	fn quantifier(&mut self, operator: u8) -> Result<(), String> {
		let start = self.at - 1;
		if start == 0 && operator != b'{' {
			return self.fail(
				start,
				&format!(
					"The repeat operator \"{}\" cannot start a regular expression.",
					char::from(operator)
				),
			);
		}
		let mut quantifier = char::from(operator).to_string();
		if operator == b'{' {
			let inside = self.until("}").unwrap_or_default();
			let (lower, upper) = inside.split_once(',').unwrap_or((&inside, ""));
			let number = |text: &str| text.trim().bytes().all(|byte| byte.is_ascii_digit());
			if lower.trim().is_empty() || !number(lower) || !number(upper) {
				return self.fail(start + 1, BAD_REPEAT);
			}
			quantifier = format!("{{{}}}", inside.replace(' ', ""));
		}
		if !self.repeatable {
			return self.fail(self.at, NOTHING_TO_REPEAT);
		}
		self.out.push_str(&quantifier);
		self.repeatable = false;
		Ok(())
	}
}

fn translate(pattern: &str) -> Result<String, String> {
	let mut parser = Parser {
		pattern,
		bytes: pattern.as_bytes(),
		at: 0,
		out: String::new(),
		repeatable: false,
		open: 0,
	};
	while let Some(byte) = parser.next() {
		let start = parser.at - 1;
		match byte {
			b'\\' => parser.escape()?,
			b'[' => parser.set()?,
			b'*' | b'+' | b'?' | b'{' => parser.quantifier(byte)?,
			b'}' => {
				return parser.fail(
					start,
					"Found a closing repetition operator } with no corresponding {.",
				);
			}
			b'(' => {
				parser.open += 1;
				parser.out.push('(');
				parser.repeatable = false;
			}
			b')' if parser.open == 0 => {
				return parser.fail(
					start,
					"Found a closing ) with no corresponding opening parenthesis.",
				);
			}
			b')' => {
				parser.open -= 1;
				parser.out.push(')');
				parser.repeatable = true;
			}
			b'|' | b'^' | b'$' => {
				parser.out.push(byte.into());
				parser.repeatable = false;
			}
			b'.' => {
				parser.out.push('.');
				parser.repeatable = true;
			}
			byte => parser.literal(byte),
		}
	}
	if parser.open > 0 {
		return parser.fail(pattern.len(), "Unmatched marking parenthesis ( or \\(.");
	}
	Ok(parser.out)
}

/// Compiles `pattern` as `nix search` does.
pub fn compile(pattern: &str) -> Result<Regex, String> {
	RegexBuilder::new(&translate(pattern)?)
		.case_insensitive(true)
		.unicode(false)
		.dot_matches_new_line(true)
		.build()
		.map_err(|error| error.to_string())
}

/// `hiliteMatches`: wrap the merged matches in `prefix` and `postfix`.
pub fn hilite(
	text: &str,
	mut matches: Vec<(usize, usize)>,
	prefix: &str,
	postfix: &str,
) -> Vec<u8> {
	let text = text.as_bytes();
	matches.sort_by_key(|found| found.0);
	let mut out = Vec::new();
	let mut last = 0;
	let mut matches = matches.into_iter().peekable();
	while let Some((start, mut end)) = matches.next() {
		while let Some((_, next)) = matches.next_if(|found| found.0 <= end) {
			end = end.max(next);
		}
		out.extend_from_slice(&text[last..start]);
		out.extend_from_slice(prefix.as_bytes());
		out.extend_from_slice(&text[start..end]);
		out.extend_from_slice(postfix.as_bytes());
		last = end;
	}
	out.extend_from_slice(&text[last..]);
	out
}

#[cfg(test)]
mod tests {
	use super::compile;

	/// Each answer was read off `nix search` of CppNix 2.35.2.
	#[test]
	fn patterns_mean_what_they_mean_to_nix_search() {
		for (pattern, text, matches) in [
			(r"\d$", "five5", true),
			(r"\bWORD\b", "plain word", true),
			(r"\Aplain", "plain word", true),
			(r"\Aword", "plain word", false),
			(r"word\z", "plain word", true),
			(r"\`plain word\'", "plain word", true),
			(r"\x61\x{62}\0141b", "abab", true),
			(r"\Qa.b\E+", "a.bb", true),
			(r"\Qa.b", "axb", false),
			(r"\p{L}\P{alpha}", "five5", true),
			(r"\h\u", "plain word", true),
			(r"\R", "word", true),
			(r"[\d]\z", "five5", true),
			(r"[^\D]\z", "five5", true),
			(r"[\d]", "back\\slash", false),
			("[[.a.]-c]b", "a.b", false),
			("[[.a.]-c]b", "abab", true),
			("[[.hyphen.][=e=]]d", "score-dash", true),
			("[[:ALPHA:]]", "9", false),
			(r"\<ord", "plain word", false),
			(r"[a\]slash", "back\\slash", true),
			(r"[[:digit:]]", "five5", true),
			("[]a]ab", "aab", true),
			("[z-]d", "score-dash", true),
			("(ab){2}", "abab", true),
			("a{ 2}b", "aab", true),
			("(|a)b", "b", true),
			("a|", "x", true),
			("]", "[f]", true),
			("É", "élan", false),
			("[é]", "Élan", true),
			("^..lan", "élan", true),
			("^.lan", "élan", false),
			(r"\{g\}", "{g}", true),
		] {
			assert_eq!(
				compile(pattern).unwrap().is_match(text.as_bytes()),
				matches,
				"{pattern} in {text}"
			);
		}
		for pattern in [
			"c++",
			"(?i)zed",
			"(?:a)",
			"*a",
			"^*",
			"a**",
			"a+?b",
			"a{1,2}{2}",
			"a{",
			"{",
			"}",
			"x{,2}",
			"a{3,1}",
			"[a",
			"[b-a]",
			"[[:foo:]]",
			"[a--b]",
			"[a-c-e]",
			r"\x{100}",
			r"\N",
			r"\p{foo}",
			"(a",
			"a)",
			"\\",
			r"(a)\1",
		] {
			assert!(compile(pattern).is_err(), "{pattern}");
		}
		assert_eq!(
			compile("c++").unwrap_err(),
			"Invalid preceding regular expression prior to repetition operator.  The error occurred while parsing the regular expression: 'c++>>>HERE>>>'."
		);
	}
}
