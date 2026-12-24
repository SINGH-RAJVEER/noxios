//! References and renames of a name within one file.

use noxi_eval::syntax::ast::{self, AstNode, HasEntry};
use rnix::TextRange;

use crate::diag::Edit;
use crate::guard::is_operator_name;
use crate::names::{apply_checked, is_plain_identifier};
use crate::scope::{Def, DefId, DefKind, Resolution, Scopes, static_attr};
use crate::supply::Supply;

fn contains(range: TextRange, offset: u32) -> bool {
	u32::from(range.start()) <= offset && offset <= u32::from(range.end())
}

/// Every place that binds `def`: `a` twice in `let a.b = 1; a.c = 2; in a`.
fn sites(scopes: &Scopes<'_>, def: &Def<'_>) -> Vec<TextRange> {
	fn named<'a>(node: &impl HasEntry<'a>, name: &str) -> Vec<TextRange> {
		node.entries()
			.flat_map(|entry| match entry {
				ast::Entry::AttrpathValue(binding) => binding
					.attrpath()
					.and_then(|path| path.attrs().next())
					.into_iter()
					.collect::<Vec<_>>(),
				ast::Entry::Inherit(inherit) => inherit.attrs().collect(),
			})
			.filter(|attr| static_attr(attr).as_deref() == Some(name))
			.map(|attr| attr.text_range())
			.collect()
	}
	let expr = scopes.scopes[def.scope]
		.node
		.and_then(|node| node.cast::<ast::Expr>());
	let mut sites = match expr {
		Some(ast::Expr::LetIn(node)) => named(&node, &def.name),
		Some(ast::Expr::LegacyLet(node)) => named(&node, &def.name),
		Some(ast::Expr::AttrSet(node)) => named(&node, &def.name),
		_ => Vec::new(),
	};
	if !sites.contains(&def.range) {
		sites.push(def.range);
	}
	sites
}

/// The binding whose name is at `offset`, where it is bound.
fn binding_at(scopes: &Scopes<'_>, offset: u32) -> Option<DefId> {
	scopes.defs.iter().position(|def| {
		contains(def.range, offset)
			|| scopes.scopes[def.scope]
				.node
				.is_some_and(|node| contains(node.text_range(), offset))
				&& sites(scopes, def)
					.iter()
					.any(|&site| contains(site, offset))
	})
}

/// What a name at `offset` refers to, with the name.
fn meaning(scopes: &Scopes<'_>, offset: u32) -> Option<(String, Resolution)> {
	if let Some(reference) = scopes.reference_at(offset) {
		return Some((reference.name.to_owned(), reference.resolution.clone()));
	}
	let def = binding_at(scopes, offset)?;
	Some((scopes.defs[def].name.clone(), Resolution::Lexical(def)))
}

/// Every place in the file that means the same as the name at `offset`: its
/// uses and, with `declaration`, where it is bound.
pub fn references(scopes: &Scopes<'_>, offset: u32, declaration: bool) -> Vec<TextRange> {
	let Some((name, resolution)) = meaning(scopes, offset) else {
		return Vec::new();
	};
	let mut found: Vec<TextRange> = scopes
		.refs
		.iter()
		.filter(|r| r.name == name && r.resolution == resolution)
		.map(|r| r.ident.text_range())
		.collect();
	if let (true, Resolution::Lexical(def)) = (declaration, &resolution) {
		found.extend(sites(scopes, &scopes.defs[*def]));
	}
	found.sort_by_key(|range| (range.start(), range.end()));
	found.dedup();
	found
}

/// Why no rename may add or remove a binding of `name`: `1 - 2` calls the
/// `__sub` in scope, and `__curPos` is a position whatever binds it. The uses
/// that this gives a name are not written as the name.
fn reserved(name: &str) -> Result<(), String> {
	if is_operator_name(name) {
		return Err(format!(
			"`{name}` is a name that Nix syntax uses by itself, so a rename from or to it can change what other code means"
		));
	}
	if name == "__curPos" {
		return Err("`__curPos` always is the position in the file".to_owned());
	}
	Ok(())
}

/// The binding that a rename at `offset` changes, or why there is none that
/// can be renamed by changing only this file.
fn renamable(scopes: &Scopes<'_>, offset: u32) -> Result<DefId, String> {
	let (name, resolution) = meaning(scopes, offset).ok_or("there is no name here to rename")?;
	let Resolution::Lexical(id) = resolution else {
		return Err(format!("`{name}` is not bound in this file"));
	};
	reserved(&name)?;
	let def = &scopes.defs[id];
	match def.kind {
		DefKind::Formal => Err(format!(
			"`{name}` is a formal of a function, and its callers pass it by name"
		)),
		DefKind::Rec => Err(format!(
			"`{name}` is an attribute of a `rec` set, and other code can read it by name"
		)),
		_ if def.inherited => Err(format!(
			"`{name}` is bound by `inherit`, which takes it by name from another place"
		)),
		DefKind::Let | DefKind::Argument | DefKind::ArgumentSet => Ok(id),
	}
}

/// The name at `offset` and its place, if it can be renamed.
pub fn prepare(scopes: &Scopes<'_>, offset: u32) -> Result<(TextRange, String), String> {
	let def = &scopes.defs[renamable(scopes, offset)?];
	let place = references(scopes, offset, true)
		.into_iter()
		.find(|&range| contains(range, offset))
		.unwrap_or(def.range);
	Ok((place, def.name.clone()))
}

/// The edits that rename what is at `offset` to `new`, or why they would
/// change what the code means.
pub fn rename(scopes: &Scopes<'_>, src: &str, offset: u32, new: &str) -> Result<Vec<Edit>, String> {
	let id = renamable(scopes, offset)?;
	let def = &scopes.defs[id];
	let old = def.name.as_str();
	if !is_plain_identifier(new) {
		return Err(format!("`{new}` is not a name Nix can bind"));
	}
	if new == old {
		return Ok(Vec::new());
	}
	reserved(new)?;
	if scopes.scopes[def.scope].names.contains_key(new) {
		return Err(format!("`{new}` is already bound beside `{old}`"));
	}
	let edit = |range: TextRange, text: String| Edit {
		range: usize::from(range.start())..usize::from(range.end()),
		text,
	};
	let mut edits: Vec<Edit> = sites(scopes, def)
		.into_iter()
		.map(|site| edit(site, new.to_owned()))
		.collect();
	let mut uses = 0;
	for reference in &scopes.refs {
		if reference.resolution != Resolution::Lexical(id) {
			continue;
		}
		uses += 1;
		let range = reference.ident.text_range();
		if !reference.inherited {
			edits.push(edit(range, new.to_owned()));
			continue;
		}
		// `inherit a old b;` keeps the name of the attribute: `inherit a b;
		// old = new;`.
		let inherit = reference
			.ident
			.any()
			.parent()
			.and_then(|parent| parent.cast::<ast::Inherit>())
			.ok_or("the `inherit` is incomplete")?;
		let whole = inherit.text_range();
		let assignment = format!("{old} = {new};");
		if inherit.attrs().count() == 1 {
			edits.push(edit(whole, assignment));
			continue;
		}
		let text = inherit.text();
		let start = usize::from(range.start()) - usize::from(whole.start());
		let end = usize::from(range.end()) - usize::from(whole.start());
		let before = text[..start].trim_end();
		edits.push(edit(
			whole,
			format!("{before}{} {assignment}", &text[end..]),
		));
	}
	// `inherit "old";` reads the name as well, but is not in the references.
	let quoted = scopes
		.tree
		.expr()
		.descendants()
		.filter_map(|node| node.cast::<ast::Inherit>())
		.filter(|inherit| inherit.from().is_none())
		.flat_map(|inherit| inherit.attrs().collect::<Vec<_>>())
		.any(|attr| {
			!matches!(attr, ast::Attr::Ident(_)) && static_attr(&attr).as_deref() == Some(old)
		});
	if quoted {
		return Err(format!("`inherit \"{old}\";` reads the name from a string"));
	}
	edits.sort_by_key(|edit| (edit.range.start, edit.range.end));
	let result = apply_checked(src, scopes, &Supply::empty(scopes), &edits, &[])?;
	// The renamed uses, and only they, must refer to the renamed binding.
	let tree = crate::db::parse(&result).ok_or("the rename does not parse")?;
	let after = Scopes::new(&tree);
	let start = crate::names::moved_offset(&edits, usize::from(def.range.start()));
	let renamed = after
		.defs
		.iter()
		.position(|def| usize::from(def.range.start()) == start)
		.ok_or("the rename loses the binding")?;
	let now = after
		.refs
		.iter()
		.filter(|r| r.resolution == Resolution::Lexical(renamed))
		.count();
	if now != uses || after.refs.len() != scopes.refs.len() {
		return Err(format!(
			"another binding of `{new}` is in the way at a use of `{old}`"
		));
	}
	Ok(edits)
}
