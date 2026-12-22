//! Name resolution explanations, the ambiguous-`with` lint and the rewrite
//! of a `with` into explicit names.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use noxi_eval::syntax::ast::{self, AstNode};
use serde_json::{Value as Json, json};

use crate::db::File;
use crate::diag::{Diagnostic, Edit, Severity, snippet};
use crate::scope::{DefId, Resolution, ScopeId, Scopes, is_feature_builtin};

fn position(file: &File<'_>, offset: usize) -> String {
	let (line, column) = file.line_col(offset);
	format!("{}:{line}:{column}", file.display())
}

fn with_label(scopes: &Scopes<'_>, file: &File<'_>, scope: ScopeId) -> (String, String) {
	let with = scopes.with_node(scope).expect("a with scope");
	let namespace = with
		.namespace()
		.map(|n| snippet(n.text()))
		.unwrap_or_default();
	(
		format!("with {namespace};"),
		position(file, usize::from(with.text_range().start())),
	)
}

fn def_json(scopes: &Scopes<'_>, file: &File<'_>, def: DefId) -> Json {
	let def = &scopes.defs[def];
	json!({
		"kind": def.kind.describe(),
		"name": def.name,
		"inherited": def.inherited,
		"location": position(file, usize::from(def.range.start())),
	})
}

fn def_line(scopes: &Scopes<'_>, file: &File<'_>, def: DefId) -> String {
	let d = &scopes.defs[def];
	format!(
		"{}{} `{}` at {}",
		d.kind.describe(),
		if d.inherited { " (inherited)" } else { "" },
		d.name,
		position(file, usize::from(d.range.start()))
	)
}

/// Explain the name at `offset`: a use, or the binding of a name.
pub fn explain(scopes: &Scopes<'_>, file: &File<'_>, offset: usize) -> Option<(String, Json)> {
	let offset32 = offset as u32;
	if let Some(reference) = scopes.reference_at(offset32) {
		return Some(explain_use(scopes, file, reference));
	}
	let def = scopes.def_at(offset32)?;
	Some(explain_def(scopes, file, def))
}

fn explain_use(
	scopes: &Scopes<'_>,
	file: &File<'_>,
	reference: &crate::scope::Ref<'_>,
) -> (String, Json) {
	let name = reference.name;
	let at = position(file, usize::from(reference.ident.text_range().start()));
	let (defs, withs) = scopes.candidates(name, reference.scope);
	let mut text = format!("`{name}` at {at}");
	if reference.inherited {
		text.push_str(
			" (read by `inherit`, so it is looked up outside the set or `let` that inherits it)",
		);
	}
	text.push('\n');
	let with_list = |text: &mut String, withs: &[ScopeId]| {
		for (i, &with) in withs.iter().enumerate() {
			let (label, location) = with_label(scopes, file, with);
			let _ = writeln!(text, "  {}. `{label}` at {location}", i + 1);
		}
	};
	let resolution;
	match &reference.resolution {
		Resolution::Lexical(def) => {
			resolution = json!({"kind": "lexical", "binding": def_json(scopes, file, *def)});
			let _ = writeln!(text, "resolved: {}", def_line(scopes, file, *def));
			let shadowed: Vec<_> = defs.iter().skip(1).collect();
			if !shadowed.is_empty() || !withs.is_empty() || crate::scope::is_global(name) {
				text.push_str("shadows:\n");
				for &&def in &shadowed {
					let _ = writeln!(
						text,
						"  - {} (an outer binding of the same name)",
						def_line(scopes, file, def)
					);
				}
				for &with in &withs {
					let (label, location) = with_label(scopes, file, with);
					let _ = writeln!(
						text,
						"  - `{label}` at {location}, even if its set has attribute `{name}`"
					);
				}
				if crate::scope::is_global(name) {
					let _ = writeln!(text, "  - the builtin `{name}`");
				}
			}
			text.push_str(
				"why: a lexical binding (`let`, `rec`, function argument) always takes precedence over `with`, however they are nested; among lexical bindings the innermost wins\n",
			);
		}
		Resolution::Global => {
			resolution = json!({"kind": "builtin"});
			let _ = writeln!(text, "resolved: the builtin `{name}`");
			if !withs.is_empty() {
				text.push_str("shadows:\n");
				for &with in &withs {
					let (label, location) = with_label(scopes, file, with);
					let _ = writeln!(
						text,
						"  - `{label}` at {location}, even if its set has attribute `{name}`"
					);
				}
			}
			text.push_str(
				"why: builtins that are in scope without `builtins.` are bindings of the outermost scope, and any binding takes precedence over `with`\n",
			);
		}
		Resolution::With(candidates) => {
			resolution = json!({"kind": "with", "candidates": candidates.iter().map(|&w| {
				let (label, location) = with_label(scopes, file, w);
				json!({"with": label, "location": location})
			}).collect::<Vec<_>>()});
			if candidates.len() == 1 {
				let (label, location) = with_label(scopes, file, candidates[0]);
				let _ = writeln!(
					text,
					"resolved: `{label}` at {location} supplies `{name}` if its set has that attribute"
				);
				let _ = writeln!(
					text,
					"if it does not, evaluating `{name}` fails with \"undefined variable '{name}'\""
				);
			} else {
				let _ = writeln!(
					text,
					"resolved: the first of these `with` sets that has attribute `{name}` supplies it:"
				);
				with_list(&mut text, candidates);
				let _ = writeln!(
					text,
					"if none of them has it, evaluating `{name}` fails with \"undefined variable '{name}'\""
				);
			}
			text.push_str(
				"why: no lexical binding or builtin named `{name}` is in scope, so the innermost `with` whose set has the attribute supplies it; which sets have it is only known when the code is evaluated\n"
					.replace("{name}", name)
					.as_str(),
			);
		}
		Resolution::Unbound => {
			resolution = json!({"kind": "undefined"});
			text.push_str("resolved: nothing; no binding, builtin or `with` in scope supplies it, so evaluation fails with \"undefined variable\"\n");
		}
	}
	let json = json!({
		"name": name,
		"location": at,
		"use": true,
		"resolution": resolution,
		"shadowed": defs.iter().skip(if matches!(reference.resolution, Resolution::Lexical(_)) { 1 } else { 0 }).map(|&d| def_json(scopes, file, d)).collect::<Vec<_>>(),
		"withScopes": withs.iter().map(|&w| {
			let (label, location) = with_label(scopes, file, w);
			json!({"with": label, "location": location})
		}).collect::<Vec<_>>(),
	});
	(text, json)
}

fn explain_def(scopes: &Scopes<'_>, file: &File<'_>, def: DefId) -> (String, Json) {
	let d = &scopes.defs[def];
	let mut text = format!("binding: {}\n", def_line(scopes, file, def));
	let uses: Vec<_> = scopes
		.refs
		.iter()
		.filter(|r| r.resolution == Resolution::Lexical(def))
		.collect();
	let _ = writeln!(
		text,
		"used {} time{}",
		uses.len(),
		if uses.len() == 1 { "" } else { "s" }
	);
	for reference in uses.iter().take(20) {
		let _ = writeln!(
			text,
			"  - {}",
			position(file, usize::from(reference.ident.text_range().start()))
		);
	}
	let parent = scopes.scopes[d.scope].parent.unwrap_or(0);
	let (outer, withs) = scopes.candidates(&d.name, parent);
	if !outer.is_empty() || !withs.is_empty() || crate::scope::is_global(&d.name) {
		text.push_str("shadows, wherever it is in scope:\n");
		for &o in &outer {
			let _ = writeln!(text, "  - {}", def_line(scopes, file, o));
		}
		for &with in &withs {
			let (label, location) = with_label(scopes, file, with);
			let _ = writeln!(text, "  - `{label}` at {location}");
		}
		if crate::scope::is_global(&d.name) {
			let _ = writeln!(text, "  - the builtin `{}`", d.name);
		}
	}
	// `with` scopes inside the binding's scope that cannot supply the name.
	let inner_withs: BTreeSet<ScopeId> = uses
		.iter()
		.flat_map(|r| scopes.candidates(&d.name, r.scope).1)
		.filter(|w| !withs.contains(w))
		.collect();
	if !inner_withs.is_empty() {
		text.push_str("takes precedence over these inner `with` scopes at its uses:\n");
		for &with in &inner_withs {
			let (label, location) = with_label(scopes, file, with);
			let _ = writeln!(text, "  - `{label}` at {location}");
		}
	}
	let json = json!({
		"name": d.name,
		"use": false,
		"binding": def_json(scopes, file, def),
		"uses": uses.iter().map(|r| position(file, usize::from(r.ident.text_range().start()))).collect::<Vec<_>>(),
		"shadows": outer.iter().map(|&o| def_json(scopes, file, o)).collect::<Vec<_>>(),
	});
	(text, json)
}

/// Uses of a name that several nested `with` scopes could supply.
pub fn lint(scopes: &Scopes<'_>, file: &File<'_>) -> Vec<Diagnostic> {
	let mut out = Vec::new();
	for reference in &scopes.refs {
		let Resolution::With(candidates) = &reference.resolution else {
			continue;
		};
		if candidates.len() < 2 {
			continue;
		}
		let labels: Vec<String> = candidates
			.iter()
			.map(|&w| {
				let (label, location) = with_label(scopes, file, w);
				let (_, line_col) = location
					.rsplit_once(".nix:")
					.unwrap_or(("", location.as_str()));
				format!("`{label}` ({line_col})")
			})
			.collect();
		let range = reference.ident.text_range();
		out.push(
			Diagnostic::new(
				usize::from(range.start())..usize::from(range.end()),
				Severity::Warning,
				"ambiguous-with",
				format!(
					"`{}` may come from any of {} nested `with` scopes: {}",
					reference.name,
					candidates.len(),
					labels.join(", ")
				),
			)
			.note("the innermost set that has the attribute supplies it, which is only known when the code is evaluated; name the set explicitly, for example `set.name`"),
		);
	}
	out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
	/// `let inherit (x) a b; in body`
	Inherit,
	/// `x.a` at each use.
	Select,
}

/// The `with` at `offset`, or every `with` of the file.
pub fn withs_at<'a>(scopes: &Scopes<'a>, offset: Option<usize>) -> Vec<ScopeId> {
	let mut withs: Vec<ScopeId> = (0..scopes.scopes.len())
		.filter(|&s| scopes.scopes[s].kind == crate::scope::ScopeKind::With)
		.collect();
	if let Some(offset) = offset {
		let offset = offset as u32;
		// The innermost `with` whose node contains the position.
		withs.retain(|&s| {
			let range = scopes.scopes[s].node.unwrap().text_range();
			u32::from(range.start()) <= offset && offset <= u32::from(range.end())
		});
		withs.sort_by_key(|&s| scopes.scopes[s].node.unwrap().text_range().len());
		withs.truncate(1);
	}
	withs
}

/// The edits that replace the `with` scope `with` by explicit names, or why
/// that would change what the code means.
pub fn rewrite(
	scopes: &Scopes<'_>,
	with: ScopeId,
	style: Style,
) -> Result<(Vec<Edit>, Vec<String>), String> {
	let node = scopes.with_node(with).ok_or("not a `with`")?;
	let (Some(namespace), Some(body)) = (node.namespace(), node.body()) else {
		return Err("the `with` is incomplete".to_owned());
	};
	let body_range = body.text_range();
	let inside = |r: &crate::scope::Ref<'_>| body_range.contains_range(r.ident.text_range());
	let mut names = BTreeSet::new();
	let mut uses = Vec::new();
	for reference in scopes.refs.iter().filter(|r| inside(r)) {
		if reference.resolution == Resolution::Global && is_feature_builtin(reference.name) {
			return Err(format!(
				"`{}` is a builtin only with its experimental feature and comes from the `with` without it, so no rewrite keeps its meaning",
				reference.name
			));
		}
		let Resolution::With(candidates) = &reference.resolution else {
			continue;
		};
		if !candidates.contains(&with) {
			continue;
		}
		if candidates.len() > 1 {
			let others: Vec<String> = candidates
				.iter()
				.filter(|&&c| c != with)
				.map(|&c| {
					let w = scopes.with_node(c).unwrap();
					format!(
						"`with {};`",
						snippet(
							&w.namespace()
								.map(|n| n.text().to_owned())
								.unwrap_or_default()
						)
					)
				})
				.collect();
			return Err(format!(
				"`{}` could also come from {}; which set supplies it is only known when the code is evaluated, so no rewrite keeps its meaning",
				reference.name,
				others.join(", ")
			));
		}
		names.insert(reference.name.to_owned());
		uses.push(reference);
	}
	let free_in_namespace: Vec<&str> = scopes
		.refs
		.iter()
		.filter(|r| namespace.text_range().contains_range(r.ident.text_range()))
		.map(|r| r.name)
		.collect();
	let start = usize::from(node.text_range().start());
	let body_start = usize::from(body_range.start());
	let namespace_text = namespace.text();
	let mut notes = Vec::new();
	if names.is_empty() {
		notes.push("no name in the body comes from this `with`, so it is removed".to_owned());
		return Ok((
			vec![Edit {
				range: start..body_start,
				text: String::new(),
			}],
			notes,
		));
	}
	match style {
		Style::Inherit => {
			if let Some(clash) = free_in_namespace.iter().find(|n| names.contains(**n)) {
				return Err(format!(
					"the set expression uses `{clash}`, which the rewrite would bind to itself in `let inherit (...) {clash};`"
				));
			}
			let list: Vec<String> = names
				.iter()
				.map(|n| {
					if is_plain_identifier(n) {
						n.clone()
					} else {
						format!("\"{n}\"")
					}
				})
				.collect();
			// Keep the layout after `with x;`.
			let between = &scopes_src(&node)
				[usize::from(namespace.text_range().end()) - start..body_start - start];
			let separator = between
				.trim_start_matches(|c: char| c != ';')
				.trim_start_matches(';');
			let separator = if separator.is_empty() { " " } else { separator };
			let text = format!(
				"let inherit ({namespace_text}) {}; in{separator}",
				list.join(" ")
			);
			notes.push(format!("binds {} explicitly", list.join(", ")));
			Ok((
				vec![Edit {
					range: start..body_start,
					text,
				}],
				notes,
			))
		}
		Style::Select => {
			let simple = namespace_text.split('.').all(is_plain_identifier);
			if !simple {
				return Err(format!(
					"`{}` is not a plain name or attribute path, so repeating it at each use could evaluate it again; use the inherit style",
					snippet(namespace_text)
				));
			}
			let root = namespace_text.split('.').next().unwrap_or_default();
			let at_with = scopes.resolve(root, scopes.scopes[with].parent.unwrap_or(0));
			let mut edits = vec![Edit {
				range: start..body_start,
				text: String::new(),
			}];
			for reference in &uses {
				if reference.inherited {
					return Err(format!(
						"`inherit {};` reads the name from this `with`; use the inherit style",
						reference.name
					));
				}
				if scopes.resolve(root, reference.scope) != at_with {
					return Err(format!(
						"`{root}` means something else at the use of `{}`, so `{root}.{}` would not refer to the same set",
						reference.name, reference.name
					));
				}
				let range = reference.ident.text_range();
				edits.push(Edit {
					range: usize::from(range.start())..usize::from(range.end()),
					text: format!("{namespace_text}.{}", reference.name),
				});
			}
			notes.push(format!(
				"qualifies {} use{} with `{namespace_text}.`",
				uses.len(),
				if uses.len() == 1 { "" } else { "s" }
			));
			Ok((edits, notes))
		}
	}
}

fn scopes_src<'a>(node: &ast::With<'a>) -> &'a str {
	node.text()
}

pub fn is_plain_identifier(name: &str) -> bool {
	let mut chars = name.chars();
	matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
		&& chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '\'' | '-'))
		&& !matches!(
			name,
			"if" | "then" | "else" | "assert" | "with" | "let" | "in" | "rec" | "inherit" | "or"
		)
}
