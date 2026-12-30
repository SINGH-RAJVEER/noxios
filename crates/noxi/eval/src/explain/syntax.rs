//! Names and relations of source positions, read from the syntax tree.
//!
//! The evaluator keeps only spans. The questions asked here (which binding an
//! expression belongs to, where the name it uses was bound) are asked after an
//! evaluation ended, so they parse the file again instead of making the
//! compiler record the answer for every expression.

use std::cell::RefCell;

use codemap::{File, Span};
use rustc_hash::FxHashMap;

use crate::syntax::ast::{self, AstNode, Cast, HasEntry};
use crate::syntax::{NodeId, Tree};
use crate::{SourceCode, Value};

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
	/// The set that these names are inherited from. The value is that of one
	/// of them.
	Inherited(Vec<String>),
	/// The default of this parameter.
	Default(String),
	/// Anything else.
	Expression,
}

thread_local! {
	/// The trees of the files of one explanation that are not being read, by
	/// where the text of the file is.
	static TREES: RefCell<Option<FxHashMap<usize, Vec<Tree<'static>>>>> = const { RefCell::new(None) };
}

/// Keeps the trees of files that are parsed until it is dropped: a long chain
/// asks thousands of questions about a few files.
pub(super) struct KeptTrees;

impl KeptTrees {
	pub(super) fn new() -> Self {
		TREES.set(Some(FxHashMap::default()));
		Self
	}
}

impl Drop for KeptTrees {
	fn drop(&mut self) {
		TREES.take();
	}
}

/// Read the tree of `file`. `None` if it does not parse.
pub(super) fn with_file<T>(
	file: &File,
	read: impl for<'t> FnOnce(&'t Tree<'t>) -> Option<T>,
) -> Option<T> {
	let text = file.source();
	let key = text.as_ptr() as usize;
	let kept = TREES.with_borrow_mut(|trees| trees.as_mut()?.get_mut(&key)?.pop());
	let tree = match kept {
		Some(tree) => tree.with_source(text),
		None => crate::syntax::parse(text)?,
	};
	let result = read(&tree);
	TREES.with_borrow_mut(|trees| {
		if let Some(trees) = trees {
			trees.entry(key).or_default().push(tree.with_source(""));
		}
	});
	result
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
	with_file(&file, |tree| read(tree, range))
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

/// The whole binding whose name is at `range`.
pub(super) fn binding_around<'t>(
	tree: &'t Tree<'t>,
	range: &std::ops::Range<u32>,
) -> Option<ast::AttrpathValue<'t>> {
	tree.expr()
		.descendants()
		.filter(|node| {
			let whole = node.text_range();
			u32::from(whole.start()) <= range.start && range.end <= u32::from(whole.end())
		})
		.filter_map(|node| node.cast::<ast::AttrpathValue>())
		.last()
}

/// The selection whose attribute name `node` is, or whose set if there are
/// several names after it. The evaluator waits for the value of `a.b` in
/// `a.b.c` at the position of `a`.
pub(super) fn selection_around(node: ast::AnyNode<'_>) -> Option<ast::Select<'_>> {
	let parent = node.parent()?;
	if parent.kind() == rnix::SyntaxKind::NODE_ATTRPATH {
		return parent.parent()?.cast::<ast::Select>();
	}
	let select = parent.cast::<ast::Select>()?;
	let is_set = select.expr().is_some_and(|set| set.id() == node.id());
	(is_set && select.attrpath()?.attrs().count() > 1).then_some(select)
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
		if let Some(select) = selection_around(node) {
			node = select.any();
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
	let mut path: Vec<String> = vec![];
	let mut current = node;
	// `inherit` binds names rather than a value expression.
	if let Some(from) = current
		.parent()
		.filter(|parent| parent.kind() == rnix::SyntaxKind::NODE_INHERIT_FROM)
		&& let Some(inherit) = from.parent().and_then(|node| node.cast::<ast::Inherit>())
	{
		return Place::Inherited(inherit.attrs().map(attribute_text).collect());
	}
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
	loop {
		let Some(parent) = current.parent() else {
			return done(path, Place::File);
		};
		let id = current.id();
		if let Some(binding) = parent.cast::<ast::AttrpathValue>() {
			if binding.value().is_none_or(|value| value.id() != id) {
				return done(path, Place::Expression);
			}
			if let Some(names) = binding.attrpath() {
				path.splice(0..0, attrpath_text(names));
			}
		} else if parent.cast::<ast::Paren>().is_some() || parent.cast::<ast::AttrSet>().is_some() {
			// Transparent: the parent's place is this one's.
		} else if let Some(binding) = parent.cast::<ast::LetIn>() {
			if binding.body().is_none_or(|body| body.id() != id) {
				return done(path, Place::Expression);
			}
		} else if let Some(with) = parent.cast::<ast::With>() {
			if with.body().is_none_or(|body| body.id() != id) {
				return done(path, Place::Expression);
			}
		} else if let Some(branch) = parent.cast::<ast::IfElse>() {
			if branch
				.condition()
				.is_some_and(|condition| condition.id() == id)
			{
				return done(path, Place::Expression);
			}
		} else if let Some(assert) = parent.cast::<ast::Assert>() {
			if assert.body().is_none_or(|body| body.id() != id) {
				return done(path, Place::Expression);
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
					return done(path, place);
				}
			} else {
				return done(path, Place::Expression);
			}
		} else if parent.cast::<ast::List>().is_some() {
			// `mkMerge [ { ... } ]` keeps the path of its definitions.
			let merged = parent
				.parent()
				.and_then(|call| call.cast::<ast::Apply>())
				.and_then(function_name)
				.is_some_and(|name| name == "mkMerge");
			if !merged {
				return done(path, Place::Element);
			}
		} else if parent.cast::<ast::Lambda>().is_some() {
			// The body of a file's outermost functions belongs to the file.
			let mut outer = Some(parent);
			while let Some(lambda) = outer.filter(|node| node.cast::<ast::Lambda>().is_some()) {
				outer = lambda.parent();
			}
			if !path.is_empty() || outer.is_some() {
				return done(path, Place::Expression);
			}
		} else if let Some(entry) = parent.cast::<ast::PatEntry>() {
			let place = entry.ident().map_or(Place::Expression, |name| {
				Place::Default(name.text().to_owned())
			});
			return done(path, place);
		} else {
			return done(path, Place::Expression);
		}
		current = parent;
	}
}

/// The names of the bindings from inside the function at `function` down to
/// the expression at `at` within it, if it is written as a part of what the
/// function returns.
pub(super) fn path_within(
	tree: &Tree<'_>,
	function: &std::ops::Range<u32>,
	at: &std::ops::Range<u32>,
) -> Option<Vec<String>> {
	let mut path: Vec<String> = vec![];
	let mut node = expression_at(tree, at)?.any();
	loop {
		let parent = node.parent()?;
		if let Some(binding) = parent.cast::<ast::AttrpathValue>() {
			if binding.value()?.id() != node.id() {
				return None;
			}
			let names = binding.attrpath()?.attrs().map(static_name);
			path.splice(0..0, names.collect::<Option<Vec<_>>>()?);
		} else if let Some(scope) = parent.cast::<ast::LetIn>() {
			// A value of the `let`, which any part of the result can use.
			if scope.body()?.id() != node.id() {
				return None;
			}
		} else if parent.cast::<ast::Lambda>().is_some() {
			let range = parent.text_range();
			let here = u32::from(range.start())..u32::from(range.end());
			return (here == *function).then_some(path);
		}
		node = parent;
	}
}

/// Whether the expression at `part` is evaluated by the code of the one at
/// `whole` around it, and not by that of a function written there.
pub(super) fn is_same_code(source: &SourceCode, whole: Span, part: Span) -> bool {
	let file = source.get_file(whole);
	let whole = (whole.low() - file.span.low()) as u32..(whole.high() - file.span.low()) as u32;
	with_tree(source, part, |tree, at| {
		let mut node = expression_at(tree, &at)?.any();
		loop {
			let range = super::origins::range(node);
			if range.start <= whole.start && whole.end <= range.end {
				return Some(true);
			}
			if node.cast::<ast::Lambda>().is_some() {
				return Some(false);
			}
			node = node.parent()?;
		}
	})
	.unwrap_or(false)
}

/// Whether the value of the expression at `part` is that of the one at `whole`
/// around it whenever it is computed: the body of a `let`, `with` or `assert`,
/// or a branch of an `if`.
pub(super) fn is_result_of(source: &SourceCode, whole: Span, part: Span) -> bool {
	let file = source.get_file(whole);
	let whole = (whole.low() - file.span.low()) as u32..(whole.high() - file.span.low()) as u32;
	with_tree(source, part, |tree, at| {
		let mut node = expression_at(tree, &at)?.any();
		loop {
			if super::origins::range(node) == whole {
				return Some(true);
			}
			let parent = node.parent()?;
			let is = |expr: Option<ast::Expr<'_>>| expr.is_some_and(|expr| expr.id() == node.id());
			let result = if let Some(scope) = parent.cast::<ast::LetIn>() {
				is(scope.body())
			} else if let Some(scope) = parent.cast::<ast::With>() {
				is(scope.body())
			} else if let Some(scope) = parent.cast::<ast::Assert>() {
				is(scope.body())
			} else if let Some(branch) = parent.cast::<ast::IfElse>() {
				is(branch.body()) || is(branch.else_body())
			} else {
				parent.cast::<ast::Paren>().is_some()
			};
			if !result {
				return None;
			}
			node = parent;
		}
	})
	.unwrap_or(false)
}

/// Whether `part` is in an argument of the call at `span`.
pub(super) fn in_argument(source: &SourceCode, span: Span, part: Span) -> bool {
	let span = source.original_span(span);
	let part = source.original_span(part);
	let base = source.get_file(span).span.low();
	with_tree(source, span, |tree, range| {
		let mut expr = expression_at(tree, &range)?;
		while let ast::Expr::Paren(paren) = expr {
			expr = paren.expr()?;
		}
		let mut function = None;
		while let ast::Expr::Apply(call) = expr {
			expr = call.lambda()?;
			function = Some(u32::from(expr.any().text_range().end()));
		}
		Some(span.contains(part) && (part.low() - base) as u32 >= function?)
	})
	.unwrap_or(false)
}

/// The expression that gives the value computed at `span`: what a function
/// there returns, since a builtin such as `map` calls it at its own position.
pub(super) fn given_back(source: &SourceCode, span: Span) -> Span {
	let span = source.original_span(span);
	let file = source.get_file(span);
	with_tree(source, span, |tree, range| {
		let mut expr = expression_at(tree, &range)?;
		// The position of an operator is not that of an expression.
		let at = expr.any().text_range();
		if (at.start().into(), at.end().into()) != (range.start, range.end) {
			return None;
		}
		while let ast::Expr::Lambda(function) = expr {
			expr = function.body()?;
		}
		let at = expr.any().text_range();
		Some(
			file.span
				.subspan(u32::from(at.start()).into(), u32::from(at.end()).into()),
		)
	})
	.unwrap_or(span)
}

/// The place of the expression at `span`.
pub(super) fn place(source: &SourceCode, span: Span) -> Option<Place> {
	with_tree(source, span, |tree, range| {
		expression_at(tree, &range).map(|expr| place_of(expr.any()))
	})
}

/// Whether the function at `span` is the value of a binding called `name`, or
/// what such a function returns for its first parameters. The evaluator also
/// gives a function that is only written somewhere in the binding its name.
pub(super) fn is_called(source: &SourceCode, span: Span, name: &str) -> bool {
	with_tree(source, span, |tree, range| {
		let mut node = expression_at(tree, &range)?.any();
		loop {
			let parent = node.parent()?;
			if let Some(binding) = parent.cast::<ast::AttrpathValue>() {
				let last = binding.attrpath()?.attrs().last()?;
				return Some(binding.value()?.id() == node.id() && attribute_text(last) == name);
			}
			if parent.cast::<ast::Lambda>().is_none() && parent.cast::<ast::Paren>().is_none() {
				return None;
			}
			node = parent;
		}
	})
	.unwrap_or(false)
}

/// The name an attribute is written with, unless it is computed.
pub(super) fn static_name(attr: ast::Attr<'_>) -> Option<String> {
	match attr {
		ast::Attr::Ident(ident) => Some(ident.text().to_owned()),
		ast::Attr::Str(string) => text(string),
		ast::Attr::Dynamic(attr) => match attr.expr()? {
			ast::Expr::Str(string) => text(string),
			_ => None,
		},
	}
}

/// The text of a string without interpolations.
fn text(string: ast::Str<'_>) -> Option<String> {
	match string.normalized_parts().as_slice() {
		[] => Some(String::new()),
		[ast::InterpolPart::Literal(text)] => Some(text.to_string()),
		_ => None,
	}
}

/// What the source says about the value of an expression that needs no
/// computation.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Literal {
	Null,
	Bool(bool),
	Integer(i64),
	Float(f64),
	Text(String),
	/// A string with interpolations.
	Interpolated,
	Path,
	List(usize),
	/// The names that are not computed, and whether those are all.
	Set(Vec<String>, bool),
	Function,
}

/// The value that `expr` writes down. The names `null`, `true` and `false`
/// must not be bound to anything else.
pub(super) fn literal(expr: ast::Expr<'_>) -> Option<Literal> {
	Some(match expr {
		ast::Expr::Paren(paren) => return literal(paren.expr()?),
		ast::Expr::Ident(name) => match name.text() {
			"null" => Literal::Null,
			"true" => Literal::Bool(true),
			"false" => Literal::Bool(false),
			_ => return None,
		},
		ast::Expr::Literal(literal) => match literal.kind() {
			ast::LiteralKind::Integer(token) => Literal::Integer(token.value().ok()?),
			ast::LiteralKind::Float(token) => Literal::Float(token.value().ok()?),
			ast::LiteralKind::Uri(token) => Literal::Text(token.text().to_owned()),
		},
		ast::Expr::Str(string) => text(string).map_or(Literal::Interpolated, Literal::Text),
		ast::Expr::PathRel(_)
		| ast::Expr::PathAbs(_)
		| ast::Expr::PathHome(_)
		| ast::Expr::PathSearch(_) => Literal::Path,
		ast::Expr::List(list) => Literal::List(list.items().count()),
		ast::Expr::AttrSet(set) => {
			let mut names = vec![];
			let mut all = true;
			let mut add = |name: Option<String>| match name {
				Some(name) => names.push(name),
				None => all = false,
			};
			for entry in set.entries() {
				match entry {
					ast::Entry::AttrpathValue(binding) => {
						add(static_name(binding.attrpath()?.attrs().next()?));
					}
					ast::Entry::Inherit(inherit) => {
						inherit.attrs().for_each(|attr| add(static_name(attr)))
					}
				}
			}
			Literal::Set(names, all)
		}
		ast::Expr::Lambda(_) => Literal::Function,
		_ => return None,
	})
}

impl Literal {
	/// Whether an evaluation that computed this expression can have given
	/// `value`.
	pub(super) fn can_be(&self, value: &Value) -> bool {
		match (self, value) {
			(Literal::Null, Value::Null) => true,
			(Literal::Bool(a), Value::Bool(b)) => a == b,
			(Literal::Integer(a), Value::Integer(b)) => a == b,
			(Literal::Float(a), Value::Float(b)) => a == b,
			(Literal::Text(a), Value::String(b)) => a.as_bytes() == b.as_bytes(),
			(Literal::Interpolated, Value::String(_)) => true,
			(Literal::Path, Value::Path(_)) => true,
			(Literal::List(length), Value::List(list)) => list.len() == *length,
			(Literal::Set(names, all), Value::Attrs(set)) => {
				let distinct: std::collections::BTreeSet<&String> = names.iter().collect();
				names.iter().all(|name| set.select(name.as_str()).is_some())
					&& (!all || set.len() == distinct.len())
			}
			(Literal::Function, Value::Closure(_)) => true,
			_ => false,
		}
	}

	/// Whether this can be a definition of an option that has `value`. Other
	/// definitions can add to it, and a type can convert it.
	pub(super) fn can_define(&self, value: &Value) -> bool {
		match (self, value) {
			(Literal::Bool(a), Value::Bool(b)) => a == b,
			(Literal::Integer(a), Value::Integer(b)) => a == b,
			(Literal::Float(a), Value::Float(b)) => a == b,
			(Literal::Text(a), Value::String(b)) => bstr::ByteSlice::contains_str(b.as_bytes(), a),
			_ => true,
		}
	}

	/// Whether a message that prints the value of this expression can print
	/// `text`.
	pub(super) fn can_print(&self, text: &str) -> bool {
		match self {
			Literal::Null => text == "null",
			Literal::Bool(value) => text == value.to_string(),
			Literal::Integer(value) => text == value.to_string(),
			Literal::Float(value) => text.parse() == Ok(*value),
			Literal::Text(value) => {
				let mut quoted = String::from('"');
				for c in value.chars() {
					match c {
						'"' => quoted.push_str("\\\""),
						'\\' => quoted.push_str("\\\\"),
						'\n' => quoted.push_str("\\n"),
						'\r' => quoted.push_str("\\r"),
						'\t' => quoted.push_str("\\t"),
						c => quoted.push(c),
					}
				}
				quoted.push('"');
				// `toPretty` shows several lines as an indented string.
				text == quoted.replace("${", "\\${") || text.starts_with("''")
			}
			Literal::Interpolated => text.starts_with(['"', '\'']),
			Literal::Path => text.starts_with('/'),
			Literal::List(_) => text.starts_with('['),
			Literal::Set(..) => text.starts_with(['{', '<']),
			Literal::Function => text.starts_with('<'),
		}
	}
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
		assert_eq!(
			place_of_text("{ a, b ? 1 + 2 }: b", "1 + 2"),
			Place::Default("b".into())
		);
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
	fn splits_quoted_option_paths() {
		assert_eq!(
			option_path("services.nginx.virtualHosts.\"example.org\".root"),
			["services", "nginx", "virtualHosts", "example.org", "root"]
		);
	}
}
