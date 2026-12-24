//! The shell code of a Nix string as the shell gets it, and which parts of it
//! the shell expands: not single-quoted text, comments or here-documents with
//! a quoted delimiter.

use std::cell::OnceCell;
use std::ops::Range;

use noxi_eval::syntax::ast;

/// Stands for an interpolated Nix value.
const VALUE: char = '\u{fffc}';

/// Stands for an interpolated value whose expression has text in it, so that
/// the code it adds, if it is code, can be read.
const WRITTEN: char = '\u{fffd}';

/// Whether a word of shell code is one interpolated Nix value.
pub fn is_value(word: &str) -> bool {
	let mut chars = word.trim_matches('"').chars();
	matches!((chars.next(), chars.next()), (Some(VALUE | WRITTEN), None))
}

/// An escaped `''${name}` or `\${name}`.
pub struct Escaped {
	/// The offset in the file of the escape.
	pub start: usize,
	/// The offset in the shell code of the `$`.
	pub at: usize,
	/// What is between the braces.
	pub body: String,
}

pub struct Script {
	/// The shell code, with [`VALUE`] or [`WRITTEN`] for each interpolated Nix
	/// value.
	pub text: String,
	pub escaped: Vec<Escaped>,
	/// The offset in the file of each interpolation, and in the shell code.
	interpolations: Vec<(usize, usize)>,
	assigned: OnceCell<Vec<(usize, String)>>,
}

impl Script {
	pub fn new(string: ast::Str<'_>) -> Self {
		use noxi_eval::syntax::ast::AstNode as _;
		let multiline = string.is_multiline();
		let escape = if multiline { "''" } else { "\\" };
		let mut script = Self {
			text: String::new(),
			escaped: Vec::new(),
			interpolations: Vec::new(),
			assigned: OnceCell::new(),
		};
		for part in string.parts() {
			let token = match part {
				ast::InterpolPart::Literal(token) => token,
				ast::InterpolPart::Interpolation(interpol) => {
					let start = usize::from(interpol.text_range().start());
					script.interpolations.push((start, script.text.len()));
					let written = interpol
						.any()
						.descendants()
						.filter_map(|node| node.cast::<ast::Str>())
						.any(|text| text.text().contains(' '));
					script.text.push(if written { WRITTEN } else { VALUE });
					continue;
				}
			};
			let base = usize::from(token.text_range().start());
			let raw = token.text();
			let mut at = 0;
			while let Some(c) = raw[at..].chars().next() {
				let rest = &raw[at..];
				let Some(escaped) = rest.strip_prefix(escape) else {
					script.text.push(c);
					at += c.len_utf8();
					continue;
				};
				// `'''` is an escaped `''`, `''\n` and `\n` are characters.
				let mut length = escape.len();
				if multiline && escaped.starts_with('\'') {
					script.text.push_str("''");
					length += 1;
				} else {
					let escaped = match multiline {
						true => escaped.strip_prefix('\\').unwrap_or(escaped),
						false => escaped,
					};
					length = rest.len() - escaped.len();
					if let Some(inner) = escaped.strip_prefix("${")
						&& let Some(end) = inner.find('}')
					{
						script.escaped.push(Escaped {
							start: base + at,
							at: script.text.len(),
							body: inner[..end].to_owned(),
						});
					}
					if let Some(c) = escaped.chars().next() {
						script.text.push(match c {
							'n' => '\n',
							't' => '\t',
							'r' => '\r',
							c => c,
						});
						length += c.len_utf8();
					}
				}
				at += length;
			}
		}
		script
	}

	/// The offset in the shell code of the interpolation at `offset` of the
	/// file.
	pub fn position(&self, offset: usize) -> usize {
		self.interpolations
			.iter()
			.find(|(start, _)| *start == offset)
			.map_or(0, |(_, at)| *at)
	}

	/// The shell code before the interpolation at `offset` of the file.
	pub fn before(&self, offset: usize) -> &str {
		&self.text[..self.position(offset)]
	}

	/// The parts of the code that the shell does not expand; `None` if its
	/// quotes do not match up, so this cannot be told.
	pub fn literal_parts(&self) -> Option<Vec<Range<usize>>> {
		Some(Lexer::new(&self.text).run()?.literal)
	}

	/// Whether the code sets the shell variable `name` before offset `end` of
	/// the code.
	pub fn assigns(&self, name: &str, end: usize) -> bool {
		self.assigned
			.get_or_init(|| crate::variables::assigned(&self.commands(), &self.text))
			.iter()
			.any(|(at, assigned)| *at < end && assigned == name)
	}

	/// The code with `%` for each byte of quoted text, comments and
	/// here-documents, so that only commands are left to read.
	fn commands(&self) -> String {
		let mut bytes = self.text.clone().into_bytes();
		// Without matching quotes, every line may be a command.
		if let Some(lexed) = Lexer::new(&self.text).run() {
			for part in lexed.literal.into_iter().chain(lexed.quoted) {
				bytes[part].fill(b'%');
			}
		}
		String::from_utf8(bytes).unwrap_or_default()
	}

	/// Whether the code runs other code in the same shell, which may set any
	/// variable: `source`, `.`, `eval` or an interpolated piece of code that
	/// is not written out here.
	pub fn runs_other_code(&self) -> bool {
		self.text
			.split(['\n', ';', '|', '&', '(', ')', '{', '}', '`'])
			.any(|command| {
				// An interpolated value on its own is a piece of code.
				let command = command.trim();
				if command.contains(VALUE) && command.trim_matches(VALUE).is_empty() {
					return true;
				}
				command
					.split_whitespace()
					.find(|word| {
						!matches!(
							*word,
							"then"
								| "do"
								| "else"
								| "if"
								| "elif"
								| "while"
								| "until"
								| "!"
								| "command"
								| "builtin"
								| "time"
						) && !word.contains('=')
					})
					.is_some_and(|word| matches!(word, "source" | "." | "eval"))
			})
	}
}

/// What the text belongs to.
enum Context {
	/// Commands: the script, or `$(...)` with its open parentheses.
	Commands {
		nested: bool,
		open: usize,
	},
	Backquotes,
	DoubleQuotes,
}

struct HereDocument {
	delimiter: String,
	quoted: bool,
}

struct Lexer<'t> {
	text: &'t str,
	at: usize,
	/// What the shell does not expand.
	literal: Vec<Range<usize>>,
	/// What the shell expands, but does not read as commands.
	quoted: Vec<Range<usize>>,
	contexts: Vec<Context>,
	documents: Vec<HereDocument>,
}

impl<'t> Lexer<'t> {
	fn new(text: &'t str) -> Self {
		Self {
			text,
			at: 0,
			literal: Vec::new(),
			quoted: Vec::new(),
			contexts: vec![Context::Commands {
				nested: false,
				open: 0,
			}],
			documents: Vec::new(),
		}
	}

	fn rest(&self) -> &'t str {
		&self.text[self.at..]
	}

	/// Take `length` bytes that the shell does not expand.
	fn skip_literal(&mut self, length: usize) {
		self.literal.push(self.at..self.at + length);
		self.at += length;
	}

	/// Read all of the text; `None` if its quotes do not match up.
	fn run(mut self) -> Option<Self> {
		let inside =
			|contexts: &[Context]| contexts.iter().any(|c| matches!(c, Context::DoubleQuotes));
		while let Some(c) = self.rest().chars().next() {
			let (start, quoted) = (self.at, inside(&self.contexts));
			self.step(c)?;
			if quoted && inside(&self.contexts) {
				self.quoted.push(start..self.at);
			}
		}
		(self.contexts.len() == 1 && self.documents.is_empty()).then_some(self)
	}

	/// Read what `c`, the next character, starts.
	fn step(&mut self, c: char) -> Option<()> {
		let rest = self.rest();
		match c {
			'\\' => {
				let next = rest[1..].chars().next().map_or(0, char::len_utf8);
				self.skip_literal(1 + next);
				return Some(());
			}
			'`' => {
				if matches!(self.contexts.last(), Some(Context::Backquotes)) {
					self.contexts.pop();
				} else {
					self.contexts.push(Context::Backquotes);
				}
			}
			'$' if rest.starts_with("$(") => {
				self.contexts.push(Context::Commands {
					nested: true,
					open: 0,
				});
				self.at += 2;
				return Some(());
			}
			'"' => {
				if matches!(self.contexts.last(), Some(Context::DoubleQuotes)) {
					self.contexts.pop();
				} else {
					self.contexts.push(Context::DoubleQuotes);
				}
			}
			_ if !matches!(self.contexts.last(), Some(Context::DoubleQuotes))
				&& self.command(c)? =>
			{
				return Some(());
			}
			_ => {}
		}
		self.at += c.len_utf8();
		Some(())
	}

	/// A character outside double quotes. Returns whether it was taken.
	fn command(&mut self, c: char) -> Option<bool> {
		let rest = self.rest();
		let before = self.text[..self.at].chars().next_back();
		match c {
			'\'' if before == Some('$') => {
				let mut escaped = false;
				let end = rest[1..].find(|c| {
					let end = c == '\'' && !escaped;
					escaped = c == '\\' && !escaped;
					end
				})?;
				self.skip_literal(end + 2);
				return Some(true);
			}
			'\'' => {
				let end = rest[1..].find('\'')?;
				self.skip_literal(end + 2);
				return Some(true);
			}
			'#' if before.is_none_or(|c| c.is_whitespace() || ";&|(`".contains(c)) => {
				self.skip_literal(rest.find('\n').unwrap_or(rest.len()));
				return Some(true);
			}
			'(' => {
				if let Some(Context::Commands { open, .. }) = self.contexts.last_mut() {
					*open += 1;
				}
			}
			')' => {
				if let Some(Context::Commands { nested, open }) = self.contexts.last_mut() {
					if *open > 0 {
						*open -= 1;
					} else if *nested {
						self.contexts.pop();
					}
				}
			}
			'<' if rest.starts_with("<<<") => {
				self.at += 3;
				return Some(true);
			}
			'<' if rest.starts_with("<<") => {
				self.at += 2;
				self.here_document();
				return Some(true);
			}
			'\n' if !self.documents.is_empty() => {
				self.at += 1;
				for document in std::mem::take(&mut self.documents) {
					self.document(&document)?;
				}
				return Some(true);
			}
			_ => {}
		}
		Some(false)
	}

	/// The delimiter after `<<`.
	fn here_document(&mut self) {
		let rest = self.rest();
		let word = rest.strip_prefix('-').unwrap_or(rest);
		let word = word.trim_start_matches([' ', '\t']);
		let length = word
			.find(|c: char| c.is_whitespace() || ";&|<>()".contains(c))
			.unwrap_or(word.len());
		let word = &word[..length];
		let delimiter: String = word
			.chars()
			.filter(|c| !matches!(c, '\'' | '"' | '\\'))
			.collect();
		// `1 << 2` in arithmetic.
		if delimiter.is_empty() || delimiter.starts_with(|c: char| c.is_ascii_digit()) {
			return;
		}
		self.documents.push(HereDocument {
			quoted: delimiter.len() != word.len(),
			delimiter,
		});
		self.at += rest.len() - rest.trim_start_matches(['-', ' ', '\t']).len() + length;
	}

	/// The lines of a here-document up to its delimiter.
	fn document(&mut self, document: &HereDocument) -> Option<()> {
		loop {
			let rest = self.rest();
			let line = rest.split('\n').next().filter(|_| !rest.is_empty())?;
			let ends = line.trim_start_matches([' ', '\t']) == document.delimiter;
			let length = line.len();
			if ends || document.quoted {
				self.skip_literal(length);
			} else {
				// Only a backslash keeps `$` from being expanded here.
				for (at, _) in line.match_indices("\\$") {
					self.literal.push(self.at + at..self.at + at + 2);
				}
				self.quoted.push(self.at..self.at + length);
				self.at += length;
			}
			if self.rest().starts_with('\n') && !ends {
				self.at += 1;
			}
			if ends {
				return Some(());
			}
		}
	}
}

#[cfg(test)]
mod tests {
	/// The code with every part the shell does not expand left out.
	fn expanded(text: &str) -> Option<String> {
		let literal = super::Lexer::new(text).run()?.literal;
		Some(
			text.char_indices()
				.filter(|(at, _)| !literal.iter().any(|part| part.contains(at)))
				.map(|(_, c)| c)
				.collect(),
		)
	}

	#[test]
	fn quotes_comments_and_here_documents_are_literal() {
		for (text, kept) in [
			("a 'b $x' \"c $y 'z'\"", "a  \"c $y 'z'\""),
			("echo it\\'s $x", "echo its $x"),
			("a # don't\n$x", "a \n$x"),
			("a#b '$x'", "a#b "),
			("\"$(echo 'x' \"y\")\" z", "\"$(echo  \"y\")\" z"),
			("cat <<'EOF'\n$x\nEOF\n$y", "cat <<'EOF'\n\n\n$y"),
			(
				"cat <<EOF > f\nit's $x \\$y\n\tEOF\n'$z'",
				"cat <<EOF > f\nit's $x y\n\n",
			),
			("cat <<< 'a' $x", "cat <<<  $x"),
			("echo $((1 << 2)) 'a'", "echo $((1 << 2)) "),
			("printf $'it\\'s' $x", "printf $ $x"),
		] {
			assert_eq!(expanded(text).as_deref(), Some(kept), "{text}");
		}
		// What is quoted cannot be told.
		for text in ["it's", "\"a", "cat <<EOF\na", "$(a"] {
			assert_eq!(expanded(text), None, "{text}");
		}
	}
}
