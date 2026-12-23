//! Name resolution explanations, the ambiguous-`with` lint and the rewrite
//! of a `with` into explicit names.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use noxi_eval::syntax::ast::{self, AstNode};
use rnix::SyntaxKind;
use serde_json::{Value as Json, json};

use crate::db::File;
use crate::diag::{Diagnostic, Edit, Severity, snippet};
use crate::scope::{Def, DefId, Resolution, ScopeId, Scopes, is_feature_builtin};
use crate::supply::{Supplier, Supply};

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
pub fn explain(
	scopes: &Scopes<'_>,
	supply: &Supply,
	file: &File<'_>,
	offset: usize,
) -> Option<(String, Json)> {
	let offset32 = offset as u32;
	if let Some(reference) = scopes.reference_at(offset32) {
		return Some(explain_use(scopes, supply, file, reference));
	}
	let def = scopes.def_at(offset32)?;
	Some(explain_def(scopes, file, def))
}

fn explain_use(
	scopes: &Scopes<'_>,
	supply: &Supply,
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
	let mut resolution;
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
			let feature = is_feature_builtin(name);
			let _ = writeln!(text, "resolved: the builtin `{name}`");
			if feature {
				resolution["needsFeature"] = json!(true);
				let _ = writeln!(
					text,
					"only with its experimental feature: without it, {}",
					if withs.is_empty() {
						"the name is undefined"
					} else {
						"the `with` scopes supply the name"
					}
				);
			}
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
			let supplier = supply.of(name, candidates);
			let scope_json = |w: &ScopeId| {
				let (label, location) = with_label(scopes, file, *w);
				json!({"with": label, "location": location})
			};
			let (possible, decided) = match &supplier {
				Supplier::Decided(scope) => (vec![*scope], true),
				Supplier::OneOf(possible) => (possible.clone(), false),
				Supplier::Missing => (Vec::new(), true),
			};
			resolution = json!({
				"kind": "with",
				"decided": decided,
				"candidates": possible.iter().map(scope_json).collect::<Vec<_>>(),
				"excluded": candidates.iter().filter(|w| !possible.contains(w)).map(scope_json).collect::<Vec<_>>(),
			});
			match &supplier {
				Supplier::Decided(scope) => {
					let (label, location) = with_label(scopes, file, *scope);
					let _ = writeln!(
						text,
						"resolved: `{label}` at {location} supplies `{name}`; its set has that attribute"
					);
				}
				Supplier::Missing => {
					let _ = writeln!(
						text,
						"resolved: nothing; the attributes of every `with` set in scope are known, and none has `{name}`, so evaluating it fails with \"undefined variable '{name}'\""
					);
				}
				Supplier::OneOf(possible) if possible.len() == 1 => {
					let (label, location) = with_label(scopes, file, possible[0]);
					let _ = writeln!(
						text,
						"resolved: `{label}` at {location} supplies `{name}` if its set has that attribute"
					);
				}
				Supplier::OneOf(possible) => {
					let _ = writeln!(
						text,
						"resolved: the first of these `with` sets that has attribute `{name}` supplies it:"
					);
					with_list(&mut text, possible);
				}
			}
			if let Supplier::OneOf(possible) = &supplier {
				let subject = if possible.len() == 1 {
					"it does not"
				} else {
					"none of them has it"
				};
				let _ = writeln!(
					text,
					"if {subject}, evaluating `{name}` fails with \"undefined variable '{name}'\""
				);
			}
			// The scopes that cannot supply the name, and why.
			for with in candidates {
				if possible.contains(with) {
					continue;
				}
				let (label, location) = with_label(scopes, file, *with);
				let reason = if supply.lacks(name, *with) {
					format!("its set does not have `{name}`")
				} else {
					"an inner set has the attribute".to_owned()
				};
				let _ = writeln!(text, "not `{label}` at {location}: {reason}");
			}
			let _ = writeln!(
				text,
				"why: no lexical binding or builtin named `{name}` is in scope, so the innermost `with` whose set has the attribute supplies it{}",
				if decided {
					""
				} else {
					"; the file does not say which attributes these sets have, only evaluating them does"
				}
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
pub fn lint(scopes: &Scopes<'_>, supply: &Supply, file: &File<'_>) -> Vec<Diagnostic> {
	let mut out = Vec::new();
	for reference in &scopes.refs {
		let Some(Supplier::OneOf(candidates)) =
			supply.of_resolution(reference.name, &reference.resolution)
		else {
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
			.note("the innermost set that has the attribute supplies it, and the file does not say which attributes the sets have; name the set explicitly, for example `set.name`"),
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

/// The comments of `src`, in order.
fn comments(src: &str) -> Vec<&str> {
	rnix::tokenize(src)
		.filter(|(kind, _)| *kind == SyntaxKind::TOKEN_COMMENT)
		.map(|(_, text)| text)
		.collect()
}

/// A `with` rewritten into explicit names.
#[derive(Clone, Debug)]
pub struct Rewrite {
	pub edits: Vec<Edit>,
	pub note: String,
	/// The whole `with x;` is gone, so rewrites inside `x` are pointless.
	pub removed: Option<std::ops::Range<usize>>,
}

impl Rewrite {
	pub fn overlaps(&self, other: &Self) -> bool {
		self.edits.iter().any(|a| {
			other
				.edits
				.iter()
				.any(|b| a.range.start < b.range.end && b.range.start < a.range.end)
		})
	}
}

/// The parts of `with namespace; body`, as offsets into the file.
struct Head {
	start: usize,
	/// The first text after `with`, which may be a comment.
	inner: usize,
	namespace_end: usize,
	/// The offset of the `;`.
	semicolon: usize,
	body: usize,
}

impl Head {
	fn of(node: &ast::With<'_>) -> Option<Self> {
		let start = usize::from(node.text_range().start());
		let namespace_end = usize::from(node.namespace()?.text_range().end());
		let body = usize::from(node.body()?.text_range().start());
		let text = &node.text()[..body - start];
		let after = text["with".len()..].trim_start();
		let mut at = namespace_end;
		let semicolon = rnix::tokenize(&text[namespace_end - start..])
			.into_iter()
			.find_map(|(kind, token)| {
				let here = at;
				at += token.len();
				(kind == SyntaxKind::TOKEN_SEMICOLON).then_some(here)
			})?;
		Some(Self {
			start,
			inner: body - after.len(),
			namespace_end,
			semicolon,
			body,
		})
	}

	/// What is left of `with x;` when it is removed: its comments.
	fn removal(&self, src: &str) -> Edit {
		let mut text = String::new();
		for comment in comments(&src[self.start..self.semicolon]) {
			text.push_str(comment);
			text.push(if comment.starts_with('#') { '\n' } else { ' ' });
		}
		// After the `;`, the layout around a comment stays as well.
		let after = &src[self.semicolon + 1..self.body];
		if !comments(after).is_empty() {
			text.push_str(after.trim_start());
		}
		Edit {
			range: self.start..self.body,
			text,
		}
	}
}

/// The edits that replace the `with` scope `with` by explicit names, or why
/// that would change what the code means.
pub fn rewrite(
	scopes: &Scopes<'_>,
	supply: &Supply,
	src: &str,
	with: ScopeId,
	style: Style,
) -> Result<Rewrite, String> {
	let node = scopes.with_node(with).ok_or("not a `with`")?;
	let (Some(namespace), Some(body)) = (node.namespace(), node.body()) else {
		return Err("the `with` is incomplete".to_owned());
	};
	let head = Head::of(&node).ok_or("the `with` is incomplete")?;
	let body_range = body.text_range();
	let inside = |r: &crate::scope::Ref<'_>| body_range.contains_range(r.ident.text_range());
	let label = |scope: ScopeId| {
		let set = scopes.with_node(scope).and_then(|with| with.namespace());
		format!(
			"`with {};`",
			set.map(|set| snippet(set.text())).unwrap_or_default()
		)
	};
	let mut names = BTreeSet::new();
	let mut uses = Vec::new();
	// Names that another `with` supplies.
	let mut others: HashMap<&str, ScopeId> = HashMap::new();
	for reference in scopes.refs.iter().filter(|r| inside(r)) {
		if reference.resolution == Resolution::Global && is_feature_builtin(reference.name) {
			return Err(format!(
				"`{}` is a builtin only with its experimental feature and comes from the `with` without it, so no rewrite keeps its meaning",
				reference.name
			));
		}
		match supply.of_resolution(reference.name, &reference.resolution) {
			None => {}
			Some(Supplier::Decided(scope)) if scope == with => {
				names.insert(reference.name.to_owned());
				uses.push(reference);
			}
			Some(Supplier::Decided(scope)) => {
				others.insert(reference.name, scope);
			}
			Some(Supplier::Missing) => {
				return Err(format!(
					"no `with` set in scope has `{}`; without the `with` it would be undefined in the whole file, not only where it is evaluated",
					reference.name
				));
			}
			Some(Supplier::OneOf(possible)) if !possible.contains(&with) => {}
			Some(Supplier::OneOf(possible)) if possible.len() == 1 => {
				names.insert(reference.name.to_owned());
				uses.push(reference);
			}
			Some(Supplier::OneOf(possible)) => {
				let others: Vec<String> = possible
					.iter()
					.filter(|&&scope| scope != with)
					.map(|&scope| label(scope))
					.collect();
				return Err(format!(
					"`{}` could also come from {}, and the file does not say which attributes the sets have, so no rewrite is sure to keep its meaning",
					reference.name,
					others.join(", ")
				));
			}
		}
	}
	let namespace_text = namespace.text();
	if names.is_empty() {
		return Ok(Rewrite {
			edits: vec![head.removal(src)],
			note: "no name in the body comes from this `with`, so it is removed".to_owned(),
			removed: Some(head.start..head.body),
		});
	}
	match style {
		Style::Inherit => {
			let mut free_in_namespace = scopes
				.refs
				.iter()
				.filter(|r| namespace.text_range().contains_range(r.ident.text_range()))
				.map(|r| r.name);
			if let Some(clash) = free_in_namespace.find(|n| names.contains(*n)) {
				return Err(format!(
					"the set expression uses `{clash}`, which the rewrite would bind to itself in `let inherit (...) {clash};`"
				));
			}
			if let Some((name, scope)) = others.iter().find(|(name, _)| names.contains(**name)) {
				return Err(format!(
					"`{name}` comes from {} at another place in the body, where a binding of `{name}` would take precedence; use the select style",
					label(*scope)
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
			// Only `with` and `;` are replaced, so comments and layout around
			// the set stay.
			let gap = head.namespace_end..head.semicolon;
			let closing = if comments(&src[gap.clone()]).is_empty() {
				gap.start
			} else {
				gap.end
			};
			let space = if src[head.semicolon + 1..].starts_with(char::is_whitespace) {
				""
			} else {
				" "
			};
			let edits = vec![
				Edit {
					range: head.start..head.inner,
					text: "let inherit (".to_owned(),
				},
				Edit {
					range: closing..head.semicolon + 1,
					text: format!(") {}; in{space}", list.join(" ")),
				},
			];
			Ok(Rewrite {
				edits,
				note: format!("binds {} explicitly", list.join(", ")),
				removed: None,
			})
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
			let mut edits = vec![head.removal(src)];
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
			Ok(Rewrite {
				edits,
				note: format!(
					"qualifies {} use{} with `{namespace_text}.`",
					uses.len(),
					if uses.len() == 1 { "" } else { "s" }
				),
				removed: Some(head.start..head.body),
			})
		}
	}
}

/// The `src` with `edits` applied, after checking that no comment is lost and
/// that every name the edits leave alone still means the same. `replaced`
/// are the scopes whose `with` the edits replace.
pub fn apply_checked(
	src: &str,
	scopes: &Scopes<'_>,
	supply: &Supply,
	edits: &[Edit],
	replaced: &[ScopeId],
) -> Result<String, String> {
	let mut edits: Vec<Edit> = edits.to_vec();
	edits.sort_by_key(|edit| (edit.range.start, edit.range.end));
	if edits
		.windows(2)
		.any(|pair| pair[0].range.end > pair[1].range.start)
	{
		return Err("the rewrites overlap".to_owned());
	}
	let result = crate::diag::apply_edits(src, &edits);
	if comments(src) != comments(&result) {
		return Err("the rewrite would lose a comment".to_owned());
	}
	let tree = crate::db::parse(&result).ok_or("the rewrite does not parse")?;
	let after = Scopes::new(&tree);
	let moved = Moved::new(&edits);
	let new_refs: HashMap<usize, &crate::scope::Ref<'_>> = after
		.refs
		.iter()
		.map(|r| (usize::from(r.ident.text_range().start()), r))
		.collect();
	let start_of = |def: &Def<'_>| usize::from(def.range.start());
	for reference in &scopes.refs {
		let range = reference.ident.text_range();
		let Some(at) = moved.offset(usize::from(range.start())) else {
			continue;
		};
		let same = new_refs.get(&at).is_some_and(|new| {
			new.name == reference.name
				&& match (&reference.resolution, &new.resolution) {
					(Resolution::Lexical(old), Resolution::Lexical(new)) => {
						let old = &scopes.defs[*old];
						let new = &after.defs[*new];
						let (old, new) = (start_of(old), start_of(new));
						match moved.offset(old) {
							Some(old) => old == new,
							None => moved.new_text(old).is_some_and(|text| text.contains(&new)),
						}
					}
					// The new binding must be the one of the `with` that
					// supplied the name.
					(Resolution::With(candidates), Resolution::Lexical(new)) => {
						let new = start_of(&after.defs[*new]);
						match supply.of(reference.name, candidates) {
							Supplier::Decided(scope) => Some(scope),
							Supplier::OneOf(possible) if possible.len() == 1 => Some(possible[0]),
							_ => None,
						}
						.filter(|scope| replaced.contains(scope))
						.and_then(|scope| Head::of(&scopes.with_node(scope)?))
						.and_then(|head| moved.new_text(head.semicolon))
						.is_some_and(|text| text.contains(&new))
					}
					(Resolution::With(_), Resolution::With(_))
					| (Resolution::Global, Resolution::Global)
					| (Resolution::Unbound, Resolution::Unbound) => true,
					_ => false,
				}
		});
		if !same {
			return Err(format!(
				"`{}` would no longer mean the same after the rewrite",
				reference.name
			));
		}
	}
	Ok(result)
}

/// Where the text around sorted, separate edits ends up.
struct Moved<'e> {
	edits: &'e [Edit],
}

impl<'e> Moved<'e> {
	fn new(edits: &'e [Edit]) -> Self {
		Self { edits }
	}

	/// The new offset of the character at `offset`, unless an edit replaces it.
	fn offset(&self, offset: usize) -> Option<usize> {
		let mut shift = 0isize;
		for edit in self.edits {
			if edit.range.start > offset {
				break;
			}
			if edit.range.end > offset {
				return None;
			}
			shift += edit.text.len() as isize - edit.range.len() as isize;
		}
		offset.checked_add_signed(shift)
	}

	/// Where the replacement of the text at `offset` is in the result.
	fn new_text(&self, offset: usize) -> Option<std::ops::Range<usize>> {
		let mut shift = 0isize;
		for edit in self.edits {
			if edit.range.contains(&offset) {
				let start = edit.range.start.checked_add_signed(shift)?;
				return Some(start..start + edit.text.len());
			}
			shift += edit.text.len() as isize - edit.range.len() as isize;
		}
		None
	}
}

/// The offset in the result of `edits` of the text at `offset`, or of what
/// replaces it.
pub fn moved_offset(edits: &[Edit], offset: usize) -> usize {
	let mut edits: Vec<Edit> = edits.to_vec();
	edits.sort_by_key(|edit| (edit.range.start, edit.range.end));
	let moved = Moved::new(&edits);
	moved
		.offset(offset)
		.or_else(|| moved.new_text(offset).map(|text| text.start))
		.unwrap_or(offset)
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
