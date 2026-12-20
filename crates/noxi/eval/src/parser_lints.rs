//! Parser warnings from CppNix 2.35.2's `parser.y` and `ExprCall::warnIfCursedOr`.
//! These diagnostics are separate from evaluator errors and trace rendering.

use std::fmt::Write;

use rnix::SyntaxKind::*;

use crate::syntax::ast::{self, AstNode, InterpolPart};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Severity {
	#[default]
	Ignore,
	Warn,
	Fatal,
}

impl Severity {
	pub fn from_setting(value: &str) -> Self {
		match value {
			"warn" => Self::Warn,
			"fatal" => Self::Fatal,
			_ => Self::Ignore,
		}
	}
}

#[derive(Clone, Debug, Default)]
pub struct Settings {
	pub absolute_paths: Severity,
	pub short_paths: Severity,
	pub urls: Severity,
}

#[derive(Debug)]
pub struct Diagnostic {
	pub severity: Severity,
	pub message: String,
	pub offset: usize,
	/// Cursed-or warnings use a single position without a source excerpt.
	pub excerpt: bool,
}

impl Diagnostic {
	pub fn render(&self, code: &str, name: &str) -> String {
		let before = &code[..self.offset];
		let line = before.bytes().filter(|&b| b == b'\n').count() + 1;
		let column = before.rsplit('\n').next().unwrap_or_default().len() + 1;
		let prefix = if self.severity == Severity::Fatal {
			"error: "
		} else {
			"warning: "
		};
		if !self.excerpt {
			return format!("{prefix}at {name}:{line}:{column}: {}\n", self.message);
		}
		let indent = " ".repeat(prefix.len());
		let mut out = format!(
			"{prefix}{}\n{indent}at {name}:{line}:{column}:\n",
			self.message
		);
		let lines: Vec<_> = code.split('\n').collect();
		for number in line.saturating_sub(1).max(1)..=(line + 1).min(lines.len()) {
			let text = lines[number - 1].trim_end_matches('\r');
			write!(out, "{indent}{number:>6}|").unwrap();
			if !text.is_empty() {
				write!(out, " {text}").unwrap();
			}
			out.push('\n');
			if number == line {
				writeln!(out, "{indent}      | {}^", " ".repeat(column - 1)).unwrap();
			}
		}
		out
	}
}

impl Settings {
	/// Check text without compiling or evaluating it. Malformed syntax is left to the parser.
	pub fn check_text(&self, code: &str) -> Vec<Diagnostic> {
		let code = crate::line_endings::normalize(code);
		match crate::syntax::parse(&code) {
			Some(tree) => self.check(&tree.expr()),
			None => Vec::new(),
		}
	}

	pub fn check(&self, expr: &ast::Expr) -> Vec<Diagnostic> {
		if self.absolute_paths == Severity::Ignore
			&& self.short_paths == Severity::Ignore
			&& self.urls == Severity::Ignore
			&& !has_or_ident(expr)
		{
			return Vec::new();
		}
		let mut out = Vec::new();
		for node in expr.descendants() {
			let offset = || u32::from(node.text_range().start()) as usize;
			let diagnostic = match node.kind() {
				NODE_PATH_ABS if self.absolute_paths != Severity::Ignore => {
					let path = node.cast::<ast::PathAbs>().unwrap();
					self.path(path.parts(), self.absolute_paths, "absolute", offset())
				}
				NODE_PATH_HOME if self.absolute_paths != Severity::Ignore => {
					let path = node.cast::<ast::PathHome>().unwrap();
					self.path(path.parts(), self.absolute_paths, "home", offset())
				}
				NODE_PATH_REL if self.short_paths != Severity::Ignore => {
					let path = node.cast::<ast::PathRel>().unwrap();
					self.path(path.parts(), self.short_paths, "relative", offset())
				}
				NODE_LITERAL if self.urls != Severity::Ignore => {
					match node.cast::<ast::Literal>().unwrap().kind() {
						ast::LiteralKind::Uri(uri) => Some(Diagnostic {
							severity: self.urls,
							message: format!(
								"URL literals are {}. Consider using a string literal \"{}\" instead (lint-url-literals)",
								if self.urls == Severity::Fatal {
									"disallowed"
								} else {
									"discouraged"
								},
								uri.text()
							),
							offset: offset(),
							excerpt: true,
						}),
						_ => None,
					}
				}
				NODE_APPLY => {
					let apply = node.cast::<ast::Apply>().unwrap();
					if !matches!(apply.argument(), Some(ast::Expr::Ident(ident)) if ident.text() == "or")
					{
						continue;
					}
					let consumed = node.parent().is_some_and(|parent| {
						if parent.kind() == NODE_LIST {
							return true;
						}
						if let Some(outer) = parent.cast::<ast::Apply>() {
							return outer.argument().is_some_and(|arg| arg.id() == node.id());
						}
						if let Some(select) = parent.cast::<ast::Select>() {
							return select
								.default_expr()
								.is_some_and(|arg| arg.id() == node.id());
						}
						false
					});
					consumed.then(|| Diagnostic {
						severity: Severity::Warn,
						message: format!("This expression uses `or` as an identifier in a way that will change in a future Nix release.\nWrap this entire expression in parentheses to preserve its current meaning:\n    ({apply})\nGive feedback at https://github.com/NixOS/nix/pull/11121"),
						offset: offset(),
						excerpt: false,
					})
				}
				_ => None,
			};
			if let Some(diagnostic) = diagnostic {
				out.push(diagnostic);
			}
		}
		out.sort_by_key(|diagnostic| diagnostic.offset);
		out
	}

	fn path(
		&self,
		parts: Vec<InterpolPart<'_, ast::SyntaxToken<'_>>>,
		severity: Severity,
		kind: &str,
		offset: usize,
	) -> Option<Diagnostic> {
		if severity == Severity::Ignore {
			return None;
		}
		let Some(InterpolPart::Literal(first)) = parts.first() else {
			return None;
		};
		let literal = first.text();
		let message = if kind == "relative" {
			if literal.starts_with('.') {
				return None;
			}
			format!(
				"relative path literal '{literal}' should be prefixed with '.' for clarity: './{literal}' (lint-short-path-literals)"
			)
		} else {
			format!(
				"{kind} path literals are not portable. Consider replacing path literal '{literal}' by a string, relative path, or parameter (lint-absolute-path-literals)"
			)
		};
		Some(Diagnostic {
			severity,
			message,
			offset,
			excerpt: true,
		})
	}
}

fn has_or_ident(expr: &ast::Expr) -> bool {
	expr.descendants()
		.any(|node| node.kind() == NODE_IDENT && node.text() == "or")
}
