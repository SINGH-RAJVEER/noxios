// ==============================================================================
// Static lints: unused names, needless `with`/`rec`, deprecated syntax
// ==============================================================================

use std::iter;

use rnix::ast;
use rnix::{SyntaxKind, TextRange};
use rowan::ast::AstNode;
use rustc_hash::FxHashSet as HashSet;
use smol_str::SmolStr;

use crate::nameres::{NameResolution, ResolveResult};
use crate::{Expr, ExprId, LowerDiagnostic, Module, ModuleSourceMap, NameId, NameKind, Pat};

/// A lint finding. Its span lives in [`LowerDiagnostic::Lint`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lint {
	/// A `let` binding nothing refers to.
	UnusedBinding { name: SmolStr },
	/// A `{ a, b }:` formal nothing refers to. `args` names the `@` binding
	/// it may still be used through; `ellipsis` marks a `...` pattern, which
	/// still accepts the attribute if the formal is removed.
	UnusedFormal {
		name: SmolStr,
		args: Option<SmolStr>,
		ellipsis: bool,
	},
	/// No name in the body of this `with` resolves through it.
	UnusedWith,
	/// No binding of this `rec` attrset refers to another.
	UnnecessaryRec,
	/// A formal appears twice in one pattern (Nix rejects it).
	DuplicateFormal { name: SmolStr },
	/// Deprecated unquoted URL literal.
	UrlLiteral,
	/// Deprecated `let { body = ...; }`.
	LegacyLet,
	/// `inherit;` with no names.
	EmptyInherit,
}

/// Prefix marking a name as intentionally unused.
const UNUSED_PREFIX: char = '_';

/// Lints of a module, skipped when the source failed to parse: names in a
/// broken file are often unused only because its text is incomplete.
pub fn lints(
	root: &rnix::Root,
	module: &Module,
	source_map: &ModuleSourceMap,
	name_res: &NameResolution,
) -> Vec<LowerDiagnostic> {
	let unparsed = module
		.lower_diagnostics
		.iter()
		.any(|d| matches!(d, LowerDiagnostic::SyntaxError { .. }));
	if unparsed {
		return vec![];
	}

	let mut out = Vec::new();
	syntax_lints(root, &mut out);
	// Names used only inside a legacy let (lowered as missing) look unused.
	if !out.iter().any(|(lint, _)| *lint == Lint::LegacyLet) {
		usage_lints(root, module, source_map, name_res, &mut out);
	}
	out.sort_by_key(|(_, range)| range.start());

	out.into_iter()
		.map(|(lint, range)| LowerDiagnostic::Lint { lint, range })
		.collect()
}

type Found = Vec<(Lint, TextRange)>;

/// Lints visible in the syntax tree alone.
fn syntax_lints(root: &rnix::Root, out: &mut Found) {
	for node in root.syntax().descendants() {
		if is_url_literal(&node) {
			out.push((Lint::UrlLiteral, node.text_range()));
		} else if let Some(legacy) = ast::LegacyLet::cast(node.clone()) {
			let range = legacy
				.let_token()
				.map_or(node.text_range(), |t| t.text_range());
			out.push((Lint::LegacyLet, range));
		} else if let Some(inherit) = ast::Inherit::cast(node.clone()) {
			if inherit.attrs().next().is_none() {
				out.push((Lint::EmptyInherit, node.text_range()));
			}
		} else if let Some(pattern) = ast::Pattern::cast(node) {
			duplicate_formals(&pattern, out);
		}
	}
}

fn is_url_literal(node: &rnix::SyntaxNode) -> bool {
	node.kind() == SyntaxKind::NODE_LITERAL
		&& node
			.first_token()
			.is_some_and(|t| t.kind() == SyntaxKind::TOKEN_URI)
}

fn duplicate_formals(pattern: &ast::Pattern, out: &mut Found) {
	let mut seen = HashSet::default();
	if let Some(bind) = pattern.pat_bind().and_then(|b| b.ident()) {
		seen.insert(bind.to_string());
	}

	for ident in pattern.pat_entries().filter_map(|e| e.ident()) {
		let name = ident.to_string();
		if !seen.insert(name.clone()) {
			let name = name.into();
			out.push((Lint::DuplicateFormal { name }, ident.syntax().text_range()));
		}
	}
}

/// Lints that need name resolution.
fn usage_lints(
	root: &rnix::Root,
	module: &Module,
	source_map: &ModuleSourceMap,
	name_res: &NameResolution,
	out: &mut Found,
) {
	let span = |id: NameId| source_map.nodes_for_name(id).next().map(|p| p.text_range());
	let used_withs: HashSet<ExprId> = name_res
		.iter()
		.filter_map(|(_, res)| match res {
			ResolveResult::WithExprs(inner, outer) => Some(iter::once(*inner).chain(outer.clone())),
			_ => None,
		})
		.flatten()
		.collect();

	for (id, name) in module.names() {
		if name.kind != NameKind::LetIn || !unused(name_res, id, &name.text) {
			continue;
		}
		let Some(range) = span(id) else { continue };
		let name = name.text.clone();
		out.push((Lint::UnusedBinding { name }, range));
	}

	for (expr, kind) in module.exprs() {
		let node = || {
			source_map
				.node_for_expr(expr)
				.map(|p| p.to_node(root.syntax()))
		};
		match kind {
			Expr::Lambda {
				param,
				pat: Some(pat),
				..
			} => {
				let args = param.map(|p| module[p].text.clone());
				for (id, range) in unused_formals(module, name_res, pat, &span) {
					let name = module[id].text.clone();
					let args = args.clone();
					out.push((
						Lint::UnusedFormal {
							name,
							args,
							ellipsis: pat.ellipsis,
						},
						range,
					));
				}
			}
			Expr::With { .. } if !used_withs.contains(&expr) => {
				let Some(with) = node().and_then(ast::With::cast) else {
					continue;
				};
				out.push((Lint::UnusedWith, with_header(&with)));
			}
			Expr::AttrSet {
				is_rec: true,
				bindings,
			} => {
				let referenced = bindings
					.statics
					.iter()
					.any(|(id, _)| !name_res.refs_to(*id).is_empty());
				if referenced {
					continue;
				}
				let Some(rec) = node()
					.and_then(ast::AttrSet::cast)
					.and_then(|set| set.rec_token())
				else {
					continue;
				};
				out.push((Lint::UnnecessaryRec, rec.text_range()));
			}
			_ => {}
		}
	}
}

/// Unused, uniquely named formals of `pat` with their spans. Duplicates are
/// left to [`Lint::DuplicateFormal`]: only the last one can be referenced.
fn unused_formals(
	module: &Module,
	name_res: &NameResolution,
	pat: &Pat,
	span: &impl Fn(NameId) -> Option<TextRange>,
) -> Vec<(NameId, TextRange)> {
	let ids: Vec<NameId> = pat.fields.iter().filter_map(|(id, _)| *id).collect();
	let count = |text: &SmolStr| ids.iter().filter(|&&id| module[id].text == *text).count();

	ids.iter()
		.filter(|&&id| {
			let text = &module[id].text;
			count(text) == 1 && unused(name_res, id, text)
		})
		.filter_map(|&id| Some((id, span(id)?)))
		.collect()
}

/// Whether `id` is never referenced and not marked as intentionally unused.
fn unused(name_res: &NameResolution, id: NameId, text: &str) -> bool {
	!text.is_empty() && !text.starts_with(UNUSED_PREFIX) && name_res.refs_to(id).is_empty()
}

/// `with env;` without its body.
fn with_header(with: &ast::With) -> TextRange {
	let node = with.syntax().text_range();
	let end = with
		.semicolon_token()
		.map_or(node.end(), |t| t.text_range().end());
	TextRange::new(node.start(), end)
}
