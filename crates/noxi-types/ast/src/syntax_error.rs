// ==============================================================================
// rnix parse errors -> LowerDiagnostic::SyntaxError
// ==============================================================================

use rnix::parser::ParseError;
use rnix::{SyntaxKind, TextRange, TextSize};

use crate::LowerDiagnostic;

/// Wanted-token lists longer than this are left out of the message.
const MAX_LISTED_KINDS: usize = 3;

/// Unexpected source longer than this (or multi-line) isn't quoted.
const MAX_QUOTED_LEN: usize = 20;

/// The parse errors of `parse` as diagnostics. Errors without a location
/// (end of file, recursion limit) point at the end of the text. Repeats
/// (rnix often reports one end of file several times) are dropped.
pub fn syntax_errors(parse: &rnix::Parse<rnix::Root>) -> Vec<LowerDiagnostic> {
	if parse.errors().is_empty() {
		return vec![];
	}

	let text = parse.syntax().text().to_string();
	let eof = TextRange::empty(TextSize::of(text.as_str()));

	let mut diags: Vec<LowerDiagnostic> = parse
		.errors()
		.iter()
		.map(|err| {
			let (range, message) = describe(err, &text, eof);
			LowerDiagnostic::SyntaxError { message, range }
		})
		.collect();
	diags.dedup();
	diags
}

fn describe(err: &ParseError, text: &str, eof: TextRange) -> (TextRange, String) {
	let unexpected = |range: TextRange| {
		let found = &text[range];
		if found.len() > MAX_QUOTED_LEN || found.contains('\n') {
			return "unexpected input".to_string();
		}
		format!("unexpected `{found}`")
	};

	match err {
		ParseError::Unexpected(range)
		| ParseError::UnexpectedExtra(range)
		| ParseError::UnexpectedDoubleBind(range) => (*range, unexpected(*range)),
		ParseError::UnexpectedWanted(_, range, wanted) => (
			*range,
			format!("{}{}", unexpected(*range), expected(wanted)),
		),
		ParseError::UnexpectedEOF => (eof, "unexpected end of file".into()),
		ParseError::UnexpectedEOFWanted(wanted) => {
			(eof, format!("unexpected end of file{}", expected(wanted)))
		}
		ParseError::DuplicatedArgs(range, ident) => {
			(*range, format!("argument `{ident}` is duplicated"))
		}
		ParseError::RecursionLimitExceeded => (eof, "nesting too deep to parse".into()),
		// `ParseError` is non-exhaustive.
		other => (eof, other.to_string()),
	}
}

/// `, expected a or b` for a short wanted list, else nothing.
fn expected(wanted: &[SyntaxKind]) -> String {
	if wanted.is_empty() || wanted.len() > MAX_LISTED_KINDS {
		return String::new();
	}

	let names: Vec<String> = wanted.iter().map(|k| kind_name(*k)).collect();
	format!(", expected {}", names.join(" or "))
}

/// `TOKEN_SEMICOLON` -> `semicolon`.
fn kind_name(kind: SyntaxKind) -> String {
	let debug = format!("{kind:?}");
	let bare = debug
		.trim_start_matches("TOKEN_")
		.trim_start_matches("NODE_");
	bare.to_lowercase().replace('_', " ")
}
