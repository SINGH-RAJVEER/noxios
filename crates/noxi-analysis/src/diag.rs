//! Diagnostics of the static analyses, their repairs, and how the command
//! line prints them.

use std::fmt::Write as _;
use std::ops::Range;

use serde_json::{Value as Json, json};

use crate::db::File;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
	/// The code fails whenever this part of it is evaluated.
	Error,
	/// The code probably does not do what it says.
	Warning,
}

impl Severity {
	pub fn name(self) -> &'static str {
		match self {
			Severity::Error => "error",
			Severity::Warning => "warning",
		}
	}
}

/// A replacement of a byte range of the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
	pub range: Range<usize>,
	pub text: String,
}

#[derive(Clone, Debug)]
pub struct Fix {
	pub title: String,
	pub edits: Vec<Edit>,
}

#[derive(Clone, Debug)]
pub struct Diagnostic {
	pub range: Range<usize>,
	pub severity: Severity,
	pub code: &'static str,
	pub message: String,
	pub notes: Vec<String>,
	pub fix: Option<Fix>,
}

impl Diagnostic {
	pub fn new(
		range: Range<usize>,
		severity: Severity,
		code: &'static str,
		message: String,
	) -> Self {
		Self {
			range,
			severity,
			code,
			message,
			notes: Vec::new(),
			fix: None,
		}
	}

	pub fn note(mut self, note: impl Into<String>) -> Self {
		self.notes.push(note.into());
		self
	}

	pub fn fix(mut self, title: impl Into<String>, edits: Vec<Edit>) -> Self {
		self.fix = Some(Fix {
			title: title.into(),
			edits,
		});
		self
	}

	/// The diagnostic as `file:line:column: severity[code]: message`, with
	/// the source line, its notes and the suggested repair.
	pub fn render(&self, file: &File<'_>) -> String {
		let (line, column) = file.line_col(self.range.start);
		let mut out = format!(
			"{}:{line}:{column}: {}[{}]: {}\n",
			file.display(),
			self.severity.name(),
			self.code,
			self.message
		);
		let (index, _) = file.lines.line_byte(self.range.start);
		let text = file.src.lines().nth(index).unwrap_or_default();
		let _ = writeln!(out, "{line:>6} | {text}");
		let width = file.src[self.range.clone()]
			.lines()
			.next()
			.map_or(1, |l| l.chars().count().max(1));
		let _ = writeln!(
			out,
			"       | {}{}",
			" ".repeat(column - 1),
			"^".repeat(width)
		);
		for note in &self.notes {
			let _ = writeln!(out, "       = note: {note}");
		}
		if let Some(fix) = &self.fix {
			let _ = writeln!(out, "       = help: {}", fix.title);
			for edit in &fix.edits {
				let (line, column) = file.line_col(edit.range.start);
				let old = &file.src[edit.range.clone()];
				let _ = writeln!(
					out,
					"         at {line}:{column}: replace {:?} with {:?}",
					old, edit.text
				);
			}
		}
		printable(&out)
	}

	pub fn to_json(&self, file: &File<'_>) -> Json {
		let (line, column) = file.line_col(self.range.start);
		let (end_line, end_column) = file.line_col(self.range.end);
		json!({
			"file": file.display(),
			"line": line,
			"column": column,
			"endLine": end_line,
			"endColumn": end_column,
			"severity": self.severity.name(),
			"code": self.code,
			"message": self.message,
			"notes": self.notes,
			"fix": self.fix.as_ref().map(|fix| json!({
				"title": fix.title,
				"edits": fix.edits.iter().map(|edit| {
					let (line, column) = file.line_col(edit.range.start);
					let (end_line, end_column) = file.line_col(edit.range.end);
					json!({
						"line": line,
						"column": column,
						"endLine": end_line,
						"endColumn": end_column,
						"text": edit.text,
					})
				}).collect::<Vec<_>>(),
			})),
		})
	}
}

/// `text` for a terminal: control characters that could move the cursor or
/// change how text looks, and the characters that reorder it, are replaced by
/// one visible character each, so columns stay the same.
pub fn printable(text: &str) -> String {
	text.chars()
		.map(|c| match c {
			'\n' | '\t' => c,
			'\0'..='\x1f' => char::from_u32(0x2400 + c as u32).unwrap_or('\u{fffd}'),
			'\x7f' => '\u{2421}',
			'\u{80}'..='\u{9f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => '\u{fffd}',
			_ => c,
		})
		.collect()
}

/// Apply non-overlapping edits to `src`.
pub fn apply_edits(src: &str, edits: &[Edit]) -> String {
	let mut edits: Vec<_> = edits.iter().collect();
	edits.sort_by_key(|edit| edit.range.start);
	let mut out = String::with_capacity(src.len());
	let mut at = 0;
	for edit in edits {
		if edit.range.start < at {
			continue;
		}
		out.push_str(&src[at..edit.range.start]);
		out.push_str(&edit.text);
		at = edit.range.end;
	}
	out.push_str(&src[at..]);
	out
}

/// A short form of source text for messages.
pub fn snippet(text: &str) -> String {
	let one_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
	if one_line.chars().count() > 40 {
		format!("{}...", one_line.chars().take(37).collect::<String>())
	} else {
		one_line
	}
}

/// The edit distance between two names, counting a swap of neighbouring
/// characters as one edit, for suggesting misspellings.
pub fn distance(a: &str, b: &str) -> usize {
	let a: Vec<char> = a.chars().collect();
	let b: Vec<char> = b.chars().collect();
	let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
	for (i, row) in d.iter_mut().enumerate() {
		row[0] = i;
	}
	for (j, cell) in d[0].iter_mut().enumerate() {
		*cell = j;
	}
	for i in 1..=a.len() {
		for j in 1..=b.len() {
			let cost = usize::from(a[i - 1] != b[j - 1]);
			d[i][j] = (d[i - 1][j] + 1)
				.min(d[i][j - 1] + 1)
				.min(d[i - 1][j - 1] + cost);
			if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
				d[i][j] = d[i][j].min(d[i - 2][j - 2] + 1);
			}
		}
	}
	d[a.len()][b.len()]
}

/// The closest of `names` to `name`, if it is close enough to be a typo.
pub fn closest<'n>(name: &str, names: impl Iterator<Item = &'n str>) -> Option<&'n str> {
	let limit = if name.chars().count() <= 4 { 1 } else { 2 };
	names
		.map(|candidate| (distance(name, candidate), candidate))
		.filter(|(d, _)| *d <= limit)
		.min()
		.map(|(_, candidate)| candidate)
}
