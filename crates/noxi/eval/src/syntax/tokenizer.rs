//! A byte-level tokenizer for sources without syntax errors.
//!
//! It splits a source as `rnix::tokenize` does, but keeps only the tokens the
//! parser reads and gives up at the first one rnix marks as an error. rnix
//! decodes characters and copies the text ahead of most tokens into a
//! `String` to look for paths and URIs; every character that matters is ASCII,
//! so this reads bytes. Debug builds compare the tokens with rnix's.

use bstr::ByteSlice;
use rnix::SyntaxKind::{self, *};

use super::Token;

/// Byte classes, combined in [`CLASS`].
const PATH: u8 = 1;
const URI: u8 = 1 << 1;
const IDENT: u8 = 1 << 2;
const DIGIT: u8 = 1 << 3;
const SPACE: u8 = 1 << 4;
/// A path character other than `/`.
const WORD: u8 = 1 << 5;
/// A byte of both identifiers and words: all of them but `'`, `.` and `+`.
const NAME: u8 = 1 << 6;

static CLASS: [u8; 256] = {
	let mut table = [0; 256];
	let mut byte = 0;
	while byte < 256 {
		table[byte] = match byte as u8 {
			b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'-' => PATH | URI | IDENT | WORD | NAME,
			b'0'..=b'9' => PATH | URI | IDENT | WORD | NAME | DIGIT,
			b'.' | b'+' => PATH | URI | WORD,
			b'/' => PATH | URI,
			b'\'' => URI | IDENT,
			b'%' | b'?' | b':' | b'@' | b'&' | b'=' | b'$' | b',' | b'!' | b'~' | b'*' => URI,
			b'\t'..=b'\r' | b' ' => SPACE,
			_ => 0,
		};
		byte += 1;
	}
	table
};

/// The position from `pos` on of the first byte that is one of `stops`.
fn find_any<const N: usize>(bytes: &[u8], pos: usize, stops: [u8; N]) -> Option<usize> {
	const ONES: u64 = u64::from_ne_bytes([1; 8]);
	let mut rest = &bytes[pos..];
	// Eight bytes at a time: the lowest high bit that is set below belongs to
	// the first zero byte of `word ^ stop`.
	while let Some((chunk, after)) = rest.split_first_chunk() {
		let word = u64::from_le_bytes(*chunk);
		let mut found = 0;
		for stop in stops {
			let zero = word ^ (ONES * u64::from(stop));
			found |= zero.wrapping_sub(ONES) & !zero & (ONES << 7);
		}
		if found != 0 {
			return Some(bytes.len() - rest.len() + found.trailing_zeros() as usize / 8);
		}
		rest = after;
	}
	let index = rest.iter().position(|byte| stops.contains(byte))?;
	Some(bytes.len() - rest.len() + index)
}

/// What the position is nested in, innermost last.
#[derive(Clone, Copy)]
enum Context {
	String { multiline: bool },
	Interpolation { brackets: u32 },
	Path(SyntaxKind),
}

struct Tokenizer<'s> {
	src: &'s str,
	bytes: &'s [u8],
	pos: usize,
	context: Vec<Context>,
	tokens: Vec<Token>,
	/// No path or URI starts between the position and this one.
	plain_until: usize,
}

/// The tokens of `src` without whitespace and comments, or `None` if it has a
/// syntax error rnix's tokenizer finds or a string that is never closed.
/// `src` must be shorter than 4 GiB.
pub(super) fn tokenize(src: &str) -> Option<Vec<Token>> {
	let mut tokenizer = Tokenizer {
		src,
		bytes: src.as_bytes(),
		pos: 0,
		context: Vec::new(),
		tokens: Vec::with_capacity(src.len() / 4),
		plain_until: 0,
	};
	while tokenizer.step()? {}
	#[cfg(debug_assertions)]
	tokenizer.check_against_rnix();
	Some(tokenizer.tokens)
}

impl Tokenizer<'_> {
	fn at(&self, pos: usize) -> Option<u8> {
		self.bytes.get(pos).copied()
	}

	fn peek(&self) -> Option<u8> {
		self.at(self.pos)
	}

	fn is(&self, pos: usize, class: u8) -> bool {
		self.at(pos).is_some_and(|b| CLASS[b as usize] & class != 0)
	}

	/// The end of the bytes of `class` that start at `pos`.
	fn end_of(&self, pos: usize, class: u8) -> usize {
		let rest = self.bytes.get(pos..).unwrap_or_default();
		pos + rest
			.iter()
			.position(|&b| CLASS[b as usize] & class == 0)
			.unwrap_or(rest.len())
	}

	fn skip(&mut self, class: u8) {
		self.pos = self.end_of(self.pos, class);
	}

	fn emit(&mut self, kind: SyntaxKind, start: usize) {
		self.tokens.push(Token {
			kind,
			start: start as u32,
			end: self.pos as u32,
		});
	}

	/// End a token of `len` bytes.
	fn bump(&mut self, kind: SyntaxKind, len: usize) {
		let start = self.pos;
		self.pos += len;
		self.emit(kind, start);
	}

	fn interpolate(&mut self) {
		self.bump(TOKEN_INTERPOL_START, 2);
		self.context.push(Context::Interpolation { brackets: 0 });
	}

	fn at_interpolation(&self) -> bool {
		self.peek() == Some(b'$') && self.at(self.pos + 1) == Some(b'{')
	}

	/// Read up to the end of the next token or run of trivia. `Some(false)`
	/// is the end of the source, `None` an error.
	fn step(&mut self) -> Option<bool> {
		match self.context.last() {
			Some(&Context::String { multiline }) => {
				self.string(multiline)?;
				return Some(true);
			}
			Some(&Context::Path(kind)) => {
				if self.at_interpolation() {
					self.interpolate();
					return Some(true);
				}
				if self.is(self.pos, PATH) {
					self.path(kind, self.pos)?;
					return Some(true);
				}
				self.context.pop();
			}
			_ => {}
		}

		let start = self.pos;
		let Some(byte) = self.peek() else {
			return Some(false);
		};
		let next = self.at(start + 1);
		match byte {
			b'\t'..=b'\r' | b' ' => self.skip(SPACE),
			b'#' => {
				let rest = &self.bytes[start..];
				self.pos += rest.find_byte(b'\n').unwrap_or(rest.len());
			}
			b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'0'..=b'9' | b'.' | b'+' | b'-' => {
				self.word(byte, next)?;
			}
			b'"' => {
				self.bump(TOKEN_STRING_START, 1);
				self.context.push(Context::String { multiline: false });
			}
			b'\'' if next == Some(b'\'') => {
				self.bump(TOKEN_STRING_START, 2);
				self.context.push(Context::String { multiline: true });
			}
			b'/' => match next {
				Some(b'*') => {
					let mut end = start + 2;
					loop {
						end += self.bytes.get(end..)?.find_byte(b'*')? + 1;
						if self.at(end) == Some(b'/') {
							break;
						}
					}
					self.pos = end + 1;
				}
				Some(b'/') => self.bump(TOKEN_UPDATE, 2),
				Some(b'$') if self.at(start + 2) == Some(b'{') => {
					self.start_path(TOKEN_PATH_ABS, 1)?
				}
				_ if self.is(start + 1, PATH) => self.start_path(TOKEN_PATH_ABS, 1)?,
				_ => self.bump(TOKEN_DIV, 1),
			},
			b'~' if next == Some(b'/') => self.start_path(TOKEN_PATH_HOME, 2)?,
			b'$' if next == Some(b'{') => self.interpolate(),
			b'{' => {
				if let Some(Context::Interpolation { brackets }) = self.context.last_mut() {
					*brackets += 1;
				}
				self.bump(TOKEN_L_BRACE, 1);
			}
			b'}' => {
				let mut kind = TOKEN_R_BRACE;
				if let Some(Context::Interpolation { brackets }) = self.context.last_mut() {
					if *brackets == 0 {
						self.context.pop();
						kind = TOKEN_INTERPOL_END;
					} else {
						*brackets -= 1;
					}
				}
				self.bump(kind, 1);
			}
			b'<' => self.less(next)?,
			b'[' => self.bump(TOKEN_L_BRACK, 1),
			b']' => self.bump(TOKEN_R_BRACK, 1),
			b'(' => self.bump(TOKEN_L_PAREN, 1),
			b')' => self.bump(TOKEN_R_PAREN, 1),
			b'@' => self.bump(TOKEN_AT, 1),
			b':' => self.bump(TOKEN_COLON, 1),
			b';' => self.bump(TOKEN_SEMICOLON, 1),
			b',' => self.bump(TOKEN_COMMA, 1),
			b'?' => self.bump(TOKEN_QUESTION, 1),
			b'*' => self.bump(TOKEN_MUL, 1),
			b'=' if next == Some(b'=') => self.bump(TOKEN_EQUAL, 2),
			b'=' => self.bump(TOKEN_ASSIGN, 1),
			b'!' if next == Some(b'=') => self.bump(TOKEN_NOT_EQUAL, 2),
			b'!' => self.bump(TOKEN_INVERT, 1),
			b'>' if next == Some(b'=') => self.bump(TOKEN_MORE_OR_EQ, 2),
			b'>' => self.bump(TOKEN_MORE, 1),
			b'&' if next == Some(b'&') => self.bump(TOKEN_AND_AND, 2),
			b'|' if next == Some(b'>') => self.bump(TOKEN_PIPE_RIGHT, 2),
			b'|' if next == Some(b'|') => self.bump(TOKEN_OR_OR, 2),
			_ => {
				// Outside strings and comments, other Unicode is an error
				// unless it is whitespace.
				let char = self.src[start..].chars().next()?;
				if !char.is_whitespace() {
					return None;
				}
				self.pos += char.len_utf8();
			}
		}
		Some(true)
	}

	/// A token that starts like a relative path: a path, URI, identifier,
	/// keyword, number or one of the operators written with `.`, `+` and `-`.
	fn word(&mut self, byte: u8, next: Option<u8>) -> Option<()> {
		let start = self.pos;
		if byte == b'.' && next == Some(b'.') && self.at(start + 2) == Some(b'.') {
			self.bump(TOKEN_ELLIPSIS, 3);
			return Some(());
		}

		// Most names end at the first byte that only a path or URI goes on
		// after, so look for the rest of one only there. The parts of `a.b.c`
		// share what follows them, which is looked at once.
		let name = self.end_of(start + 1, NAME);
		let mut end = name;
		if start < self.plain_until {
			end = self.plain_until;
		} else if self.is(end, WORD) {
			end = self.end_of(end, WORD);
		}
		let mut uri = false;
		match self.at(end) {
			_ if start < self.plain_until => {}
			Some(b'/') => {
				let path = match self.at(end + 1) {
					None | Some(b'/' | b'*') => false,
					Some(b) if b.is_ascii() => CLASS[b as usize] & SPACE == 0,
					Some(_) => !self.src[end + 1..].starts_with(char::is_whitespace),
				};
				if path {
					return self.start_path(TOKEN_PATH_REL, 1);
				}
			}
			Some(b':') => {
				uri = self.is(end + 1, URI) && !self.bytes[start..end].contains(&b'_');
			}
			_ => self.plain_until = end,
		}

		match byte {
			b'0'..=b'9' => {
				self.pos += 1;
				self.skip(DIGIT);
				// `0` only starts a float if the point follows at once.
				if self.peek() == Some(b'.') && (byte != b'0' || self.pos == start + 1) {
					self.pos += 1;
					self.float(start)?;
				} else {
					self.emit(TOKEN_INTEGER, start);
				}
			}
			b'.' if self.is(start + 1, DIGIT) => {
				self.pos += 1;
				self.float(start)?;
			}
			b'.' => self.bump(TOKEN_DOT, 1),
			b'+' if next == Some(b'+') => self.bump(TOKEN_CONCAT, 2),
			b'+' => self.bump(TOKEN_ADD, 1),
			b'-' if next == Some(b'>') => self.bump(TOKEN_IMPLICATION, 2),
			b'-' => self.bump(TOKEN_SUB, 1),
			_ if uri => {
				self.skip(IDENT | URI);
				self.emit(TOKEN_URI, start);
			}
			_ => {
				self.pos = name;
				if self.peek() == Some(b'\'') {
					self.skip(IDENT);
				}
				let kind = match &self.bytes[start..self.pos] {
					b"assert" => TOKEN_ASSERT,
					b"else" => TOKEN_ELSE,
					b"if" => TOKEN_IF,
					b"in" => TOKEN_IN,
					b"inherit" => TOKEN_INHERIT,
					b"let" => TOKEN_LET,
					b"or" => TOKEN_OR,
					b"rec" => TOKEN_REC,
					b"then" => TOKEN_THEN,
					b"with" => TOKEN_WITH,
					_ => TOKEN_IDENT,
				};
				self.emit(kind, start);
			}
		}
		Some(())
	}

	/// The digits and exponent after the point of a float.
	fn float(&mut self, start: usize) -> Option<()> {
		self.skip(DIGIT);
		if matches!(self.peek(), Some(b'e' | b'E')) {
			self.pos += 1;
			if matches!(self.peek(), Some(b'-' | b'+')) {
				self.pos += 1;
			}
			if !self.is(self.pos, DIGIT) {
				return None;
			}
			self.skip(DIGIT);
		}
		self.emit(TOKEN_FLOAT, start);
		Some(())
	}

	/// `<` and what starts with it: `<|`, `<=` and search paths.
	fn less(&mut self, next: Option<u8>) -> Option<()> {
		let start = self.pos;
		if next == Some(b'|') {
			self.bump(TOKEN_PIPE_LEFT, 2);
			return Some(());
		}
		let mut end = start + 1;
		while self.is(end, PATH) || self.at(end) == Some(b'<') {
			end += 1;
		}
		if self.at(end) == Some(b'>') && self.is(start + 1, PATH) {
			self.pos += 1;
			self.skip(PATH);
			if self.peek() != Some(b'>') {
				return None;
			}
			self.pos += 1;
			self.emit(TOKEN_PATH_SEARCH, start);
		} else if next == Some(b'=') {
			self.bump(TOKEN_LESS_OR_EQ, 2);
		} else {
			self.bump(TOKEN_LESS, 1);
		}
		Some(())
	}

	/// A path whose first `len` bytes were recognised.
	fn start_path(&mut self, kind: SyntaxKind, len: usize) -> Option<()> {
		let start = self.pos;
		self.pos += len;
		self.context.push(Context::Path(kind));
		self.path(kind, start)
	}

	/// The part of a path up to its end or next interpolation.
	fn path(&mut self, kind: SyntaxKind, start: usize) -> Option<()> {
		self.skip(PATH);
		if !self.at_interpolation() {
			let text = &self.bytes[start..self.pos];
			if text.ends_with(b"/") || text.windows(2).any(|pair| pair == b"//") {
				return None;
			}
			self.context.pop();
			self.emit(kind, start);
		} else {
			self.emit(kind, start);
			self.interpolate();
		}
		Some(())
	}

	/// String content, and the interpolation or closing quote that ends it.
	fn string(&mut self, multiline: bool) -> Option<()> {
		let start = self.pos;
		loop {
			self.pos = if multiline {
				find_any(self.bytes, self.pos, [b'\'', b'$'])?
			} else {
				find_any(self.bytes, self.pos, [b'"', b'\\', b'$'])?
			};
			let byte = self.peek()?;
			let next = self.at(self.pos + 1);
			match byte {
				b'"' if !multiline => break,
				b'\\' if !multiline => {
					next?;
					self.pos += 2;
				}
				b'\'' if multiline => match next? {
					b'\'' => match self.at(self.pos + 2) {
						Some(b'\'' | b'$') => self.pos += 3,
						Some(b'\\') => {
							self.at(self.pos + 3)?;
							self.pos += 4;
						}
						_ => break,
					},
					_ => self.pos += 1,
				},
				b'$' if next == Some(b'$') => self.pos += 2,
				b'$' if next == Some(b'{') => {
					if self.pos > start {
						self.emit(TOKEN_STRING_CONTENT, start);
					}
					self.interpolate();
					return Some(());
				}
				_ => self.pos += 1,
			}
		}
		if self.pos > start {
			self.emit(TOKEN_STRING_CONTENT, start);
		}
		self.context.pop();
		self.bump(TOKEN_STRING_END, if multiline { 2 } else { 1 });
		Some(())
	}

	#[cfg(debug_assertions)]
	fn check_against_rnix(&self) {
		let mut offset = 0;
		let expected: Vec<_> = rnix::tokenize(self.src)
			.map(|(kind, text)| {
				let start = offset;
				offset += text.len() as u32;
				(kind, start, offset)
			})
			.filter(|(kind, ..)| !matches!(kind, TOKEN_WHITESPACE | TOKEN_COMMENT))
			.collect();
		let actual: Vec<_> = self
			.tokens
			.iter()
			.map(|token| (token.kind, token.start, token.end))
			.collect();
		assert_eq!(
			expected, actual,
			"the tokenizer disagrees with rnix on {:?}",
			self.src
		);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Random sequences of the fragments the tokenizer distinguishes: it must
	/// produce rnix's tokens or reject a source with an error to report, and
	/// so must the parser.
	#[test]
	fn matches_rnix_on_generated_sources() {
		const FRAGMENTS: &[&str] = &[
			"a",
			"b_c",
			"x-y'",
			"if",
			"or",
			"let",
			"inherit",
			"0",
			"07",
			"12",
			"1.",
			".5",
			"e",
			"e3",
			"E-",
			".",
			"..",
			"...",
			"/",
			"//",
			"/*",
			"*/",
			"*",
			"~",
			"~/",
			"<",
			">",
			"<|",
			"|>",
			"|",
			"||",
			"&",
			"&&",
			"=",
			"!",
			"?",
			":",
			"::",
			";",
			",",
			"@",
			"(",
			")",
			"[",
			"]",
			"{",
			"}",
			"${",
			"$",
			"$$",
			"\"",
			"'",
			"''",
			"'''",
			"''$",
			"''\\",
			"\\",
			"\n",
			" ",
			" ",
			"\t",
			"\r",
			"\u{b}",
			"#",
			"+",
			"++",
			"-",
			"->",
			"_",
			"%",
			"é",
			"\u{a0}",
			"\u{2003}",
			"http://x.y",
			"<nixpkgs/lib>",
			"./a",
			"../b/",
			"\0",
			"`",
			"^",
		];
		let mut seed = 0x9e37_79b9_7f4a_7c15u64;
		let mut random = move |bound: usize| {
			seed ^= seed << 13;
			seed ^= seed >> 7;
			seed ^= seed << 17;
			(seed % bound as u64) as usize
		};
		let mut accepted = 0;
		for _ in 0..200_000 {
			let src: String = (0..1 + random(9))
				.map(|_| FRAGMENTS[random(FRAGMENTS.len())])
				.collect();
			if crate::syntax::parse(&src).is_none() {
				assert!(!crate::syntax::errors(&src).is_empty());
			}
			match tokenize(&src) {
				// Debug builds compare the tokens in `tokenize` too; release
				// test runs rely on this comparison.
				Some(tokens) => {
					accepted += 1;
					let kinds = rnix::tokenize(&src)
						.map(|(kind, _)| kind)
						.filter(|kind| !matches!(kind, TOKEN_WHITESPACE | TOKEN_COMMENT));
					assert!(kinds.eq(tokens.iter().map(|token| token.kind)), "{src:?}");
				}
				// rnix's parser reports no error for some error tokens, as
				// in `(a /*`.
				None => assert!(
					rnix::tokenize(&src).any(|(kind, _)| kind == TOKEN_ERROR)
						|| !rnix::Root::parse(&src).errors().is_empty(),
					"rejected {src:?}, which rnix accepts"
				),
			}
		}
		assert!(accepted > 20_000, "only {accepted} sources were tokenized");
	}
}
