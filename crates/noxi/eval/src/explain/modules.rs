//! Definitions of a module option, found in the syntax tree.
//!
//! The module system names an option and the files that define it, but no
//! position in them. A definition is found by walking down from where modules
//! start, along the parts that keep the option's path. A set that merely
//! looks like a definition is therefore not taken for one. Where the walk
//! meets a value that the source does not tell, it says so.

use std::ops::Range;

use rnix::ast::BinOpKind;

use super::syntax::{self, Literal, static_name};
use crate::syntax::Tree;
use crate::syntax::ast::{self, AstNode, HasEntry};

/// How a module is known to the module system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Root {
	/// The file it is in, by which messages name it.
	File,
	/// Passed to an evaluation without a name of its own. NixOS names it by
	/// the file with the call.
	Unnamed,
	/// It sets `_file`, and is named by that.
	Renamed,
}

/// A definition found in the source.
#[derive(Clone, Debug)]
pub(super) struct Definition {
	/// The binding.
	pub(super) range: Range<u32>,
	/// Its value, if it is the whole one of the option and written there.
	pub(super) value: Option<Literal>,
	/// Whether it holds under a condition or can have less priority than the
	/// default of the option, so that this can take effect instead.
	pub(super) guarded: bool,
	pub(super) root: Root,
	/// Whether this is the definition of the whole list, for an element of it
	/// that the source does not tell.
	pub(super) whole: bool,
}

/// What the modules in a file say about an option.
#[derive(Clone, Debug, Default)]
pub(super) struct Definitions {
	pub(super) found: Vec<Definition>,
	/// For each kind of root, whether a part of its modules that can define
	/// the option could not be read from the source.
	pub(super) opaque: Vec<Root>,
	/// Whether a module of the file declares the option or can do so. Messages
	/// give the default of an option as a definition in that file.
	pub(super) declared: bool,
}

/// Functions of the Nixpkgs library that give back the last of this many
/// arguments, or a definition that has its content.
const WRAPPERS: &[(&str, usize)] = &[
	("mkIf", 2),
	("mkDefault", 1),
	("mkForce", 1),
	("mkOverride", 2),
	("mkOptionDefault", 1),
	("mkImageMediaOverride", 1),
	("mkVMOverride", 1),
	("mkBefore", 1),
	("mkAfter", 1),
	("mkOrder", 2),
	("optionalAttrs", 2),
];

/// Those of them that give a definition more priority than the default of the
/// option has, and set no condition.
const PRIORITIES: &[&str] = &[
	"mkDefault",
	"mkForce",
	"mkImageMediaOverride",
	"mkVMOverride",
];

/// The deepest nesting that is followed.
const MAX_DEPTH: usize = 64;

struct Walk<'a> {
	option: &'a [String],
	root: Root,
	/// How many conditions and low priorities are around the current expression.
	guards: usize,
	depth: usize,
	/// The binding that is being read.
	binding: Range<u32>,
	out: Definitions,
	/// The functions that are modules, with the path of the option each is a
	/// submodule of.
	functions: Vec<(Range<u32>, Vec<String>)>,
}

fn range(node: ast::AnyNode<'_>) -> Range<u32> {
	let range = node.text_range();
	range.start().into()..range.end().into()
}

/// The function and arguments of a call.
fn applied(apply: ast::Apply<'_>) -> Option<(ast::Expr<'_>, Vec<ast::Expr<'_>>)> {
	let mut arguments = vec![];
	let mut function = ast::Expr::Apply(apply);
	loop {
		function = match function {
			ast::Expr::Apply(apply) => {
				arguments.push(apply.argument()?);
				apply.lambda()?
			}
			ast::Expr::Paren(paren) => paren.expr()?,
			_ => {
				arguments.reverse();
				return Some((function, arguments));
			}
		};
	}
}

/// The last name of the function that is called, whichever one that is.
fn called_name(function: ast::Expr<'_>) -> Option<String> {
	match function {
		ast::Expr::Ident(name) => Some(name.text().to_owned()),
		ast::Expr::Select(select) => static_name(select.attrpath()?.attrs().last()?),
		_ => None,
	}
}

/// The name and arguments of a call of a function of the Nixpkgs library.
/// Another function with such a name can do anything.
fn call(apply: ast::Apply<'_>) -> Option<(String, Vec<ast::Expr<'_>>)> {
	let (function, arguments) = applied(apply)?;
	is_from_library(function, 0).then_some((called_name(function)?, arguments))
}

/// The parts of the library that have functions it has itself as well.
const LIBRARY_PARTS: &[&str] = &["modules", "lists", "attrsets"];

/// Whether `function` is one of the library, as far as names tell.
fn is_from_library(function: ast::Expr<'_>, depth: usize) -> bool {
	if depth > MAX_DEPTH || settle(function, depth).is_some() {
		// It is written in this file.
		return false;
	}
	match function {
		ast::Expr::Paren(paren) => paren
			.expr()
			.is_some_and(|expr| is_from_library(expr, depth + 1)),
		ast::Expr::Select(select) => {
			let Some(path) = select.attrpath() else {
				return false;
			};
			let names: Vec<Option<String>> = path.attrs().map(static_name).collect();
			let Some((_, before)) = names.split_last() else {
				return false;
			};
			is_library(select.expr(), before, depth + 1)
		}
		ast::Expr::Ident(name) => match binding_of(name.any(), name.text()) {
			Bound::To(expr) => is_from_library(expr, depth + 1),
			Bound::From(set) => is_library(Some(set), &[], depth + 1),
			Bound::Unknown => false,
			// From a `with`, or a name that is not bound at all.
			Bound::Not => {
				let mut namespaces = vec![];
				let mut node = Some(name.any());
				while let Some(current) = node {
					let parent = current.parent();
					if let Some(scope) = parent.and_then(|parent| parent.cast::<ast::With>())
						&& scope.body().is_some_and(|body| body.id() == current.id())
					{
						namespaces.push(scope.namespace());
					}
					node = parent;
				}
				namespaces.is_empty()
					|| namespaces
						.into_iter()
						.any(|namespace| is_library(namespace, &[], depth + 1))
			}
		},
		_ => false,
	}
}

/// Whether the attribute `path` of `set` is the library, by its name.
fn is_library(set: Option<ast::Expr<'_>>, path: &[Option<String>], depth: usize) -> bool {
	if depth > MAX_DEPTH {
		return false;
	}
	let mut path = path;
	while let [before @ .., Some(last)] = path
		&& LIBRARY_PARTS.contains(&last.as_str())
	{
		path = before;
	}
	if let Some(last) = path.last() {
		return last.as_deref() == Some("lib");
	}
	match set {
		Some(ast::Expr::Paren(paren)) => is_library(paren.expr(), &[], depth + 1),
		Some(ast::Expr::Select(select)) => {
			let Some(path) = select.attrpath() else {
				return false;
			};
			let names: Vec<Option<String>> = path.attrs().map(static_name).collect();
			is_library(select.expr(), &names, depth + 1)
		}
		Some(ast::Expr::Ident(name)) => {
			// `lib = a // b;` can have functions of its own.
			let extended = matches!(
				settle(ast::Expr::Ident(name), depth),
				Some(ast::Expr::BinOp(_) | ast::Expr::AttrSet(_))
			);
			!extended
				&& (name.text() == "lib"
					|| match binding_of(name.any(), name.text()) {
						Bound::To(expr) => is_library(Some(expr), &[], depth + 1),
						_ => false,
					})
		}
		_ => false,
	}
}

/// What a name is bound to by the scopes around it.
enum Bound<'t> {
	To(ast::Expr<'t>),
	/// The attribute of this set with the same name.
	From(ast::Expr<'t>),
	/// A parameter, or bound in more than one place.
	Unknown,
	Not,
}

/// What `name` is bound to where it is used at `node`.
fn binding_of<'t>(node: ast::AnyNode<'t>, name: &str) -> Bound<'t> {
	let mut child = node;
	while let Some(parent) = child.parent() {
		let own = child
			.cast::<ast::Inherit>()
			.is_some_and(|inherit| inherit.from().is_none());
		let entries: Vec<ast::Entry<'t>> = if own {
			vec![]
		} else if let Some(scope) = parent.cast::<ast::LetIn>() {
			scope.entries().collect()
		} else if let Some(scope) = parent.cast::<ast::AttrSet>()
			&& scope.rec_token().is_some()
		{
			scope.entries().collect()
		} else {
			vec![]
		};
		let mut found = vec![];
		for entry in entries {
			match entry {
				ast::Entry::AttrpathValue(binding) => {
					let mut names = binding
						.attrpath()
						.into_iter()
						.flat_map(|path| path.attrs())
						.map(static_name);
					if names.next().flatten().as_deref() == Some(name) {
						found.push(match binding.value() {
							Some(value) if names.next().is_none() => Bound::To(value),
							_ => Bound::Unknown,
						});
					}
				}
				ast::Entry::Inherit(inherit) => {
					if inherit
						.attrs()
						.any(|attr| static_name(attr).as_deref() == Some(name))
					{
						found.push(match inherit.from() {
							Some(from) => from.expr().map_or(Bound::Unknown, Bound::From),
							None => binding_of(parent, name),
						});
					}
				}
			}
		}
		if let Some(only) = found.pop() {
			return if found.is_empty() {
				only
			} else {
				Bound::Unknown
			};
		}
		if let Some(lambda) = parent.cast::<ast::Lambda>()
			&& lambda.param().is_none_or(|param| takes(param, name))
		{
			return Bound::Unknown;
		}
		child = parent;
	}
	Bound::Not
}

/// Whether a function with the parameter `param` binds `name`.
fn takes(param: ast::Param<'_>, name: &str) -> bool {
	match param {
		ast::Param::IdentParam(param) => param.text() == name,
		ast::Param::Pattern(pattern) => {
			pattern
				.pat_entries()
				.any(|entry| entry.ident().is_some_and(|ident| ident.text() == name))
				|| pattern
					.pat_bind()
					.and_then(|bind| bind.ident())
					.is_some_and(|ident| ident.text() == name)
		}
	}
}

/// The value a name stands for, if a `let` or recursive set around `node`
/// binds it in one place.
fn bound<'t>(node: ast::AnyNode<'t>, name: &str) -> Option<ast::Expr<'t>> {
	let mut child = node;
	while let Some(parent) = child.parent() {
		// `inherit name;` in a set reads it from outside of the set.
		let own = child
			.cast::<ast::Inherit>()
			.is_some_and(|inherit| inherit.from().is_none());
		if own {
			child = parent;
			// Past the set itself.
			continue;
		}
		if let Some(scope) = parent.cast::<ast::LetIn>() {
			if let Some(found) = entry_value(scope, parent, name) {
				return found;
			}
		} else if let Some(scope) = parent.cast::<ast::AttrSet>()
			&& scope.rec_token().is_some()
			&& let Some(found) = entry_value(scope, parent, name)
		{
			return found;
		}
		if let Some(lambda) = parent.cast::<ast::Lambda>()
			&& takes(lambda.param()?, name)
		{
			return None;
		}
		child = parent;
	}
	None
}

/// The number of the element that a component of an option path names, as
/// messages about one element of a list do.
fn element_of(name: &str) -> Option<usize> {
	let (_, entry) = name
		.strip_prefix("[definition ")?
		.strip_suffix(']')?
		.split_once("-entry ")?;
	entry.parse().ok().filter(|entry| *entry > 0)
}

/// The value of the entry `name`: `None` if there is none, and `Some(None)`
/// if it is bound, but not to one expression.
fn entry_value<'t>(
	entries: impl HasEntry<'t>,
	node: ast::AnyNode<'t>,
	name: &str,
) -> Option<Option<ast::Expr<'t>>> {
	let mut found: Option<Option<ast::Expr<'t>>> = None;
	let mut computed = false;
	for entry in entries.entries() {
		let value = match entry {
			ast::Entry::AttrpathValue(binding) => {
				let Some(path) = binding.attrpath() else {
					continue;
				};
				let mut names = path.attrs().map(static_name);
				match names.next() {
					Some(Some(first)) if first == name => {}
					Some(None) => {
						computed = true;
						continue;
					}
					_ => continue,
				}
				binding.value().filter(|_| names.next().is_none())
			}
			ast::Entry::Inherit(inherit) => {
				if !inherit
					.attrs()
					.any(|attr| static_name(attr).as_deref() == Some(name))
				{
					continue;
				}
				match inherit.from() {
					Some(from) => from.expr().and_then(|from| attribute(from, name, 0)),
					None => bound(node, name),
				}
			}
		};
		found = Some(if found.is_some() { None } else { value });
	}
	found.or(computed.then_some(None))
}

/// The attribute `name` of `set`, if that is written in the file.
fn attribute<'t>(set: ast::Expr<'t>, name: &str, depth: usize) -> Option<ast::Expr<'t>> {
	match settle(set, depth + 1)? {
		ast::Expr::AttrSet(set) => entry_value(set, set.any(), name)?,
		_ => None,
	}
}

/// The expression that gives `expr` its value, past parentheses and names.
fn settle(expr: ast::Expr<'_>, depth: usize) -> Option<ast::Expr<'_>> {
	if depth > MAX_DEPTH {
		return None;
	}
	match expr {
		ast::Expr::Paren(paren) => settle(paren.expr()?, depth + 1),
		ast::Expr::Ident(name) if matches!(name.text(), "null" | "true" | "false") => Some(expr),
		ast::Expr::Ident(name) => settle(bound(name.any(), name.text())?, depth + 1),
		ast::Expr::Select(select) if select.default_expr().is_none() => {
			let mut value = select.expr()?;
			for attr in select.attrpath()?.attrs() {
				value = attribute(value, &static_name(attr)?, depth)?;
			}
			settle(value, depth + 1)
		}
		_ => Some(expr),
	}
}

impl Walk<'_> {
	fn opaque(&mut self) {
		if !self.out.opaque.contains(&self.root) {
			self.out.opaque.push(self.root);
		}
	}

	/// Read `expr` as [`content`](Self::content), but of a definition that does
	/// not always take effect.
	fn guarded(&mut self, expr: Option<ast::Expr<'_>>, path: &[String], module: bool) {
		self.guards += 1;
		if let Some(expr) = expr {
			self.content(expr, path, module);
		}
		self.guards -= 1;
	}

	/// Read `expr` as a definition of the option at `path`, which is outside
	/// of the wanted one, or as a module if `module` is set.
	fn content(&mut self, expr: ast::Expr<'_>, path: &[String], module: bool) {
		if self.depth > MAX_DEPTH {
			return self.opaque();
		}
		self.depth += 1;
		match self
			.option
			.get(path.len())
			.and_then(|name| element_of(name))
		{
			Some(number) => self.element(expr, path, number),
			None => self.read(expr, path, module),
		}
		self.depth -= 1;
	}

	/// Read the element `number` of the list `expr`, which defines the option
	/// at `path`.
	fn element(&mut self, expr: ast::Expr<'_>, path: &[String], number: usize) {
		if self.depth > MAX_DEPTH {
			return self.not_told();
		}
		self.depth += 1;
		let sides = |walk: &mut Self, sides: [Option<ast::Expr<'_>>; 2]| {
			walk.guards += 1;
			for side in sides.into_iter().flatten() {
				walk.element(side, path, number);
			}
			walk.guards -= 1;
		};
		match settle(expr, 0) {
			Some(ast::Expr::List(list)) => {
				if let Some(item) = list.items().nth(number - 1) {
					let mut full = path.to_vec();
					full.push(self.option[path.len()].clone());
					if full.len() == self.option.len() {
						self.out.found.push(Definition {
							range: range(item.any()),
							value: written(item, 0),
							guarded: self.guards > 0 || can_yield(Some(item), 0),
							root: self.root,
							whole: false,
						});
					} else {
						self.content(item, &full, false);
					}
				}
			}
			Some(ast::Expr::LetIn(scope)) => sides(self, [scope.body(), None]),
			Some(ast::Expr::With(scope)) => sides(self, [scope.body(), None]),
			Some(ast::Expr::Assert(scope)) => sides(self, [scope.body(), None]),
			Some(ast::Expr::IfElse(branch)) => sides(self, [branch.body(), branch.else_body()]),
			Some(ast::Expr::Apply(apply)) => match call(apply) {
				Some((name, arguments)) if name == "mkMerge" && arguments.len() == 1 => {
					self.elements(arguments[0], &mut |walk, item| {
						walk.element(item, path, number)
					});
				}
				Some((name, arguments))
					if WRAPPERS.contains(&(name.as_str(), arguments.len()))
						|| name == "optionals" && arguments.len() == 2 =>
				{
					sides(self, [arguments.last().copied(), None]);
				}
				_ => self.not_told(),
			},
			_ => self.not_told(),
		}
		self.depth -= 1;
	}

	/// Note the definition being read as one that can have the element that is
	/// looked for.
	fn not_told(&mut self) {
		self.opaque();
		self.out.found.push(Definition {
			range: self.binding.clone(),
			value: None,
			guarded: true,
			root: self.root,
			whole: true,
		});
	}

	fn read(&mut self, expr: ast::Expr<'_>, path: &[String], module: bool) {
		let Some(expr) = settle(expr, 0) else {
			return self.opaque();
		};
		let mut inside = |expr: Option<ast::Expr<'_>>| {
			if let Some(expr) = expr {
				self.content(expr, path, module);
			}
		};
		match expr {
			ast::Expr::LetIn(scope) => inside(scope.body()),
			ast::Expr::With(scope) => inside(scope.body()),
			ast::Expr::Assert(scope) => inside(scope.body()),
			ast::Expr::IfElse(branch) => {
				self.guarded(branch.body(), path, module);
				self.guarded(branch.else_body(), path, module);
			}
			ast::Expr::BinOp(update) if update.operator() == Some(BinOpKind::Update) => {
				inside(update.lhs());
				inside(update.rhs());
			}
			ast::Expr::Lambda(function) => {
				self.functions.push((range(function.any()), path.to_vec()));
				if let Some(body) = function.body() {
					self.content(body, path, true);
				}
			}
			ast::Expr::Apply(apply) => match call(apply) {
				Some((name, arguments)) if name == "mkMerge" && arguments.len() == 1 => {
					self.elements(arguments[0], &mut |walk, item| {
						walk.content(item, path, module)
					});
				}
				Some((name, arguments)) if name == "recursiveUpdate" && arguments.len() == 2 => {
					inside(Some(arguments[0]));
					inside(Some(arguments[1]));
				}
				Some((name, arguments)) if WRAPPERS.contains(&(name.as_str(), arguments.len())) => {
					if PRIORITIES.contains(&name.as_str()) {
						inside(arguments.last().copied());
					} else {
						self.guarded(arguments.last().copied(), path, module);
					}
				}
				_ => self.opaque(),
			},
			ast::Expr::AttrSet(set) => {
				let root = self.root;
				if module && entry_value(set, set.any(), "_file").is_some() {
					self.root = Root::Renamed;
				}
				self.entries(set, path, module);
				self.root = root;
			}
			// A module in a file of its own is read there, but not as a part
			// of this option.
			ast::Expr::PathRel(_) | ast::Expr::PathAbs(_) if module => {
				if !path.is_empty() {
					self.opaque();
				}
			}
			// Values without definitions in them.
			ast::Expr::Literal(_) | ast::Expr::Str(_) | ast::Expr::List(_) => {}
			_ => self.opaque(),
		}
	}

	/// Read each element of the list `expr`.
	fn elements(&mut self, expr: ast::Expr<'_>, each: &mut dyn FnMut(&mut Self, ast::Expr<'_>)) {
		if self.depth > MAX_DEPTH {
			return self.opaque();
		}
		self.depth += 1;
		match settle(expr, 0) {
			Some(ast::Expr::List(list)) => {
				for item in list.items() {
					each(self, item);
				}
			}
			Some(ast::Expr::BinOp(both)) if both.operator() == Some(BinOpKind::Concat) => {
				for side in both.lhs().into_iter().chain(both.rhs()) {
					self.elements(side, each);
				}
			}
			Some(ast::Expr::IfElse(branch)) => {
				self.guards += 1;
				for side in branch.body().into_iter().chain(branch.else_body()) {
					self.elements(side, each);
				}
				self.guards -= 1;
			}
			Some(ast::Expr::LetIn(scope)) if scope.body().is_some() => {
				self.elements(scope.body().expect("checked"), each);
			}
			Some(ast::Expr::With(scope)) if scope.body().is_some() => {
				self.elements(scope.body().expect("checked"), each);
			}
			Some(ast::Expr::Apply(apply)) => match call(apply) {
				Some((name, arguments)) if name == "optional" && arguments.len() == 2 => {
					self.guards += 1;
					each(self, arguments[1]);
					self.guards -= 1;
				}
				Some((name, arguments)) if name == "optionals" && arguments.len() == 2 => {
					self.guards += 1;
					self.elements(arguments[1], each);
					self.guards -= 1;
				}
				_ => self.opaque(),
			},
			_ => self.opaque(),
		}
		self.depth -= 1;
	}

	fn entries(&mut self, set: ast::AttrSet<'_>, path: &[String], module: bool) {
		for entry in set.entries() {
			match entry {
				ast::Entry::AttrpathValue(binding) => {
					let (Some(names), Some(value)) = (binding.attrpath(), binding.value()) else {
						continue;
					};
					let mut names: Vec<Option<String>> = names.attrs().map(static_name).collect();
					// A set given to a submodule is a module as well.
					if (module || !path.is_empty())
						&& names.len() == 1
						&& names[0].as_deref() == Some("imports")
					{
						self.elements(value, &mut |walk, item| walk.content(item, path, true));
						continue;
					}
					if module {
						match names[0].as_deref() {
							Some("options") => {
								let wanted = &self.option[path.len()..];
								self.out.declared |= declares(Some(value), &names[1..], wanted, 0);
								continue;
							}
							Some(
								"_file" | "key" | "disabledModules" | "freeformType" | "_class",
							) => continue,
							Some("config") => {
								names.remove(0);
							}
							_ => {}
						}
					}
					if names.is_empty() {
						self.content(value, path, false);
						continue;
					}
					self.definition(range(binding.any()), Some(value), path, names);
				}
				ast::Entry::Inherit(inherit) => {
					for attr in inherit.attrs() {
						let Some(name) = static_name(attr) else {
							continue;
						};
						let value = match inherit.from() {
							Some(from) => from.expr().and_then(|from| attribute(from, &name, 0)),
							None => bound(set.any(), &name),
						};
						if module && name == "options" {
							let wanted = &self.option[path.len()..];
							self.out.declared |= declares(value, &[], wanted, 0);
							continue;
						}
						self.definition(range(attr.any()), value, path, vec![Some(name)]);
					}
				}
			}
		}
	}

	/// Read the binding at `range` of the attribute `names` of `path`.
	fn definition(
		&mut self,
		range: Range<u32>,
		value: Option<ast::Expr<'_>>,
		path: &[String],
		names: Vec<Option<String>>,
	) {
		let mut computed = false;
		for (wanted, name) in self.option[path.len()..].iter().zip(&names) {
			match name {
				_ if wanted == "*" => {}
				Some(name) if name == wanted => {}
				Some(_) => return,
				None => computed = true,
			}
		}
		if computed {
			// It can be the wanted one.
			return self.opaque();
		}
		let length = path.len() + names.len();
		if length >= self.option.len() {
			self.out.found.push(Definition {
				guarded: self.guards > 0 || can_yield(value, 0),
				range,
				value: value
					.filter(|_| length == self.option.len())
					.and_then(|value| written(value, 0)),
				root: self.root,
				whole: false,
			});
			return;
		}
		// A placeholder keeps the names that are really there.
		let names = names
			.into_iter()
			.map(|name| name.unwrap_or_else(|| "*".to_owned()));
		let full: Vec<String> = path.iter().cloned().chain(names).collect();
		let outer = std::mem::replace(&mut self.binding, range);
		match value {
			Some(value) => self.content(value, &full, false),
			None => self.opaque(),
		}
		self.binding = outer;
	}
}

/// Whether a definition with this value can take less effect than the default
/// of the option.
fn can_yield(value: Option<ast::Expr<'_>>, depth: usize) -> bool {
	match value.and_then(|value| settle(value, depth)) {
		Some(ast::Expr::Apply(apply)) => match call(apply) {
			Some((name, arguments))
				if arguments.len() == 1 && PRIORITIES.contains(&name.as_str()) =>
			{
				can_yield(arguments.last().copied(), depth + 1)
			}
			_ => true,
		},
		// Each of these can give back a call.
		Some(
			ast::Expr::IfElse(_)
			| ast::Expr::LetIn(_)
			| ast::Expr::With(_)
			| ast::Expr::Assert(_)
			| ast::Expr::Select(_),
		)
		| None => true,
		Some(ast::Expr::BinOp(both)) => both.operator() == Some(BinOpKind::Update),
		Some(_) => false,
	}
}

/// Whether the options `value`, bound to `names` below `options`, can have the
/// one at `wanted`.
fn declares(
	value: Option<ast::Expr<'_>>,
	names: &[Option<String>],
	wanted: &[String],
	depth: usize,
) -> bool {
	let is_other = |(name, wanted): (&Option<String>, &String)| {
		wanted != "*" && name.as_ref().is_some_and(|name| name != wanted)
	};
	if names.iter().zip(wanted).any(is_other) {
		return false;
	}
	let Some(wanted) = wanted.get(names.len()..).filter(|rest| !rest.is_empty()) else {
		return true;
	};
	match value.and_then(|value| settle(value, depth)) {
		Some(ast::Expr::AttrSet(set)) => set.entries().any(|entry| match entry {
			ast::Entry::AttrpathValue(binding) => {
				let names: Vec<Option<String>> = binding
					.attrpath()
					.map(|path| path.attrs().map(static_name).collect())
					.unwrap_or_default();
				declares(binding.value(), &names, wanted, depth + 1)
			}
			ast::Entry::Inherit(inherit) => inherit
				.attrs()
				.any(|name| declares(None, &[static_name(name)], wanted, depth + 1)),
		}),
		_ => true,
	}
}

/// The value a definition gives its option, if it is written in the file.
fn written(expr: ast::Expr<'_>, depth: usize) -> Option<Literal> {
	let expr = settle(expr, depth)?;
	if let ast::Expr::Apply(apply) = expr {
		let (name, arguments) = call(apply)?;
		return WRAPPERS
			.contains(&(name.as_str(), arguments.len()))
			.then(|| written(*arguments.last()?, depth + 1))
			.flatten();
	}
	syntax::literal(expr)
}

/// Whether a file with this value can be a module, rather than the result of
/// a call.
fn is_module(expr: ast::Expr<'_>, depth: usize) -> bool {
	let inside = |expr: Option<ast::Expr<'_>>| expr.is_some_and(|expr| is_module(expr, depth + 1));
	match settle(expr, depth) {
		Some(ast::Expr::Lambda(function)) => inside(function.body()),
		Some(ast::Expr::LetIn(scope)) => inside(scope.body()),
		Some(ast::Expr::With(scope)) => inside(scope.body()),
		Some(ast::Expr::Assert(scope)) => inside(scope.body()),
		Some(ast::Expr::IfElse(branch)) => inside(branch.body()) || inside(branch.else_body()),
		Some(ast::Expr::BinOp(update)) => {
			update.operator() == Some(BinOpKind::Update)
				&& (inside(update.lhs()) || inside(update.rhs()))
		}
		Some(ast::Expr::Apply(apply)) => call(apply).is_some_and(|(name, arguments)| {
			name == "mkMerge" || WRAPPERS.contains(&(name.as_str(), arguments.len()))
		}),
		Some(ast::Expr::AttrSet(_)) => true,
		_ => false,
	}
}

/// Whether the expression at `node` is written as the argument of a call.
fn is_argument(node: ast::AnyNode<'_>) -> bool {
	let mut child = node;
	while let Some(parent) = child.parent() {
		if let Some(apply) = parent.cast::<ast::Apply>() {
			return apply
				.argument()
				.is_some_and(|argument| range(argument.any()) == range(child));
		}
		if parent.cast::<ast::Paren>().is_none() {
			return false;
		}
		child = parent;
	}
	false
}

fn walk<'a>(tree: &Tree<'_>, option: &'a [String]) -> Walk<'a> {
	let mut walk = Walk {
		option,
		root: Root::File,
		guards: 0,
		depth: 0,
		binding: 0..0,
		out: Definitions::default(),
		functions: vec![],
	};
	if is_module(tree.expr(), 0) {
		walk.content(tree.expr(), &[], true);
	}
	// The modules passed to `evalModules`, `nixosSystem` and the like.
	walk.root = Root::Unnamed;
	for node in tree.expr().descendants() {
		if let Some(set) = node.cast::<ast::AttrSet>()
			&& entry_value(set, node, "modules").is_some()
			&& !is_argument(node)
		{
			// It can become the argument of such a call elsewhere.
			walk.opaque();
		}
		let Some(apply) = node.cast::<ast::Apply>() else {
			continue;
		};
		let Some(argument) = apply.argument() else {
			continue;
		};
		let mut argument = argument;
		while let ast::Expr::Paren(paren) = argument {
			match paren.expr() {
				Some(inner) => argument = inner,
				None => break,
			}
		}
		let ast::Expr::AttrSet(set) = argument else {
			continue;
		};
		match entry_value(set, node, "modules") {
			Some(Some(modules)) => {
				walk.elements(modules, &mut |walk, item| walk.content(item, &[], true));
			}
			Some(None) => walk.opaque(),
			None => {}
		}
	}
	walk
}

/// The definitions of `option` in the modules of `file`. A leading `config`
/// is not part of an option path, and `*` in `option` stands for any name.
pub(super) fn definitions(file: &codemap::File, option: &[String]) -> Definitions {
	let mut out = syntax::with_file(file, |tree| Some(walk(tree, option).out)).unwrap_or_default();
	let mut seen: Vec<Range<u32>> = vec![];
	out.found.retain(|definition| {
		let new = !seen.contains(&definition.range);
		seen.push(definition.range.clone());
		new
	});
	out
}

/// The declarations of `option` in `code`, wherever a set binds the whole
/// path below `options`.
pub(super) fn declarations(code: &str, option: &[String]) -> Vec<Range<u32>> {
	let Some(last) = option.last() else {
		return vec![];
	};
	// Parsing all of a large module tree takes seconds.
	if !code.contains(last.as_str()) || !code.contains("options") {
		return vec![];
	}
	let Some(tree) = crate::syntax::parse(code) else {
		return vec![];
	};
	let mut wanted = vec!["options".to_owned()];
	wanted.extend_from_slice(option);
	let mut found = vec![];
	for node in tree.expr().descendants() {
		let Some(binding) = node.cast::<ast::AttrpathValue>() else {
			continue;
		};
		if binding
			.parent()
			.is_none_or(|parent| parent.kind() != rnix::SyntaxKind::NODE_ATTR_SET)
		{
			continue;
		}
		let Some(value) = binding.value() else {
			continue;
		};
		if let syntax::Place::Binding(path) = syntax::place_of(value.any())
			&& path == wanted
		{
			found.push(range(binding.any()));
		}
	}
	found
}

/// Whether `code` can make one option another name of a second one.
pub(super) fn can_rename(code: &str) -> bool {
	["mkRenamedOptionModule", "mkAliasOptionModule"]
		.iter()
		.any(|name| code.contains(name))
}

/// The options that a call in `code` makes other names of `option`, or of a
/// set it is in, with the position of the call. Only paths that are written
/// there as lists of strings are read.
pub(super) fn renamed(file: &codemap::File, option: &[String]) -> Vec<(Vec<String>, Range<u32>)> {
	fn path(expr: Option<ast::Expr<'_>>) -> Option<Vec<String>> {
		let ast::Expr::List(list) = settle(expr?, 0)? else {
			return None;
		};
		list.items()
			.map(|item| match syntax::literal(item)? {
				Literal::Text(name) => Some(name),
				_ => None,
			})
			.collect()
	}
	syntax::with_file(file, |tree| {
		let mut found = vec![];
		for node in tree.expr().descendants() {
			let Some((function, arguments)) = node.cast::<ast::Apply>().and_then(applied) else {
				continue;
			};
			let (from, to) = match (called_name(function).as_deref(), arguments.as_slice()) {
				(
					Some("mkRenamedOptionModule" | "mkAliasOptionModule" | "mkAliasOptionModuleMD"),
					[from, to],
				) => (path(Some(*from)), path(Some(*to))),
				(Some("mkRenamedOptionModuleWith"), [arguments]) => {
					let ast::Expr::AttrSet(set) = *arguments else {
						continue;
					};
					let value = |name| path(entry_value(set, set.any(), name).flatten());
					(value("from"), value("to"))
				}
				_ => continue,
			};
			let (Some(mut from), Some(to)) = (from, to) else {
				continue;
			};
			if let Some(rest) = option.strip_prefix(to.as_slice()) {
				from.extend_from_slice(rest);
				found.push((from, range(node)));
			}
		}
		Some(found)
	})
	.unwrap_or_default()
}

/// The option that the function at `function` is a submodule of. Empty for
/// one that is a module by itself, and `None` for one that is not known to
/// be a module.
pub(super) fn function_prefix(tree: &Tree<'_>, function: &Range<u32>) -> Option<Vec<String>> {
	// Every definition is on the way to an option whose names are all
	// placeholders.
	let any = vec!["*".to_owned(); 32];
	walk(tree, &any)
		.functions
		.into_iter()
		.find(|(range, _)| range == function)
		.map(|(_, path)| path)
}

#[cfg(test)]
mod tests {
	use super::super::syntax::option_path;
	use super::*;

	fn found(code: &str, option: &str) -> (Vec<String>, bool) {
		let mut files = codemap::CodeMap::new();
		let file = files.add_file("module.nix".into(), code.into());
		let definitions = definitions(&file, &option_path(option));
		let texts = definitions
			.found
			.iter()
			.map(|found| code[found.range.start as usize..found.range.end as usize].to_owned())
			.collect();
		(texts, !definitions.opaque.is_empty())
	}

	#[test]
	fn finds_definitions_by_option_path() {
		let code = "{ lib, ... }: let services.web.port = 0; in { services.web = { port = 1; host = \"x\"; }; config.services.web.port = lib.mkForce 2; services.db.port = 3; }";
		assert_eq!(
			found(code, "services.web.port").0,
			["port = 1;", "config.services.web.port = lib.mkForce 2;"]
		);
		assert_eq!(found(code, "services.web").0.len(), 2);
		assert_eq!(found(code, "services.<name>.port").0.len(), 3);
	}

	/// Each shape a definition is written in, with what is found of `a.b`
	/// and whether a part of the modules could not be read.
	#[test]
	fn follows_the_parts_that_keep_an_option_path() {
		let cases: &[(&str, &[&str], bool)] = &[
			("{ a.b = 1; }", &["a.b = 1;"], false),
			("{ a = { config, ... }: { b = 1; }; }", &["b = 1;"], false),
			("{ a = { imports = [ { b = 1; } ]; }; }", &["b = 1;"], false),
			(
				"let c = { a.b = 1; }; in { imports = [ c ]; }",
				&["a.b = 1;"],
				false,
			),
			("let b = 1; in { a = { inherit b; }; }", &["b"], false),
			("let s.b = 1; in { a = { inherit (s) b; }; }", &["b"], false),
			("let a = { b = 1; }; in { inherit a; }", &["b = 1;"], false),
			(
				"{ lib, ... }: { config = lib.mkMerge ([ { x = 1; } ] ++ lib.optional true { a.b = 1; }); }",
				&["a.b = 1;"],
				false,
			),
			(
				"{ lib, ... }: { a = lib.mkIf true (lib.mkForce { b = 1; }); }",
				&["b = 1;"],
				false,
			),
			(
				"{ a = { b = 1; } // { b = 2; }; }",
				&["b = 1;", "b = 2;"],
				false,
			),
			("{ a = f { b = 1; }; }", &[], true),
			("{ a.${n} = 1; }", &[], true),
			("{ imports = map f [ { a.b = 1; } ]; }", &[], true),
			("{ x = f { a.b = 1; }; }", &[], false),
			("{ x.imports = [ { a.b = 1; } ]; }", &[], false),
			// Functions with the names of those of the library.
			(
				"let mkForce = x: 2; in { a.b = 1; a = mkForce { b = 1; }; }",
				&["a.b = 1;"],
				true,
			),
			("{ own, ... }: { a = own.mkForce { b = 1; }; }", &[], true),
			(
				"{ own, ... }: with own; { a = mkIf c { b = 1; }; }",
				&[],
				true,
			),
			(
				"{ lib, ... }: with lib; { a = mkIf c { b = 1; }; }",
				&["b = 1;"],
				false,
			),
			(
				"{ lib, ... }: let inherit (lib.modules) mkIf; in { a = mkIf c { b = 1; }; }",
				&["b = 1;"],
				false,
			),
			(
				"{ pkgs, ... }: let l = pkgs.lib; f = l.mkIf; in { a = f c { b = 1; }; }",
				&[],
				true,
			),
			(
				"{ pkgs, ... }: let l = pkgs.lib; in { a = l.mkIf c { b = 1; }; }",
				&["b = 1;"],
				false,
			),
			(
				"evalModules { modules = [ { a.b = 1; } ]; }",
				&["a.b = 1;"],
				false,
			),
			// It can be passed to such a call by its name.
			("{ modules = [ { a.b = 1; } ]; }", &[], true),
			("{ x.modules = [ { a.b = 1; } ]; }", &[], false),
		];
		for (code, expected, opaque) in cases {
			let (texts, unread) = found(code, "a.b");
			assert_eq!(texts, *expected, "{code}");
			assert_eq!(unread, *opaque, "{code}");
		}
	}

	/// The elements of lists that a message names by their numbers.
	#[test]
	fn finds_an_element_of_a_list() {
		let element = "a.\"[definition 2-entry 2]\"";
		for (code, option, expected) in [
			("{ a = [ 1 \"x\" ]; }", element, vec!["\"x\""]),
			(
				"{ lib, ... }: { a = lib.mkIf c [ 1 \"x\" ]; }",
				element,
				vec!["\"x\""],
			),
			(
				"{ lib, ... }: { a = lib.mkMerge [ [ 3 ] [ 1 \"x\" ] ]; }",
				element,
				vec!["\"x\""],
			),
			(
				"{ a = if c then [ 1 2 ] else [ 3 4 ]; }",
				element,
				vec!["2", "4"],
			),
			// A shorter list has no such element.
			("{ a = [ 1 ]; }", element, vec![]),
			// Which side has the element depends on the length of the other.
			(
				"{ a = b ++ [ 1 \"x\" ]; }",
				element,
				vec!["a = b ++ [ 1 \"x\" ];"],
			),
			(
				"{ a = [ { b = 1; } { b = 2; } ]; }",
				"a.\"[definition 1-entry 2]\".b",
				vec!["b = 2;"],
			),
		] {
			assert_eq!(found(code, option).0, expected, "{code}");
		}
	}

	/// The names that another option was given.
	#[test]
	fn finds_renamed_options() {
		let mut files = codemap::CodeMap::new();
		let mut names = |code: &str| {
			let file = files.add_file("module.nix".into(), code.into());
			renamed(&file, &option_path("a.b.c"))
				.into_iter()
				.map(|(from, _)| from.join("."))
				.collect::<Vec<_>>()
		};
		assert_eq!(
			names("{ imports = [ (lib.mkRenamedOptionModule [ \"x\" ] [ \"a\" \"b\" ]) ]; }"),
			["x.c"]
		);
		assert_eq!(
			names(
				"[ (mkRenamedOptionModuleWith { sinceRelease = 1; from = [ \"y\" ]; to = [ \"a\" \"b\" \"c\" ]; }) ]"
			),
			["y"]
		);
		// Another option, and a path that is not written there.
		assert_eq!(
			names(
				"[ (mkAliasOptionModule [ \"x\" ] [ \"a\" \"d\" ]) (mkAliasOptionModule old [ \"a\" ]) ]"
			),
			Vec::<String>::new()
		);
	}

	/// Whether the module can declare `a.b`, and whether its definition of it
	/// always has more priority than a default there.
	#[test]
	fn knows_when_a_default_can_be_meant() {
		for (code, declared, yields) in [
			("{ options.a.b = o; a.b = 1; }", true, false),
			("{ options.a.b = o; a.b = mkForce 1; }", true, false),
			(
				"{ options.a.b = o; config = mkDefault { a.b = 1; }; }",
				true,
				false,
			),
			("{ options.a.b = o; a.b = true; }", true, false),
			("{ options.a.b = o; a.b = mkIf c 1; }", true, true),
			("{ options.a.b = o; a.b = mkForce (mkIf c 1); }", true, true),
			("{ options.a.b = o; a.b = mkOptionDefault 1; }", true, true),
			(
				"{ options.a.b = o; config = mkIf c { a.b = 1; }; }",
				true,
				true,
			),
			(
				"{ options.a.b = o; a.b = if c then mkIf d 1 else 1; }",
				true,
				true,
			),
			("{ options.a = { inherit b; }; a.b = 1; }", true, false),
			("{ options.a = mkOption { }; a.b = 1; }", true, false),
			("{ options.${n}.b = o; a.b = 1; }", true, false),
			("{ options = f x; a.b = 1; }", true, false),
			(
				"{ options = { a.c = o; b.b = o; }; a.b = mkIf c 1; }",
				false,
				true,
			),
			("{ a.b = 1; }", false, false),
		] {
			let mut files = codemap::CodeMap::new();
			let file = files.add_file("module.nix".into(), code.into());
			let definitions = definitions(&file, &option_path("a.b"));
			assert_eq!(definitions.declared, declared, "{code}");
			assert_eq!(definitions.found.len(), 1, "{code}");
			assert_eq!(definitions.found[0].guarded, yields, "{code}");
		}
	}

	#[test]
	fn knows_the_option_a_function_is_a_submodule_of() {
		let code = "{ lib, ... }: { hosts.a = { config, ... }: { port = 1; }; other = f (x: x); }";
		let tree = crate::syntax::parse(code).expect("valid source");
		let prefix = |text: &str| {
			let start = code.find(text).expect("text") as u32;
			let node = tree
				.expr()
				.descendants()
				.find(|node| node.cast::<ast::Lambda>().is_some() && range(*node).start == start)
				.expect("a function");
			function_prefix(&tree, &range(node))
		};
		assert_eq!(prefix("{ lib"), Some(vec![]));
		assert_eq!(prefix("{ config"), Some(vec!["hosts".into(), "a".into()]));
		assert_eq!(prefix("x: x"), None);
	}
}
