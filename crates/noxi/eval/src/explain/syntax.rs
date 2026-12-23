//! Names and relations of source positions, read from the syntax tree.
//!
//! The evaluator keeps only spans. The questions asked here (which binding an
//! expression belongs to, where the name it uses was bound) are asked after an
//! evaluation ended, so each one parses the file again instead of making the
//! compiler record the answer for every expression.

use codemap::Span;

use crate::SourceCode;
use crate::syntax::ast::{self, AstNode, Cast};
use crate::syntax::{NodeId, Tree};

/// Functions of the Nixpkgs library that wrap a definition without changing
/// where it belongs, so the path of a definition continues through a call.
const TRANSPARENT: &[&str] = &[
	"mkIf",
	"mkMerge",
	"mkDefault",
	"mkForce",
	"mkOverride",
	"mkOptionDefault",
	"mkImageMediaOverride",
	"mkVMOverride",
	"mkBefore",
	"mkAfter",
	"mkOrder",
	"optionalAttrs",
	"recursiveUpdate",
];

/// What the expression at a position is to the code around it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Place {
	/// The value of a binding, by its path from the enclosing `let`, function
	/// or file.
	Binding(Vec<String>),
	/// An argument of a call to this function.
	Argument(String),
	/// An element of a list.
	Element,
	/// The result of the file.
	File,
	/// Anything else.
	Expression,
}

/// Parse the file `span` is in and read the tree with the byte range of
/// `span` within that file. `None` if the file does not parse.
pub(super) fn with_tree<T>(
	source: &SourceCode,
	span: Span,
	read: impl for<'t> FnOnce(&'t Tree<'t>, std::ops::Range<u32>) -> Option<T>,
) -> Option<T> {
	let span = source.original_span(span);
	let file = source.get_file(span);
	let base = file.span.low();
	let range = (span.low() - base) as u32..(span.high() - base) as u32;
	let tree = crate::syntax::parse(file.source())?;
	read(&tree, range)
}

/// The outermost expression that covers exactly `range`, or else the smallest
/// one that contains it.
pub(super) fn expression_at<'t>(
	tree: &'t Tree<'t>,
	range: &std::ops::Range<u32>,
) -> Option<ast::Expr<'t>> {
	let contains = |id: NodeId| {
		let node = tree.range(id);
		u32::from(node.start()) <= range.start && range.end <= u32::from(node.end())
	};
	let exact = |id: NodeId| {
		let node = tree.range(id);
		u32::from(node.start()) == range.start && u32::from(node.end()) == range.end
	};
	let mut current = tree.expr().id();
	if !contains(current) {
		return None;
	}
	let mut found = Some(tree.expr());
	loop {
		if exact(current)
			&& let Some(expr) = ast::Expr::cast(tree, current)
		{
			return Some(expr);
		}
		let next = tree
			.child_ids(current)
			.iter()
			.copied()
			.find(|&id| contains(id));
		let Some(next) = next else { return found };
		if let Some(expr) = ast::Expr::cast(tree, next) {
			found = Some(expr);
		}
		current = next;
	}
}

/// The whole binding whose name is at `span`.
pub(super) fn binding_at(source: &SourceCode, span: Span) -> Option<Span> {
	let file = source.get_file(source.original_span(span));
	let range = with_tree(source, span, |tree, range| {
		tree.expr()
			.descendants()
			.filter(|node| node.cast::<ast::AttrpathValue>().is_some())
			.filter(|node| {
				let whole = node.text_range();
				u32::from(whole.start()) <= range.start && range.end <= u32::from(whole.end())
			})
			.last()
			.map(|node| node.text_range())
	})?;
	Some(file.span.subspan(
		u32::from(range.start()).into(),
		u32::from(range.end()).into(),
	))
}

/// What the evaluator's position stands for: the whole operation for that of
/// its operator, and the whole selection for that of an attribute's name.
pub(super) enum Meant {
	Operation(Span),
	Other(Span),
}

pub(super) fn meant(source: &SourceCode, span: Span) -> Meant {
	let span = source.original_span(span);
	let file = source.get_file(span);
	let found = with_tree(source, span, |tree, range| {
		let mut node = expression_at(tree, &range)?.any();
		if let Some(path) = node
			.parent()
			.filter(|parent| parent.kind() == rnix::SyntaxKind::NODE_ATTRPATH)
			&& let Some(select) = path.parent()
			&& select.cast::<ast::Select>().is_some()
		{
			node = select;
		}
		// The position of a sum is that of its right operand, which is what
		// is meant unless that needs no computation.
		if node.cast::<ast::Literal>().is_some()
			&& let Some(sum) = node.parent()
			&& sum.cast::<ast::BinOp>().is_some()
		{
			node = sum;
		}
		let whole = node.text_range();
		let operator = node.cast::<ast::BinOp>().is_some()
			&& (u32::from(whole.start()), u32::from(whole.end())) != (range.start, range.end);
		Some((
			operator,
			file.span.subspan(
				u32::from(whole.start()).into(),
				u32::from(whole.end()).into(),
			),
		))
	});
	match found {
		Some((true, span)) => Meant::Operation(span),
		Some((false, whole)) if whole.len() > 0 => Meant::Other(whole),
		_ => Meant::Other(span),
	}
}

/// The text of an attribute name without its quotes.
fn attribute_text(attr: ast::Attr<'_>) -> String {
	let text = attr.text();
	match attr {
		ast::Attr::Str(_) => {
			let inner = text
				.strip_prefix('"')
				.and_then(|text| text.strip_suffix('"'))
				.unwrap_or(text);
			inner.to_owned()
		}
		_ => text.to_owned(),
	}
}

fn attrpath_text(path: ast::Attrpath<'_>) -> Vec<String> {
	path.attrs().map(attribute_text).collect()
}

/// The last component of the function of a call: `mkIf` for `lib.mkIf cond x`.
fn function_name(apply: ast::Apply<'_>) -> Option<String> {
	let mut function = apply.lambda()?;
	loop {
		function = match function {
			ast::Expr::Apply(apply) => apply.lambda()?,
			ast::Expr::Paren(paren) => paren.expr()?,
			ast::Expr::Ident(ident) => return Some(ident.text().to_owned()),
			ast::Expr::Select(select) => {
				return select.attrpath()?.attrs().last().map(attribute_text);
			}
			_ => return None,
		}
	}
}

/// The function a call applies, as written, with the arguments left out.
fn function_text<'t>(apply: ast::Apply<'t>) -> Option<&'t str> {
	let mut function = apply.lambda()?;
	while let ast::Expr::Apply(inner) = function {
		function = inner.lambda()?;
	}
	matches!(function, ast::Expr::Ident(_) | ast::Expr::Select(_)).then(|| function.text())
}

/// Where the expression `node` stands: the binding, call or list it is a
/// direct part of.
pub(super) fn place_of(node: ast::AnyNode<'_>) -> Place {
	place_in(node, false)
}

/// Whether `list` is the value of `imports` or `modules`, maybe as an operand
/// of `++`, so that each of its elements is a module.
fn holds_modules(list: ast::AnyNode<'_>) -> bool {
	let mut child = list;
	while let Some(parent) = child.parent() {
		let concatenated = parent
			.cast::<ast::BinOp>()
			.is_some_and(|op| op.operator() == Some(rnix::ast::BinOpKind::Concat));
		if concatenated || parent.cast::<ast::Paren>().is_some() {
			child = parent;
			continue;
		}
		return parent.cast::<ast::AttrpathValue>().is_some_and(|binding| {
			binding
				.value()
				.is_some_and(|value| value.id() == child.id())
				&& binding
					.attrpath()
					.and_then(|path| attrpath_text(path).pop())
					.is_some_and(|name| name == "imports" || name == "modules")
		});
	}
	false
}

/// The place of `node` as in [`place_of`], except that if `module` is set, a
/// binding is only one whose path reaches the top of a module through the
/// parts that keep it: sets, `//`, `let` and `with` bodies, branches and
/// module wrappers. A module is a file, or an element of a list of `imports`
/// or `modules`. A set passed to another function, an element of another
/// list, the body of an inner function, or a set selected from, tested or
/// used as a `with` or `assert` is not a definition.
fn place_in(node: ast::AnyNode<'_>, module: bool) -> Place {
	let mut path: Vec<String> = vec![];
	let mut current = node;
	// `inherit` binds names rather than a value expression.
	let inherited = if matches!(
		current.kind(),
		rnix::SyntaxKind::NODE_INHERIT | rnix::SyntaxKind::NODE_INHERIT_FROM
	) {
		return Place::Expression;
	} else {
		current
			.parent()
			.is_some_and(|parent| parent.kind() == rnix::SyntaxKind::NODE_INHERIT)
	};
	if inherited {
		path.push(node.text().to_owned());
		current = current.parent().expect("an inherited name has a parent");
	}
	let done = |path: Vec<String>, otherwise: Place| {
		if path.is_empty() {
			otherwise
		} else {
			Place::Binding(path)
		}
	};
	// Where the path is cut short: no definition in a module.
	let cut = |path: Vec<String>, otherwise: Place| {
		if module {
			otherwise
		} else {
			done(path, otherwise)
		}
	};
	loop {
		let Some(parent) = current.parent() else {
			return done(path, Place::File);
		};
		let id = current.id();
		if let Some(binding) = parent.cast::<ast::AttrpathValue>() {
			if binding.value().is_none_or(|value| value.id() != id) {
				return cut(path, Place::Expression);
			}
			if let Some(names) = binding.attrpath() {
				path.splice(0..0, attrpath_text(names));
			}
		} else if parent.cast::<ast::Paren>().is_some() || parent.cast::<ast::AttrSet>().is_some() {
			// Transparent: the parent's place is this one's.
		} else if let Some(binding) = parent.cast::<ast::LetIn>() {
			if binding.body().is_none_or(|body| body.id() != id) {
				return cut(path, Place::Expression);
			}
		} else if let Some(with) = parent.cast::<ast::With>() {
			if with.body().is_none_or(|body| body.id() != id) {
				return cut(path, Place::Expression);
			}
		} else if let Some(branch) = parent.cast::<ast::IfElse>() {
			if branch
				.condition()
				.is_some_and(|condition| condition.id() == id)
			{
				return cut(path, Place::Expression);
			}
		} else if let Some(assert) = parent.cast::<ast::Assert>() {
			if assert.body().is_none_or(|body| body.id() != id) {
				return cut(path, Place::Expression);
			}
		} else if let Some(apply) = parent.cast::<ast::Apply>() {
			let is_argument = apply.argument().is_some_and(|argument| argument.id() == id);
			if is_argument {
				let wrapper =
					function_name(apply).is_some_and(|name| TRANSPARENT.contains(&name.as_str()));
				if !wrapper {
					let place = function_text(apply).map_or(Place::Expression, |function| {
						Place::Argument(function.to_owned())
					});
					if module {
						return place;
					}
					return done(path, place);
				}
			} else {
				return cut(path, Place::Expression);
			}
		} else if parent.cast::<ast::List>().is_some() {
			// `mkMerge [ { ... } ]` keeps the path of its definitions.
			let merged = parent
				.parent()
				.and_then(|call| call.cast::<ast::Apply>())
				.and_then(function_name)
				.is_some_and(|name| name == "mkMerge");
			if !merged {
				// An inline module starts a path of its own.
				if module && holds_modules(parent) {
					return done(path, Place::Element);
				}
				return cut(path, Place::Element);
			}
		} else if module
			&& parent
				.cast::<ast::BinOp>()
				.is_some_and(|op| op.operator() == Some(rnix::ast::BinOpKind::Update))
		{
			// Both sides of `//` define what the whole defines.
		} else if parent.cast::<ast::Lambda>().is_some() {
			// The body of a file's outermost functions belongs to the file.
			let mut outer = Some(parent);
			while let Some(lambda) = outer.filter(|node| node.cast::<ast::Lambda>().is_some()) {
				outer = lambda.parent();
			}
			if module && let Some(outer) = outer {
				// A function in a list of modules is one.
				let mut holder = outer;
				while holder.cast::<ast::Paren>().is_some() {
					match holder.parent() {
						Some(up) => holder = up,
						None => break,
					}
				}
				if holder.cast::<ast::List>().is_some() && holds_modules(holder) {
					return done(path, Place::Element);
				}
				return Place::Expression;
			}
			if !path.is_empty() || outer.is_some() {
				return done(path, Place::Expression);
			}
		} else {
			return cut(path, Place::Expression);
		}
		current = parent;
	}
}

/// The place of the expression at `span`.
pub(super) fn place(source: &SourceCode, span: Span) -> Option<Place> {
	with_tree(source, span, |tree, range| {
		expression_at(tree, &range).map(|expr| place_of(expr.any()))
	})
}

/// The byte ranges, within `code`, of the names of the definitions whose path
/// is `option` or below it. A leading `config` is not part of an option path,
/// and `*` in `option` stands for any name.
pub(super) fn definitions(code: &str, option: &[String]) -> Vec<std::ops::Range<u32>> {
	let Some(tree) = crate::syntax::parse(code) else {
		return vec![];
	};
	let mut found = vec![];
	for node in tree.expr().descendants() {
		let Some(binding) = node.cast::<ast::AttrpathValue>() else {
			continue;
		};
		// A `let` binding is not a definition.
		if binding
			.parent()
			.is_none_or(|parent| parent.kind() != rnix::SyntaxKind::NODE_ATTR_SET)
		{
			continue;
		}
		let Some(value) = binding.value() else {
			continue;
		};
		let Place::Binding(mut path) = place_in(value.any(), true) else {
			continue;
		};
		if path.first().is_some_and(|name| name == "config") {
			path.remove(0);
		}
		// Only the binding that completes the path, not those nested in it.
		let own = binding.attrpath().map_or(0, |path| path.attrs().count());
		let matches = path.len() >= option.len()
			&& path.len() < option.len() + own
			&& option
				.iter()
				.zip(&path)
				.all(|(wanted, name)| wanted == "*" || wanted == name);
		if matches {
			let range = binding.text_range();
			found.push(range.start().into()..range.end().into());
		}
	}
	found
}

/// Split an option path as `lib.showOption` prints it: names separated by
/// dots, quoted if they are not identifiers. A placeholder such as `<name>`
/// becomes `*`.
pub(super) fn option_path(text: &str) -> Vec<String> {
	let mut names = vec![];
	let mut name = String::new();
	let mut quoted = false;
	let mut chars = text.chars();
	while let Some(c) = chars.next() {
		match c {
			'\\' if quoted => name.extend(chars.next()),
			'"' => quoted = !quoted,
			'.' if !quoted => names.push(std::mem::take(&mut name)),
			c => name.push(c),
		}
	}
	names.push(name);
	names
		.into_iter()
		.map(|name| {
			if name.starts_with('<') && name.ends_with('>') {
				"*".to_owned()
			} else {
				name
			}
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	fn place_of_text(code: &str, needle: &str) -> Place {
		let tree = crate::syntax::parse(code).expect("valid source");
		let start = code.find(needle).expect("needle") as u32;
		let range = start..start + needle.len() as u32;
		place_of(expression_at(&tree, &range).expect("expression").any())
	}

	#[test]
	fn names_the_binding_an_expression_belongs_to() {
		let code = "{ config, lib, ... }: { config = lib.mkIf config.on { services.web = { port = 1 + 2; }; }; }";
		assert_eq!(
			place_of_text(code, "1 + 2"),
			Place::Binding(vec![
				"config".into(),
				"services".into(),
				"web".into(),
				"port".into()
			])
		);
		assert_eq!(
			place_of_text("let f = x: x; in f (1 + 2)", "(1 + 2)"),
			Place::Argument("f".into())
		);
		assert_eq!(place_of_text("[ (1 + 2) ]", "1 + 2"), Place::Element);
		assert_eq!(place_of_text("x: { a = 1; }", "{ a = 1; }"), Place::File);
		let tree = crate::syntax::parse("{ inherit (a) b; }").expect("valid source");
		let from = tree
			.expr()
			.descendants()
			.find(|node| node.kind() == rnix::SyntaxKind::NODE_INHERIT_FROM)
			.expect("the set to inherit from");
		assert_eq!(place_of(from), Place::Expression);
	}

	#[test]
	fn finds_definitions_by_option_path() {
		let code = "{ lib, ... }: let services.web.port = 0; in { services.web = { port = 1; host = \"x\"; }; config.services.web.port = lib.mkForce 2; services.db.port = 3; }";
		let wanted = option_path("services.web.port");
		let found: Vec<&str> = definitions(code, &wanted)
			.into_iter()
			.map(|range| &code[range.start as usize..range.end as usize])
			.collect();
		assert_eq!(
			found,
			["port = 1;", "config.services.web.port = lib.mkForce 2;"]
		);
		assert_eq!(definitions(code, &option_path("services.web")).len(), 2);
		assert_eq!(
			definitions(code, &option_path("services.<name>.port")).len(),
			3
		);
	}

	#[test]
	fn splits_quoted_option_paths() {
		assert_eq!(
			option_path("services.nginx.virtualHosts.\"example.org\".root"),
			["services", "nginx", "virtualHosts", "example.org", "root"]
		);
	}
}
