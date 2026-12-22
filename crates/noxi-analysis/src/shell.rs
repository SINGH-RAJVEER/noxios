//! Shell code inside Nix strings: `${...}` that the author meant for the
//! shell but Nix reads as an interpolation, and the reverse, an escaped
//! `''${name}` that hides the Nix value the author meant.
//!
//! Only strong evidence is reported. A forward case is reported when Nix
//! cannot accept what the shell syntax turns into (a parse error, an
//! interpolated number, function or Boolean, an undefined name) or turns it
//! into something no Nix author writes in an interpolation (a URI literal
//! from `${var:-default}`, a bare relative path from `${var/a/b}`). A
//! reverse case is reported only when the name is bound by a `let` that the
//! shell code does not set and that no enclosing set exports as an
//! environment variable.

use noxi_eval::syntax::ast::{self, AstNode, UnaryOpKind};
use rnix::SyntaxKind;

use crate::diag::{Diagnostic, Edit, Severity};
use crate::scope::{DefKind, Resolution, Scopes};

/// Bash parameter expansion syntax that is not Nix: what `text`, the code
/// right after `${`, means to the shell.
pub fn shell_expansion(text: &str) -> Option<&'static str> {
	let line = text.split('\n').next().unwrap_or_default();
	let body = &line[..line.find('}')?];
	let is_name = |s: &str| {
		!s.is_empty()
			&& s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
			&& !s.starts_with(|c: char| c.is_ascii_digit())
	};
	if matches!(body, "@" | "*" | "#" | "?" | "$" | "!" | "-") {
		return Some("a special shell parameter");
	}
	if !body.is_empty() && body.chars().all(|c| c.is_ascii_digit()) {
		return Some("a positional shell parameter");
	}
	if let Some(rest) = body.strip_prefix('#') {
		let name = rest.trim_end_matches("[@]").trim_end_matches("[*]");
		if is_name(name) {
			return Some("the length of a shell variable");
		}
	}
	if let Some(rest) = body.strip_prefix('!') {
		let name = rest
			.trim_end_matches("[@]")
			.trim_end_matches("[*]")
			.trim_end_matches(['@', '*']);
		if is_name(name) {
			return Some("an indirect shell expansion");
		}
	}
	let end = body
		.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
		.unwrap_or(body.len());
	let (name, op) = body.split_at(end);
	if !is_name(name) || op.is_empty() {
		return None;
	}
	if op.starts_with('[') && (op.contains(']')) {
		return Some("a shell array element");
	}
	if op.starts_with(":-") || op.starts_with(":=") || op.starts_with(":?") || op.starts_with(":+")
	{
		return Some("a shell default-value expansion");
	}
	if op.starts_with(':') && op[1..].starts_with(|c: char| c.is_ascii_digit() || c == ' ') {
		return Some("a shell substring expansion");
	}
	if op.starts_with(['%', '#', '/', '^', ',', '@']) {
		return Some("a shell pattern or case expansion");
	}
	None
}

fn upper_shell_name(name: &str) -> bool {
	name.chars().any(|c| c.is_ascii_uppercase())
		&& name
			.chars()
			.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// Whether a string is shell code by where it is: the value of a phase,
/// hook or script attribute, or the argument of a script writer.
fn shell_context(node: ast::AnyNode<'_>) -> bool {
	let mut current = node.parent();
	while let Some(parent) = current {
		if let Some(binding) = parent.cast::<ast::AttrpathValue>() {
			let name = binding
				.attrpath()
				.and_then(|p| p.attrs().last())
				.map(|a| a.text().to_owned())
				.unwrap_or_default();
			return name.ends_with("Phase")
				|| name.ends_with("Hook")
				|| name.starts_with("pre")
				|| name.starts_with("post")
				|| name.contains("script")
				|| name.contains("Script")
				|| name.contains("ommand")
				|| name == "text";
		}
		if let Some(apply) = parent.cast::<ast::Apply>() {
			let function = apply
				.lambda()
				.map(|f| f.text().to_owned())
				.unwrap_or_default();
			let last = function.rsplit('.').next().unwrap_or_default();
			if last.starts_with("writeShellScript")
				|| last.starts_with("writeScript")
				|| last.starts_with("runCommand")
				|| last == "writeShellApplication"
			{
				return true;
			}
		}
		if parent.cast::<ast::Lambda>().is_some() || parent.cast::<ast::LetIn>().is_some() {
			return false;
		}
		current = parent.parent();
	}
	false
}

/// The escape for a literal `${` in a string.
fn escape(multiline: bool) -> &'static str {
	if multiline { "''" } else { "\\" }
}

fn forward(scopes: &Scopes<'_>, string: ast::Str<'_>, out: &mut Vec<Diagnostic>) {
	let multiline = string.is_multiline();
	for child in string.child_nodes() {
		let Some(interpol) = child.cast::<ast::Interpol>() else {
			continue;
		};
		let Some(expr) = interpol.expr() else {
			continue;
		};
		let text = interpol.text();
		let meaning = match expr {
			ast::Expr::Literal(literal) => match literal.kind() {
				ast::LiteralKind::Integer(_) => Some((
					"a positional shell parameter",
					"Nix reads it as an interpolated integer, which fails".to_owned(),
					Severity::Error,
				)),
				ast::LiteralKind::Uri(_) => shell_expansion(&text[2..]).map(|meaning| {
					(
						meaning,
						"Nix reads it as a URI literal and inserts the text unchanged".to_owned(),
						Severity::Error,
					)
				}),
				ast::LiteralKind::Float(_) => None,
			},
			ast::Expr::UnaryOp(op) if op.operator() == Some(UnaryOpKind::Invert) => Some((
				"an indirect shell expansion",
				"Nix reads it as a negated Boolean, which cannot be interpolated".to_owned(),
				Severity::Error,
			)),
			ast::Expr::PathRel(path) if !path.text().starts_with('.') => Some((
				"a shell substitution expansion",
				"Nix reads it as a relative path and copies that file to the store".to_owned(),
				Severity::Error,
			)),
			ast::Expr::Apply(apply)
				if matches!(apply.lambda(), Some(ast::Expr::Ident(_)))
					&& matches!(apply.argument(), Some(ast::Expr::List(_)))
					&& apply.lambda().map(|f| f.text_range().end())
						== apply.argument().map(|a| a.text_range().start()) =>
			{
				Some((
					"a shell array element",
					"Nix reads it as a function call with a list".to_owned(),
					Severity::Error,
				))
			}
			ast::Expr::Ident(ident) if upper_shell_name(ident.text()) => {
				let reference = scopes
					.refs
					.iter()
					.find(|r| r.ident.text_range() == ident.text_range());
				match reference.map(|r| &r.resolution) {
					Some(Resolution::Unbound) => Some((
						"a shell variable",
						format!(
							"Nix reads it as the Nix variable `{}`, which is undefined",
							ident.text()
						),
						Severity::Error,
					)),
					Some(Resolution::With(_)) if shell_context(string.any()) => Some((
						"a shell variable",
						format!(
							"Nix reads it as the Nix variable `{}`, which only a `with` set could supply",
							ident.text()
						),
						Severity::Warning,
					)),
					_ => None,
				}
			}
			_ => None,
		};
		let Some((meaning, consequence, severity)) = meaning else {
			continue;
		};
		let start = usize::from(interpol.text_range().start());
		let end = usize::from(interpol.text_range().end());
		let escape = escape(multiline);
		out.push(
			Diagnostic::new(
				start..end,
				severity,
				"shell-expansion",
				format!("`{text}` looks like {meaning}, but {consequence}"),
			)
			.note(format!(
				"to pass it to the shell, escape it as `{escape}{text}`"
			))
			.fix(
				format!("escape it for the shell: `{escape}{text}`"),
				vec![Edit {
					range: start..start,
					text: escape.to_owned(),
				}],
			),
		);
	}
}

/// Whether the shell code in `text` sets `name` itself.
fn shell_sets(text: &str, name: &str) -> bool {
	let words: Vec<&str> = text
		.split(|c: char| c.is_whitespace() || c == ';' || c == '(' || c == ')')
		.filter(|w| !w.is_empty())
		.collect();
	for (i, word) in words.iter().enumerate() {
		if word.starts_with(&format!("{name}="))
			|| word.starts_with(&format!("{name}+="))
			|| word.starts_with(&format!("{name}["))
		{
			return true;
		}
		if matches!(
			*word,
			"for" | "read" | "local" | "export" | "declare" | "typeset" | "readonly" | "select"
		) && words[i + 1..]
			.iter()
			.take(4)
			.any(|w| w.trim_start_matches('-').split('=').next() == Some(name))
		{
			return true;
		}
	}
	false
}

/// Whether an enclosing attribute set has attribute `name`, which
/// `mkDerivation` and similar functions export to the builder's environment.
fn exported(node: ast::AnyNode<'_>, name: &str) -> bool {
	let mut current = node.parent();
	while let Some(parent) = current {
		if let Some(set) = parent.cast::<ast::AttrSet>() {
			use noxi_eval::syntax::ast::HasEntry;
			for entry in set.entries() {
				let names: Vec<String> = match entry {
					ast::Entry::AttrpathValue(binding) => binding
						.attrpath()
						.and_then(|p| p.attrs().next())
						.map(|a| a.text().to_owned())
						.into_iter()
						.collect(),
					ast::Entry::Inherit(inherit) => {
						inherit.attrs().map(|a| a.text().to_owned()).collect()
					}
				};
				if names.iter().any(|n| n == name) {
					return true;
				}
			}
		}
		current = parent.parent();
	}
	false
}

/// Whether a string is documentation or a pattern, where a literal `${name}`
/// is the point: an option's `description`, `defaultText` or `example`, the
/// text of `literalExpression` and similar, or the patterns of
/// `replaceStrings`.
fn literal_context(node: ast::AnyNode<'_>) -> bool {
	let mut current = node.parent();
	while let Some(parent) = current {
		if let Some(binding) = parent.cast::<ast::AttrpathValue>() {
			let name = binding
				.attrpath()
				.and_then(|p| p.attrs().last())
				.map(|a| a.text().to_owned())
				.unwrap_or_default();
			if matches!(
				name.as_str(),
				"description" | "longDescription" | "defaultText" | "example"
			) {
				return true;
			}
		}
		if let Some(apply) = parent.cast::<ast::Apply>() {
			let mut function = apply.lambda();
			while let Some(ast::Expr::Apply(inner)) = function {
				function = inner.lambda();
			}
			let name = function.map(|f| f.text().to_owned()).unwrap_or_default();
			let last = name.rsplit('.').next().unwrap_or_default();
			if matches!(
				last,
				"replaceStrings"
					| "literalExpression"
					| "literalExample"
					| "literalMD"
					| "mdDoc"
					| "literalCode"
			) {
				return true;
			}
		}
		if parent.cast::<ast::Lambda>().is_some() {
			return false;
		}
		current = parent.parent();
	}
	false
}

fn reverse(scopes: &Scopes<'_>, string: ast::Str<'_>, out: &mut Vec<Diagnostic>) {
	if literal_context(string.any()) {
		return;
	}
	let multiline = string.is_multiline();
	let escape = escape(multiline);
	let whole = string.text();
	for part in string.parts() {
		let ast::InterpolPart::Literal(token) = part else {
			continue;
		};
		let text = token.text();
		let base = usize::from(token.text_range().start());
		let pattern = format!("{escape}${{");
		let mut from = 0;
		while let Some(found) = text[from..].find(&pattern) {
			let at = from + found;
			from = at + pattern.len();
			// `'''${` is an escaped `''` followed by an interpolation.
			if multiline && text[..at].ends_with('\'') {
				continue;
			}
			let rest = &text[from..];
			let Some(close) = rest.find('}') else {
				continue;
			};
			let name = &rest[..close];
			if name.is_empty()
				|| !name
					.chars()
					.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '\'')
				|| upper_shell_name(name)
			{
				continue;
			}
			let offset = (base + at) as u32;
			let scope = scopes.scope_at(offset);
			let Resolution::Lexical(def) = scopes.resolve(name, scope) else {
				continue;
			};
			let def = &scopes.defs[def];
			if def.kind != DefKind::Let || shell_sets(whole, name) || exported(string.any(), name) {
				continue;
			}
			let start = base + at;
			let end = base + from + close + 1;
			let literal = &text[at..from + close + 1];
			out.push(
				Diagnostic::new(
					start..end,
					Severity::Warning,
					"escaped-interpolation",
					format!(
						"`{literal}` passes `${{{name}}}` to the shell, but `{name}` is a Nix `let` binding here that the shell code does not set"
					),
				)
				.note(format!(
					"the shell will expand an unset variable to nothing; to insert the Nix value write `${{{name}}}`"
				))
				.fix(
					format!("interpolate the Nix binding: `${{{name}}}`"),
					vec![Edit {
						range: start..start + escape.len(),
						text: String::new(),
					}],
				),
			);
		}
	}
}

/// The diagnostics of a parsed file.
pub fn check(scopes: &Scopes<'_>) -> Vec<Diagnostic> {
	let mut out = Vec::new();
	for node in scopes.tree.expr().descendants() {
		let Some(string) = node.cast::<ast::Str>() else {
			continue;
		};
		// Attribute names that are strings are not shell code.
		if node
			.parent()
			.is_some_and(|p| p.kind() == SyntaxKind::NODE_ATTRPATH)
		{
			continue;
		}
		forward(scopes, string, &mut out);
		reverse(scopes, string, &mut out);
	}
	out
}

/// For a file that does not parse, the interpolations whose text is shell
/// syntax that Nix cannot parse.
pub fn check_unparsed(src: &str) -> Vec<Diagnostic> {
	let mut out = Vec::new();
	let mut offset = 0;
	// Whether each open string is an indented string.
	let mut strings: Vec<bool> = Vec::new();
	let mut pending_quote = None;
	for (kind, text) in rnix::tokenize(src) {
		match kind {
			SyntaxKind::TOKEN_STRING_START => {
				strings.push(text == "''");
				pending_quote = None;
			}
			SyntaxKind::TOKEN_STRING_END => {
				strings.pop();
			}
			SyntaxKind::TOKEN_INTERPOL_START if !strings.is_empty() => {
				let multiline = *strings.last().unwrap();
				pending_quote = Some(multiline);
				if let Some(meaning) = shell_expansion(&src[offset + 2..]) {
					let line_end = src[offset..].find('\n').map_or(src.len(), |e| offset + e);
					let end = src[offset..line_end]
						.find('}')
						.map_or(line_end, |e| offset + e + 1);
					let literal = &src[offset..end];
					let escape = escape(multiline);
					out.push(
						Diagnostic::new(
							offset..end,
							Severity::Error,
							"shell-expansion",
							format!(
								"`{literal}` is {meaning}, which is not Nix syntax, so the file does not parse"
							),
						)
						.note(format!(
							"to pass it to the shell, escape it as `{escape}{literal}`"
						))
						.fix(
							format!("escape it for the shell: `{escape}{literal}`"),
							vec![Edit {
								range: offset..offset,
								text: escape.to_owned(),
							}],
						),
					);
				}
			}
			_ => {}
		}
		let _ = pending_quote;
		offset += text.len();
	}
	out
}
