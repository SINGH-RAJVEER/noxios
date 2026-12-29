//! Where the values used by a failing expression were written.
//!
//! An evaluated value has no position of its own, so its origin is read from
//! the source, a step at a time: a name is followed to its binding, a
//! function's parameter to the argument of its call, and a selection into the
//! set it selects from. Where the source alone does not decide, the values
//! that the recorded frames could use do: which call made a deferred value,
//! which set of a `with` has a name, or whether a default was used. A step is
//! taken only if one of the two proves it. The expression arrived at is
//! compared with the value itself, and dropped if it cannot have given it.
//! The value of a module option is the one thing searched for by name, and
//! what is found is marked as such.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use codemap::{File, Span};
use rnix::ast::BinOpKind;
use serde::Serialize;

use super::context::ready;
use super::environment::{Environment, Found, Likeness, likeness};
use super::files::{Files, Location, Origin};
use super::syntax::{self, Literal, static_name};
use super::{failure, modules};
use crate::Value;
use crate::errors::ErrorKind;
use crate::syntax::Tree;
use crate::syntax::ast::{self, AstNode, HasEntry};

/// A value used by the failing expression.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Operand {
	/// The expression as written.
	pub expression: String,
	/// The call the value was passed to, if it is not a value of the failing
	/// expression itself. Whether that call looked at it is not known.
	pub passed_to: Option<String>,
	/// The positions the value came through, nearest first. The last one is
	/// where it was written, or as far as it could be followed.
	pub through: Vec<Location>,
	/// Definitions of the option the value is read from, found by its name.
	/// The module system decides which of them take effect.
	pub definitions: Vec<Location>,
	/// Where the value was set, for one the source does not lead to: the
	/// position the evaluator keeps with the attribute.
	pub set_at: Option<Location>,
	/// Whether `set_at` is that of one attribute of the value, which is a set
	/// with no position of its own.
	pub set_at_attribute: bool,
	/// Why the value could not be followed further.
	pub unknown: Option<String>,
	/// The call that gave the value, if it was followed to one, and the frame
	/// that names in it are looked up from.
	#[serde(skip)]
	pub(super) call: Option<(Span, Option<usize>)>,
}

/// The most attributes of a set that is named by one of them.
const MAX_NAMED_SET: usize = 64;
/// The most operands explained.
const MAX_OPERANDS: usize = 8;
/// The most operands looked at, with what was passed to calls that gave them.
const MAX_TRACED: usize = 64;
/// The most bindings, arguments and files one value is followed through.
const MAX_HOPS: usize = 64;
/// The most steps taken for one operand, those that only decide between two
/// others included.
const MAX_STEPS: usize = 4096;
/// The most branches of nested `if` expressions tried.
const MAX_BRANCHES: usize = 16;
/// The deepest nesting of questions about the source.
const MAX_DEPTH: usize = 24;

/// An expression and the attributes still to be selected from its value.
type Target = (Range<u32>, Vec<String>);

/// An expression, with the frame whose code its names can be read from.
#[derive(Clone)]
struct Point {
	file: Arc<File>,
	at: Range<u32>,
	path: Vec<String>,
	frame: Option<usize>,
}

enum Next {
	/// The value is written here.
	Written,
	/// The value is that of another expression in the file.
	Follow(Target),
	/// The value is the default of a selection, without its attribute.
	Default(Target),
	/// The value is a parameter of the function at `lambda`, which is
	/// followed by `inner` more parameters up to the function that runs.
	Parameter {
		name: String,
		/// Where the name was used.
		used: Range<u32>,
		lambda: Range<u32>,
		inner: usize,
		path: Vec<String>,
		/// Whether the parameter is an attribute of the argument.
		attribute: bool,
		/// The default of a parameter in a pattern, for an argument without it.
		default: Option<Range<u32>>,
	},
	/// The value is in the file an `import` names.
	Import {
		file: String,
		path: Vec<String>,
	},
	Unknown(String),
	/// The source here does not have what the value was read from, so the
	/// value is not from here.
	Contradiction,
}

pub(super) fn range(node: ast::AnyNode<'_>) -> Range<u32> {
	let range = node.text_range();
	range.start().into()..range.end().into()
}

fn span_of(file: &File, range: &Range<u32>) -> Span {
	file.span.subspan(range.start.into(), range.end.into())
}

fn unwrap_parens(mut expr: ast::Expr<'_>) -> Option<ast::Expr<'_>> {
	while let ast::Expr::Paren(paren) = expr {
		expr = paren.expr()?;
	}
	Some(expr)
}

enum Lookup {
	Found(Target),
	/// Bound outside of the entries by `inherit name;`.
	Outside,
	/// Set by several bindings together.
	Several,
	/// Not among the entries, and none of them is computed.
	Missing,
	/// An entry with a computed name could be the one.
	Computed,
}

/// Find the entry that binds the first of `path`. Several can, as in
/// `a.x = 1; a = { y = 2; };`, and the one that has all of `path` is meant.
fn entry<'a>(entries: impl HasEntry<'a>, path: &[String]) -> Lookup {
	let mut computed = false;
	let mut found: Vec<Target> = vec![];
	for entry in entries.entries() {
		match entry {
			ast::Entry::AttrpathValue(binding) => {
				let (Some(bound), Some(value)) = (binding.attrpath(), binding.value()) else {
					continue;
				};
				let bound: Vec<Option<String>> = bound.attrs().map(static_name).collect();
				let differs = bound
					.iter()
					.zip(path)
					.any(|(bound, name)| bound.as_ref().is_some_and(|bound| bound != name));
				if differs {
					continue;
				}
				if bound.iter().take(path.len()).any(Option::is_none) {
					computed = true;
				} else if bound.len() <= path.len() {
					let rest = &path[bound.len()..];
					// A literal set without the rest is not all of the value.
					if let (ast::Expr::AttrSet(set), false) = (value, rest.is_empty()) {
						match self::entry(set, rest) {
							Lookup::Missing => continue,
							Lookup::Computed => {
								computed = true;
								continue;
							}
							_ => {}
						}
					}
					found.push((range(value.any()), rest.to_vec()));
				} else {
					found.push((range(binding.any()), vec![]));
				}
			}
			ast::Entry::Inherit(inherit) => {
				if !inherit
					.attrs()
					.any(|attr| static_name(attr).as_ref() == Some(&path[0]))
				{
					continue;
				}
				return match inherit.from().and_then(|from| from.expr()) {
					Some(from) => Lookup::Found((range(from.any()), path.to_vec())),
					None => Lookup::Outside,
				};
			}
		}
	}
	match (found.pop(), found.is_empty()) {
		(Some(found), true) => Lookup::Found(found),
		(Some(_), false) => Lookup::Several,
		(None, _) if computed => Lookup::Computed,
		(None, _) => Lookup::Missing,
	}
}

/// The loaded file that `path`, written in `file`, refers to.
fn resolve_import(file: &str, path: &str, loaded: &dyn Fn(&str) -> bool) -> Option<String> {
	let mut resolved = PathBuf::new();
	for part in Path::new(file).parent()?.join(path).components() {
		match part {
			Component::CurDir => {}
			Component::ParentDir => {
				resolved.pop();
			}
			part => resolved.push(part),
		}
	}
	[resolved.clone(), resolved.join("default.nix")]
		.into_iter()
		.filter_map(|path| path.to_str().map(str::to_owned))
		.find(|path| loaded(path))
}

/// What a call was given for a parameter.
enum Passed {
	/// The expression of the argument.
	Argument(Point),
	/// The argument is a set without the attribute, so the default is used in
	/// this frame.
	Default(usize),
	Unknown(String),
}

/// What the module system was computing, for the names of options.
pub(super) struct Situation<'a> {
	pub(super) files: &'a Files,
	pub(super) environment: Environment<'a>,
	/// The option whose value was being computed, by the innermost message
	/// that names one.
	pub(super) option: Option<Vec<String>>,
}

/// What was come by on the way to an expression.
#[derive(Default)]
struct Way {
	/// The expressions that have the same value.
	through: Vec<Span>,
	arrived: bool,
	/// The attribute selected there, for the set an `inherit` takes it from.
	name: Option<String>,
}

struct Tracer<'a> {
	situation: &'a Situation<'a>,
	/// The expression that failed.
	failed: (Arc<File>, Range<u32>),
	/// The steps left for the operand.
	budget: Cell<usize>,
	/// The expression to stop at, if it is come by.
	until: Option<Span>,
	/// The sets of the `with` expressions that names were read from, by the
	/// place of the expression that gave each.
	namespaces: RefCell<Vec<(Span, Value)>>,
	/// The way there.
	passed: RefCell<Way>,
}

/// A function that takes one of several parameters.
struct Function<'a> {
	file: &'a File,
	lambda: &'a Range<u32>,
	/// How many parameters follow.
	inner: usize,
}

/// The applications that a call recorded at `expr` can be of: that itself,
/// and those of what it returns, if it is written in parentheses.
fn applications(expr: ast::Expr<'_>) -> Vec<ast::Expr<'_>> {
	let mut found: Vec<ast::Expr<'_>> = unwrap_parens(expr).into_iter().collect();
	let mut node = expr.any();
	while let Some(parent) = node.parent() {
		if let Some(apply) = parent.cast::<ast::Apply>() {
			if apply
				.lambda()
				.is_none_or(|function| function.any().id() != node.id())
			{
				break;
			}
			found.push(ast::Expr::Apply(apply));
		} else if parent.cast::<ast::Paren>().is_none() {
			break;
		}
		node = parent;
	}
	found
}

impl Tracer<'_> {
	fn files(&self) -> &Files {
		self.situation.files
	}

	fn environment(&self) -> &Environment<'_> {
		&self.situation.environment
	}

	fn loaded(&self, name: &str) -> bool {
		self.files().loaded.iter().any(|file| file.name() == name)
	}

	fn with_tree<T>(
		&self,
		file: &File,
		read: impl for<'t> FnOnce(&'t Tree<'t>) -> Option<T>,
	) -> Option<T> {
		syntax::with_file(file, read)
	}

	/// The selection at `at` that found no attribute `missing`, and which of
	/// its names that is.
	fn lacking<'t>(
		&self,
		file: &File,
		tree: &'t Tree<'t>,
		at: &Range<u32>,
		missing: &str,
		frame: Option<usize>,
	) -> Option<(ast::Select<'t>, usize)> {
		let expr = syntax::expression_at(tree, at)?;
		let ast::Expr::Select(select) = expr else {
			return None;
		};
		if range(expr.any()) != *at {
			return None;
		}
		let names = self.path(file, select.attrpath()?, frame)?;
		let mut named = (0..names.len()).filter(|index| names[*index] == missing);
		let first = named.next()?;
		if named.next().is_none() {
			return Some((select, first));
		}
		// The name is there several times.
		let base = self.evaluate(file, select.expr()?, frame, 0)?;
		let index = (0..names.len())
			.find(|&index| matches!(self.descend(base.clone(), &names[..=index]), Some(None)))?;
		(names[index] == missing).then_some((select, index))
	}

	/// The names of an attribute path, computed ones as they were in `frame`.
	fn path(
		&self,
		file: &File,
		path: ast::Attrpath<'_>,
		frame: Option<usize>,
	) -> Option<Vec<String>> {
		path.attrs()
			.map(|attr| {
				static_name(attr).or_else(|| {
					let expr = match attr {
						ast::Attr::Dynamic(attr) => attr.expr()?,
						ast::Attr::Str(string) => match string.parts().collect::<Vec<_>>()[..] {
							[ast::InterpolPart::Interpolation(part)] => part.expr()?,
							_ => return None,
						},
						ast::Attr::Ident(_) => return None,
					};
					match ready(&self.evaluate(file, expr, frame, 0)?.value)? {
						Value::String(name) => name.as_str().ok().map(str::to_owned),
						_ => None,
					}
				})
			})
			.collect()
	}

	/// The value `expr` had in `frame`, if it only names one that was read.
	fn evaluate(
		&self,
		file: &File,
		expr: ast::Expr<'_>,
		frame: Option<usize>,
		depth: usize,
	) -> Option<Found> {
		if depth > MAX_DEPTH {
			return None;
		}
		match expr {
			ast::Expr::Paren(paren) => self.evaluate(file, paren.expr()?, frame, depth + 1),
			ast::Expr::With(with) => self.evaluate(file, with.body()?, frame, depth + 1),
			ast::Expr::Assert(assert) => self.evaluate(file, assert.body()?, frame, depth + 1),
			ast::Expr::Ident(name) => {
				self.environment()
					.name(frame?, span_of(file, &range(name.any())), name.text())
			}
			ast::Expr::Select(select) => match self.select(file, select, frame, depth)? {
				Some(found) => Some(found),
				None => self.evaluate(file, select.default_expr()?, frame, depth + 1),
			},
			_ => None,
		}
	}

	/// What `select` found in `frame`: `Some(None)` if the attribute was
	/// missing, or something on the way to it was not a set.
	fn select(
		&self,
		file: &File,
		select: ast::Select<'_>,
		frame: Option<usize>,
		depth: usize,
	) -> Option<Option<Found>> {
		let path = self.path(file, select.attrpath()?, frame)?;
		let base = self.evaluate(file, select.expr()?, frame, depth + 1)?;
		self.descend(base, &path)
	}

	/// The attribute at `path` of `found`, as for [`select`](Self::select).
	fn descend(&self, mut found: Found, path: &[String]) -> Option<Option<Found>> {
		for name in path {
			let Value::Attrs(set) = ready(&found.value)? else {
				return Some(None);
			};
			let Some(value) = set.select(name.as_str()) else {
				return Some(None);
			};
			found = Found {
				value: value.clone(),
				position: set.get_attr_pos(name.as_str()),
			};
		}
		Some(Some(found))
	}

	/// Follow the name `path[0]`, used at `node`, to its binding.
	fn lookup(
		&self,
		file: &File,
		node: ast::AnyNode<'_>,
		path: Vec<String>,
		frame: Option<usize>,
		depth: usize,
	) -> Next {
		let name = path[0].clone();
		let mut namespaces = vec![];
		let mut inner = Some(0);
		let mut child = node;
		while let Some(parent) = child.parent() {
			let found = if let Some(scope) = parent.cast::<ast::LetIn>() {
				entry(scope, &path)
			} else if let Some(scope) = parent.cast::<ast::AttrSet>()
				&& scope.rec_token().is_some()
			{
				entry(scope, &path)
			} else {
				Lookup::Missing
			};
			// `inherit name;` reads the name from outside of its set, and so
			// does a name written in it.
			let own = child
				.cast::<ast::Inherit>()
				.is_some_and(|inherit| inherit.from().is_none());
			match found {
				_ if own => {}
				Lookup::Found(target) => return Next::Follow(target),
				Lookup::Computed => {
					return Next::Unknown(format!("the set binding `{name}` has computed names"));
				}
				Lookup::Several => {
					return Next::Unknown(format!("`{name}` is set by several bindings together"));
				}
				// The name can be bound here, to a set without the rest.
				Lookup::Missing if path.len() > 1 => {
					let alone = std::slice::from_ref(&name);
					let bound = if let Some(scope) = parent.cast::<ast::LetIn>() {
						!matches!(entry(scope, alone), Lookup::Missing)
					} else if let Some(scope) = parent.cast::<ast::AttrSet>()
						&& scope.rec_token().is_some()
					{
						!matches!(entry(scope, alone), Lookup::Missing)
					} else {
						false
					};
					if bound {
						return Next::Contradiction;
					}
				}
				Lookup::Outside | Lookup::Missing => {}
			}
			if let Some(lambda) = parent.cast::<ast::Lambda>() {
				let mut default = None;
				let mut attribute = false;
				let selected = match lambda.param() {
					Some(ast::Param::IdentParam(param)) => {
						(param.text() == name).then(|| path[1..].to_vec())
					}
					Some(ast::Param::Pattern(pattern)) => {
						let whole = pattern
							.pat_bind()
							.and_then(|bind| bind.ident())
							.is_some_and(|ident| ident.text() == name);
						if whole {
							Some(path[1..].to_vec())
						} else {
							let entry = pattern.pat_entries().find(|entry| {
								entry.ident().is_some_and(|ident| ident.text() == name)
							});
							default = entry
								.as_ref()
								.and_then(|entry| entry.default())
								.map(|default| range(default.any()));
							attribute = true;
							entry.map(|_| path.clone())
						}
					}
					None => None,
				};
				if let Some(path) = selected {
					return match inner {
						Some(inner) => Next::Parameter {
							name,
							used: range(node),
							lambda: range(parent),
							inner,
							path,
							attribute,
							default,
						},
						// The functions passed so far are not further
						// parameters of this one, but values it computes.
						None => Next::Parameter {
							name,
							used: range(node),
							lambda: range(parent),
							inner: 0,
							path,
							attribute,
							default,
						},
					};
				}
				inner = inner.map(|inner| inner + 1);
			} else if inner != Some(0) && parent.cast::<ast::Paren>().is_none() {
				inner = None;
			}
			if let Some(scope) = parent.cast::<ast::With>()
				&& scope.body().is_some_and(|body| body.id() == child.id())
				&& let Some(namespace) = scope.namespace()
			{
				namespaces.push(namespace);
			}
			child = parent;
		}
		let used = span_of(file, &range(node));
		let is_builtin = matches!(name.as_str(), "null" | "true" | "false" | "builtins")
			|| crate::compiler::global_builtin_names().contains(&name.as_str())
			|| frame.is_some_and(|frame| self.environment().is_builtin(frame, used));
		if is_builtin {
			return if path.len() > 1 {
				Next::Unknown(format!("`{name}` is a builtin"))
			} else {
				Next::Written
			};
		}
		// The names of a `with` are looked up innermost first.
		let known = frame.and_then(|frame| self.environment().namespace(frame, used, &name));
		if let Some((outwards, _, set)) = &known
			&& let Some(namespace) = namespaces.get(*outwards)
		{
			let mut expr = *namespace;
			while let ast::Expr::Paren(paren) = expr
				&& let Some(inner) = paren.expr()
			{
				expr = inner;
			}
			let at = span_of(file, &range(expr.any()));
			self.namespaces.borrow_mut().push((at, set.clone()));
			return Next::Follow((range(namespace.any()), path));
		}
		if known.is_none() {
			for namespace in &namespaces {
				let at = range(namespace.any());
				match self.has(file, node.tree(), at.clone(), &path[..1], frame, depth + 1) {
					Some(true) => return Next::Follow((at, path)),
					Some(false) => {}
					None => break,
				}
			}
		}
		Next::Unknown(if namespaces.is_empty() {
			format!("`{name}` is not bound in the file")
		} else {
			format!("`{name}` comes from a `with`")
		})
	}

	/// One hop from the expression at `at` towards where its value is
	/// written.
	fn step(
		&self,
		file: &File,
		tree: &Tree<'_>,
		(at, path): Target,
		frame: Option<usize>,
		depth: usize,
	) -> Option<Next> {
		self.budget.set(self.budget.get().checked_sub(1)?);
		if depth > MAX_DEPTH {
			return None;
		}
		let expr = syntax::expression_at(tree, &at)?;
		let node = expr.any();
		let inside = |expr: Option<ast::Expr<'_>>, path: Vec<String>| {
			expr.map(|expr| Next::Follow((range(expr.any()), path)))
		};
		let computed = || {
			Next::Unknown(format!(
				"it is computed by `{}`",
				super::files::shorten(expr.text())
			))
		};
		let taken = |next: Lookup, node: ast::AnyNode<'_>, path: Vec<String>| match next {
			Lookup::Found(target) => Next::Follow(target),
			Lookup::Outside => self.lookup(file, node, path, frame, depth),
			// The attribute of this set is as far as it goes.
			Lookup::Several => Next::Written,
			Lookup::Missing => Next::Contradiction,
			Lookup::Computed => Next::Unknown("the set has computed names".into()),
		};
		Some(match expr {
			// A binding whose path is longer than the one asked for.
			_ if range(node) != at => Next::Written,
			ast::Expr::Paren(paren) => inside(paren.expr(), path)?,
			ast::Expr::Ident(ident) => {
				let mut full = vec![ident.text().to_owned()];
				full.extend(path);
				self.lookup(file, node, full, frame, depth)
			}
			ast::Expr::Select(select) => {
				let Some(mut full) = self.path(file, select.attrpath()?, frame) else {
					return Some(Next::Unknown("the attribute name is computed".into()));
				};
				if let Some(default) = select.default_expr() {
					let has = match self.select(file, select, frame, depth) {
						Some(found) => Some(found.is_some()),
						None => {
							let base = range(select.expr()?.any());
							self.has(file, tree, base, &full, frame, depth + 1)
						}
					};
					match has {
						Some(true) => {}
						Some(false) => {
							return Some(Next::Default((range(default.any()), path)));
						}
						None => {
							return Some(Next::Unknown(format!(
								"it is the default `{}` if the attribute is missing, which is not known",
								super::files::shorten(default.text())
							)));
						}
					}
				}
				full.extend(path);
				inside(select.expr(), full)?
			}
			ast::Expr::LetIn(scope) => inside(scope.body(), path)?,
			ast::Expr::With(scope) => inside(scope.body(), path)?,
			ast::Expr::Assert(scope) => inside(scope.body(), path)?,
			ast::Expr::IfElse(branch) => {
				let condition = branch.condition()?;
				let known = match self
					.evaluate(file, condition, frame, depth)
					.and_then(|found| ready(&found.value))
				{
					Some(Value::Bool(known)) => Some(known),
					_ => self.condition(file, tree, range(condition.any()), frame, depth + 1),
				};
				match known {
					Some(true) => inside(branch.body(), path)?,
					Some(false) => inside(branch.else_body(), path)?,
					None => computed(),
				}
			}
			_ if path.is_empty() && syntax::literal(expr).is_some() => Next::Written,
			ast::Expr::AttrSet(set) => {
				let found = entry(set, &path);
				// The names of a recursive set are its own.
				taken(found, node, path)
			}
			ast::Expr::BinOp(update)
				if update.operator() == Some(BinOpKind::Update) && !path.is_empty() =>
			{
				let right = update.rhs()?;
				let known = self
					.evaluate(file, right, frame, depth)
					.and_then(|found| self.descend(found, &path[..1]))
					.map(|found| found.is_some());
				let at = range(right.any());
				match known
					.or_else(|| self.has(file, tree, at, &path[..1], frame, depth + 1))
				{
					Some(true) => inside(Some(right), path)?,
					Some(false) => inside(update.lhs(), path)?,
					None => Next::Unknown(
						"it is an attribute of the result of an update, and which side it is from is not known"
							.into(),
					),
				}
			}
			ast::Expr::Apply(apply) => {
				let imported = match (apply.lambda()?, apply.argument()?) {
					(ast::Expr::Ident(function), ast::Expr::PathRel(path))
						if function.text() == "import" =>
					{
						resolve_import(file.name(), path.text(), &|name| self.loaded(name))
					}
					_ => None,
				};
				match imported {
					Some(file) => Next::Import { file, path },
					None => computed(),
				}
			}
			// An attribute of something that is no set.
			_ if syntax::literal(expr).is_some() => Next::Contradiction,
			_ => computed(),
		})
	}

	/// What the condition at `at` is, if names alone lead to where it is
	/// written.
	fn condition(
		&self,
		file: &File,
		tree: &Tree<'_>,
		at: Range<u32>,
		frame: Option<usize>,
		depth: usize,
	) -> Option<bool> {
		let mut target: Target = (at, vec![]);
		for _ in 0..MAX_HOPS {
			let expr = syntax::expression_at(tree, &target.0)?;
			if target.1.is_empty()
				&& range(expr.any()) == target.0
				&& let Some(Literal::Bool(known)) = written_value(expr)
			{
				return Some(known);
			}
			match self.step(file, tree, target, frame, depth)? {
				Next::Follow(next) | Next::Default(next) => target = next,
				_ => return None,
			}
		}
		None
	}

	/// Whether the value at `at` has the attribute at `names`, if the source
	/// tells. A value that is no set has none.
	fn has(
		&self,
		file: &File,
		tree: &Tree<'_>,
		at: Range<u32>,
		names: &[String],
		frame: Option<usize>,
		depth: usize,
	) -> Option<bool> {
		if depth > MAX_DEPTH {
			return None;
		}
		if names.is_empty() {
			return Some(true);
		}
		let mut target: Target = (at, vec![]);
		for _ in 0..MAX_HOPS {
			let expr = syntax::expression_at(tree, &target.0)?;
			if range(expr.any()) != target.0 {
				return None;
			}
			if target.1.is_empty() {
				match expr {
					ast::Expr::AttrSet(set) => {
						return match entry(set, names) {
							Lookup::Found((_, rest)) if rest.is_empty() => Some(true),
							Lookup::Found((value, rest)) => {
								self.has(file, tree, value, &rest, frame, depth + 1)
							}
							Lookup::Several => Some(true),
							Lookup::Outside if names.len() == 1 => Some(true),
							Lookup::Outside | Lookup::Computed => None,
							Lookup::Missing => Some(false),
						};
					}
					ast::Expr::BinOp(update) if update.operator() == Some(BinOpKind::Update) => {
						let right = range(update.rhs()?.any());
						let side = if self.has(
							file,
							tree,
							right.clone(),
							&names[..1],
							frame,
							depth + 1,
						)? {
							right
						} else {
							range(update.lhs()?.any())
						};
						return self.has(file, tree, side, names, frame, depth + 1);
					}
					_ => {}
				}
			}
			match self.step(file, tree, target.clone(), frame, depth + 1)? {
				Next::Follow(next) | Next::Default(next) => target = next,
				// A literal that is no set.
				Next::Written if target.1.is_empty() => {
					return syntax::literal(expr).map(|_| false);
				}
				_ => return None,
			}
		}
		None
	}

	/// Where names and imports alone lead from `point`: to an expression that
	/// is a value of its own.
	fn arrive(&self, mut point: Point) -> Option<Point> {
		for _ in 0..MAX_HOPS {
			let next = self.with_tree(&point.file, |tree| {
				let target = (point.at.clone(), point.path.clone());
				self.step(&point.file, tree, target, point.frame, 0)
			})?;
			match next {
				Next::Follow((at, path)) | Next::Default((at, path)) => {
					(point.at, point.path) = (at, path);
				}
				Next::Import { file, path } => point = self.imported(&file, path)?,
				Next::Written if point.path.is_empty() => return Some(point),
				_ => return None,
			}
		}
		None
	}

	/// The value of the loaded file `name`.
	fn imported(&self, name: &str, path: Vec<String>) -> Option<Point> {
		let mut loaded = self.files().loaded.iter().rev();
		let file = loaded.find(|file| file.name() == name)?.clone();
		let at = self.with_tree(&file, |tree| Some(range(tree.expr().any())))?;
		Some(Point {
			file,
			at,
			path,
			frame: None,
		})
	}

	/// The argument that `apply` gives to `function`, and whether the source
	/// proves that it is applied to it. `None` if it applies another one.
	fn applied<'t>(
		&self,
		file: &Arc<File>,
		apply: ast::Expr<'t>,
		frame: Option<usize>,
		function: &Function<'_>,
	) -> Option<(ast::Expr<'t>, bool)> {
		let mut expr = apply;
		for _ in 0..function.inner {
			let ast::Expr::Apply(apply) = expr else {
				return None;
			};
			expr = unwrap_parens(apply.lambda()?)?;
		}
		let ast::Expr::Apply(apply) = expr else {
			return None;
		};
		let argument = apply.argument()?;
		// The arguments before this one go to the functions around it.
		let mut called = apply.lambda()?;
		let mut lambda = function.lambda.clone();
		let mut known = self.is_function(file, called, frame, function.file, &lambda);
		while known.is_none()
			&& let Some(ast::Expr::Apply(before)) = unwrap_parens(called)
			&& let Some(around) = self.returned_by(function.file, &lambda)
		{
			(called, lambda) = (before.lambda()?, around);
			// Another function can still return this one.
			known = self
				.is_function(file, called, frame, function.file, &lambda)
				.filter(|known| *known);
		}
		match known {
			Some(true) => Some((argument, true)),
			Some(false) => None,
			None => frame.is_some().then_some((argument, false)),
		}
	}

	/// Whether the value of `expr` is the function at `lambda` in `of`. A set
	/// that can be called is not. `None` if that is not known.
	fn is_function(
		&self,
		file: &Arc<File>,
		expr: ast::Expr<'_>,
		frame: Option<usize>,
		of: &File,
		lambda: &Range<u32>,
	) -> Option<bool> {
		let found = self.evaluate(file, expr, frame, 0);
		match found.and_then(|found| ready(&found.value)) {
			Some(Value::Closure(closure)) => {
				let source = &self.files().source;
				let span = closure.lambda.span.map(|span| source.original_span(span));
				Some(span.is_some_and(|span| span.low() == span_of(of, lambda).low()))
			}
			Some(_) => Some(false),
			None => {
				let written = self.arrive(Point {
					file: file.clone(),
					at: range(expr.any()),
					path: vec![],
					frame,
				})?;
				Some(written.file.span == of.span && written.at.start == lambda.start)
			}
		}
	}

	/// Whether `argument` can have the value `given`.
	fn can_be(
		&self,
		file: &Arc<File>,
		argument: ast::Expr<'_>,
		frame: Option<usize>,
		given: &Value,
	) -> bool {
		let other = self
			.evaluate(file, argument, frame, 0)
			.is_some_and(|found| likeness(&found.value, given) == Likeness::Different);
		let contradicts = written_value(argument)
			.is_some_and(|literal| ready(given).is_some_and(|given| !literal.can_be(&given)));
		!other && !contradicts
	}

	/// The function whose body the one at `lambda` is.
	fn returned_by(&self, file: &File, lambda: &Range<u32>) -> Option<Range<u32>> {
		self.with_tree(file, |tree| {
			let mut node = syntax::expression_at(tree, lambda)?.any().parent()?;
			while node.cast::<ast::Paren>().is_some() {
				node = node.parent()?;
			}
			node.cast::<ast::Lambda>().map(|_| range(node))
		})
	}

	/// Where the function starts that `inner` more parameters follow.
	fn running(&self, file: &File, lambda: &Range<u32>, inner: usize) -> Option<Span> {
		self.with_tree(file, |tree| {
			let mut expr = syntax::expression_at(tree, lambda)?;
			for _ in 0..inner {
				let ast::Expr::Lambda(lambda) = expr else {
					return None;
				};
				expr = unwrap_parens(lambda.body()?)?;
			}
			Some(span_of(file, &range(expr.any())))
		})
	}

	/// The call of the function at `ran` that the name at `used`, in the code
	/// of `frame`, is a parameter of, and whether that is certain. Another
	/// call can have passed an equal value otherwise.
	fn activation(&self, frame: Option<usize>, ran: Span, used: Span) -> Option<(usize, bool)> {
		let environment = self.environment();
		let runs = |frame: usize| {
			environment.frames[frame]
				.call
				.is_some_and(|call| call.function.low() == ran.low())
		};
		let mut current = frame?;
		let mut possible = None;
		loop {
			if runs(current) {
				return Some((current, true));
			}
			let owner = environment.owner(current);
			if let Some(owner) = owner.filter(|owner| runs(*owner)) {
				return Some((owner, true));
			}
			let namespaces = self.namespaces.borrow();
			let set = namespaces.iter().rev().find(|(at, _)| *at == used);
			for call in (0..=current).rev().filter(|call| runs(*call)) {
				let likeness = environment
					.compare(current, call, used)
					.or_else(|| environment.compare_with(&set?.1, call, used));
				match likeness {
					Some(Likeness::Same) => return Some((call, true)),
					Some(Likeness::Equal) => {
						possible.get_or_insert(call);
					}
					_ => {}
				}
			}
			match owner {
				Some(owner) if owner < current => current = owner,
				_ => break,
			}
		}
		possible.map(|call| (call, false))
	}

	/// What the call of the function at `lambda` was given for its parameter
	/// `name`, used at `used`, and whether that call is certain.
	fn passed(
		&self,
		point: &Point,
		name: &str,
		used: &Range<u32>,
		lambda: &Range<u32>,
		inner: usize,
		attribute: bool,
	) -> (Passed, bool) {
		let environment = self.environment();
		let unknown = |reason: String| (Passed::Unknown(reason), true);
		let Some(ran) = self.running(&point.file, lambda, inner) else {
			return unknown(format!("`{name}` is an argument"));
		};
		let used = span_of(&point.file, used);
		let Some((call, certain)) = self.activation(point.frame, ran, used) else {
			let recorded = environment.frames.iter().any(|frame| {
				frame
					.call
					.is_some_and(|call| call.function.low() == ran.low())
			});
			return unknown(if recorded {
				format!("`{name}` is an argument, and which call passed it is not known")
			} else {
				format!(
					"`{name}` is an argument, and the call that passed it is not part of the failure"
				)
			});
		};
		if attribute
			&& inner == 0
			&& environment
				.argument(call)
				.is_some_and(|set| set.select(name).is_none())
		{
			return (Passed::Default(call), certain);
		}
		let made = environment.frames[call].call.expect("a call was found");
		let Some(site) = made.site else {
			return unknown(format!(
				"`{name}` is an argument that no call in the source passed directly, as when a builtin such as `map` calls the function"
			));
		};
		let lost = || {
			unknown(format!(
				"`{name}` is an argument, and what its call passed is not known"
			))
		};
		let source = &self.files().source;
		let site = source.original_span(site);
		let file = source.get_file(site);
		let at = (site.low() - file.span.low()) as u32..(site.high() - file.span.low()) as u32;
		let given = (inner == 0).then(|| environment.parameter(call)).flatten();
		let argument = self.with_tree(&file, |tree| {
			let function = Function {
				file: &point.file,
				lambda,
				inner,
			};
			let applied = |apply| {
				self.applied(&file, apply, made.caller, &function)
					.filter(|(argument, _)| {
						given
							.as_ref()
							.is_none_or(|given| self.can_be(&file, *argument, made.caller, given))
					})
			};
			let mut possible = vec![];
			for apply in applications(syntax::expression_at(tree, &at)?) {
				match applied(apply) {
					Some((argument, true)) => return Some(range(argument.any())),
					Some((argument, false)) => possible.push(range(argument.any())),
					None => {}
				}
			}
			// The call was made there, by what is not known to be another
			// function.
			match possible.as_slice() {
				[only] if inner == 0 => Some(only.clone()),
				_ => None,
			}
		});
		let Some(at) = argument else {
			return lost();
		};
		let argument = Point {
			file,
			at,
			path: vec![],
			frame: made.caller,
		};
		(Passed::Argument(argument), certain)
	}

	/// The option that `rest` below the `config` bound by the function at
	/// `lambda` is.
	fn option_path(&self, point: &Point, lambda: &Range<u32>, rest: &[String]) -> Vec<String> {
		let known = self.situation.option.as_deref();
		let (file, at) = &self.failed;
		let prefix = known.and_then(|option| {
			if file.span != point.file.span {
				return None;
			}
			let mut binding = self.with_tree(file, |tree| syntax::path_within(tree, lambda, at))?;
			if binding.first().is_some_and(|name| name == "config") {
				binding.remove(0);
			}
			let mut prefixes = (0..option.len()).filter(|&length| {
				let below = &option[length..];
				!binding.is_empty() && (below.starts_with(&binding) || binding.starts_with(below))
			});
			let length = prefixes.next()?;
			prefixes.next().is_none().then(|| option[..length].to_vec())
		});
		let mut path = prefix
			.or_else(|| {
				self.with_tree(&point.file, |tree| modules::function_prefix(tree, lambda))
					.filter(|prefix| known.is_none_or(|option| option.starts_with(prefix)))
			})
			.unwrap_or_default();
		path.extend_from_slice(rest);
		path
	}

	/// Look for the definitions of the option at `path` in the user's files,
	/// or its declaration if nothing defines it.
	fn option(&self, path: &[String], value: Option<&Value>, operand: &mut Operand) {
		let mut other = false;
		for file in &self.files().loaded {
			if self.files().origin(file.name()) != Origin::User {
				continue;
			}
			for definition in modules::definitions(file, path).found {
				let differs = value.is_some_and(|value| {
					definition
						.value
						.as_ref()
						.is_some_and(|literal| !literal.can_define(value))
				});
				if differs {
					other = true;
					continue;
				}
				operand
					.definitions
					.extend(self.files().locate(span_of(file, &definition.range)));
			}
		}
		if !operand.definitions.is_empty() {
			return;
		}
		let name = failure::binding_name(path);
		if other {
			operand.unknown = Some(format!(
				"the definitions of the option `{name}` that were found by its name give another value"
			));
			return;
		}
		for user in [true, false] {
			for file in &self.files().loaded {
				let origin = self.files().origin(file.name());
				if (origin == Origin::User) != user || origin == Origin::Framework {
					continue;
				}
				for at in modules::declarations(file.source(), path) {
					operand
						.definitions
						.extend(self.files().locate(span_of(file, &at)));
				}
			}
			if !operand.definitions.is_empty() {
				return;
			}
		}
		operand.unknown = Some(format!(
			"no definition or declaration of the option `{name}` was found by its name"
		));
	}

	/// Whether the values of the module system are what `found` is from.
	fn is_from_modules(&self, found: Option<&Found>) -> bool {
		match found.and_then(|found| found.position) {
			Some(position) => {
				let source = &self.files().source;
				let file = source.get_file(source.original_span(position));
				self.files().origin(file.name()) == Origin::Framework
			}
			None => self.situation.option.is_some(),
		}
	}

	/// Follow the value at `point`, noting in `operand` what it came through.
	/// Returns where it was written, if that was reached, and whether each
	/// step was certain.
	fn follow(
		&self,
		mut point: Point,
		actual: Option<&Found>,
		operand: &mut Operand,
	) -> (Option<Point>, bool) {
		let mut visited: Vec<(Span, Vec<String>, Option<usize>)> = vec![];
		let mut certain = true;
		for _ in 0..MAX_HOPS {
			let span = span_of(&point.file, &point.at);
			let here = (span, point.path.clone(), point.frame);
			if self.until.is_some() && !visited.is_empty() {
				let mut passed = self.passed.borrow_mut();
				if self.until == Some(span) && self.is_value(&point) {
					passed.arrived = true;
					passed.name = point.path.first().cloned();
					return (Some(point), certain);
				}
				if point.path.is_empty() {
					passed.through.push(span);
				}
			}
			if visited.contains(&here) {
				// Names that only stand for each other.
				return (None, certain);
			}
			visited.push(here);
			// Which branch of an `if` it is, or that it is a default, is worth
			// telling.
			let mut chosen = self
				.with_tree(&point.file, |tree| {
					syntax::expression_at(tree, &point.at)
						.filter(|expr| range(expr.any()) == point.at)
						.and_then(unwrap_parens)
						.map(|expr| matches!(expr, ast::Expr::IfElse(_)))
				})
				.unwrap_or(false);
			let next = self.with_tree(&point.file, |tree| {
				let target = (point.at.clone(), point.path.clone());
				self.step(&point.file, tree, target, point.frame, 0)
			});
			match next {
				None => {
					return (
						stop(operand, "it leads through too much code".into()),
						certain,
					);
				}
				Some(Next::Written) => return (Some(point), certain),
				Some(Next::Unknown(reason)) => match self.only_branch(&point, actual) {
					Some(at) => point.at = at,
					None => {
						operand.call = point
							.path
							.is_empty()
							.then(|| (span_of(&point.file, &point.at), point.frame));
						return (stop(operand, reason), certain);
					}
				},
				Some(Next::Contradiction) => {
					operand.through.clear();
					return (
						stop(
							operand,
							"it is not the value its name leads to in the source".into(),
						),
						certain,
					);
				}
				Some(Next::Follow((at, path))) => (point.at, point.path) = (at, path),
				Some(Next::Default((at, path))) => {
					(point.at, point.path) = (at, path);
					chosen = true;
				}
				Some(Next::Import { file, path }) => match self.imported(&file, path) {
					Some(next) => point = next,
					None => return (stop(operand, format!("it is in `{file}`")), certain),
				},
				Some(Next::Parameter {
					name,
					used,
					lambda,
					inner,
					path,
					attribute,
					default,
				}) => {
					let (passed, sure) =
						self.passed(&point, &name, &used, &lambda, inner, attribute);
					certain &= sure;
					let outside =
						|file: &File| self.files().origin(file.name()) == Origin::Framework;
					let is_config = attribute
						&& name == "config"
						&& path.len() > 1
						&& !matches!(&passed, Passed::Argument(argument) if !outside(&argument.file))
						&& self.is_from_modules(actual);
					if is_config {
						let option = self.option_path(&point, &lambda, &path[1..]);
						let value = actual.and_then(|found| ready(&found.value));
						self.option(&option, value.as_ref(), operand);
						return (None, certain);
					}
					match passed {
						Passed::Argument(argument) if outside(&argument.file) => {
							let by = self.files().locate(span_of(&argument.file, &argument.at));
							return (
								stop(
									operand,
									match by {
										Some(by) => format!(
											"`{name}` is an argument that {}:{} passed",
											super::files::file_name(&by.file),
											by.line
										),
										None => format!("`{name}` is an argument"),
									},
								),
								certain,
							);
						}
						Passed::Argument(argument) => {
							// Without the values of the call, the source has to
							// tell whether the default was used.
							let known = !attribute
								|| default.is_none()
								|| self
									.activation(
										point.frame,
										span_of(&point.file, &lambda),
										span_of(&point.file, &used),
									)
									.is_some_and(|(call, _)| {
										self.environment().argument(call).is_some()
									});
							let given = known.then_some(true).or_else(|| {
								self.with_tree(&argument.file, |tree| {
									let at = argument.at.clone();
									let frame = argument.frame;
									self.has(&argument.file, tree, at, &path[..1], frame, 0)
								})
							});
							match (given, default) {
								(Some(true), _) | (_, None) => point = Point { path, ..argument },
								(Some(false), Some(default)) => {
									(point.at, point.path) = (default, path[1..].to_vec());
								}
								(None, Some(default)) => {
									return (
										stop(
											operand,
											format!(
												"`{name}` is the argument's attribute if it has one, and otherwise {}",
												self.default_text(&point.file, &default)
											),
										),
										certain,
									);
								}
							}
						}
						Passed::Default(call) => {
							let Some(default) = default else {
								return (
									stop(operand, format!("`{name}` is an argument")),
									certain,
								);
							};
							(point.at, point.path) = (default, path[1..].to_vec());
							point.frame = Some(call);
						}
						Passed::Unknown(reason) => {
							return (
								stop(
									operand,
									match default {
										Some(default) => format!(
											"{reason}; if the argument does not have it, it is {}",
											self.default_text(&point.file, &default)
										),
										None => reason,
									},
								),
								certain,
							);
						}
					}
				}
			}
			// Selections and parentheses move within the same expression.
			let here = span_of(&point.file, &point.at);
			let within = span.low() <= here.low() && here.high() <= span.high();
			if within && operand.through.is_empty() && !chosen {
				continue;
			}
			if let Some(mut location) = self.files().locate(here) {
				// A set the value is an attribute of is not the value.
				location.attribute =
					(!point.path.is_empty()).then(|| failure::binding_name(&point.path));
				if operand.through.last() != Some(&location) {
					operand.through.push(location);
				}
			}
		}
		operand.unknown = Some("it leads through too many names".into());
		(None, certain)
	}

	/// The branch of the `if` at `point` that gave the value, if the other one
	/// writes down a value that it is not.
	fn only_branch(&self, point: &Point, actual: Option<&Found>) -> Option<Range<u32>> {
		let value = ready(&actual?.value).filter(|_| point.path.is_empty())?;
		self.with_tree(&point.file, |tree| {
			let expr = syntax::expression_at(tree, &point.at).and_then(unwrap_parens)?;
			let ast::Expr::IfElse(branch) = expr else {
				return None;
			};
			let possible = |side: ast::Expr<'_>| {
				written_value(side).is_none_or(|literal| literal.can_be(&value))
			};
			let (body, other) = (branch.body()?, branch.else_body()?);
			match (possible(body), possible(other)) {
				(true, false) => Some(range(body.any())),
				(false, true) => Some(range(other.any())),
				_ => None,
			}
		})
	}

	/// The way from `point` to where it ends by the attribute that is selected
	/// there, for a set that the source does not lead to.
	fn by_attribute(&self, point: Point) -> Option<(Vec<Span>, Option<String>)> {
		let to = self.until?;
		let source = &self.files().source;
		let position = self.with_tree(&point.file, |tree| {
			let expr = syntax::expression_at(tree, &point.at)?;
			let expr = unwrap_parens(expr)?;
			let found = self.evaluate(&point.file, expr, point.frame, 0)?;
			self.descend(found, &point.path)??.position
		})?;
		let position = source.original_span(position);
		let file = source.get_file(position);
		let at =
			(position.low() - file.span.low()) as u32..(position.high() - file.span.low()) as u32;
		let value = self.with_tree(&file, |tree| {
			let is_name = |binding: &ast::AttrpathValue<'_>| {
				let last = binding.attrpath().and_then(|path| path.attrs().last());
				last.is_some_and(|last| range(last.any()) == at)
			};
			match syntax::binding_around(tree, &at).filter(is_name) {
				Some(binding) => Some(range(binding.value()?.any())),
				// `inherit name;` is followed from the name itself.
				None => {
					let inherit = syntax::expression_at(tree, &at)?.any().parent()?;
					let inherit = inherit.cast::<ast::Inherit>()?;
					inherit.from().is_none().then(|| at.clone())
				}
			}
		})?;
		let start = span_of(&file, &value);
		if start == to {
			return Some((vec![], None));
		}
		self.budget.set(MAX_STEPS);
		self.passed.take();
		let point = Point {
			file,
			at: value,
			path: vec![],
			frame: None,
		};
		let (_, certain) = self.follow(point, None, &mut Operand::default());
		let mut way = self.passed.take();
		way.through.insert(0, start);
		(way.arrived && certain).then_some((way.through, way.name))
	}

	/// Whether the value of the expression at `point` is what is followed: an
	/// `inherit` computes that of a name from the set it is inherited from.
	fn is_value(&self, point: &Point) -> bool {
		match point.path.as_slice() {
			[] => true,
			[name] => self
				.with_tree(&point.file, |tree| {
					let expr = syntax::expression_at(tree, &point.at)?;
					match syntax::place_of(expr.any()) {
						syntax::Place::Inherited(names) => Some(names.contains(name)),
						_ => None,
					}
				})
				.unwrap_or(false),
			_ => false,
		}
	}

	fn default_text(&self, file: &File, default: &Range<u32>) -> String {
		self.files().locate(span_of(file, default)).map_or_else(
			|| "its default".into(),
			|default| {
				format!(
					"the default `{}` at {}:{}:{}",
					default.expression,
					super::files::file_name(&default.file),
					default.line,
					default.column
				)
			},
		)
	}

	/// The binding of the attribute at `position`, unless it cannot have
	/// given `value`.
	fn set_at(&self, position: Span, value: Option<&Value>) -> Option<Location> {
		let source = &self.files().source;
		let position = source.original_span(position);
		let file = source.get_file(position);
		let at =
			(position.low() - file.span.low()) as u32..(position.high() - file.span.low()) as u32;
		let (binding, literal) = self
			.with_tree(&file, |tree| {
				let binding = syntax::binding_around(tree, &at)?;
				// The name can be that of a set, not of the whole path.
				let literal = binding
					.value()
					.filter(|_| {
						binding
							.attrpath()
							.and_then(|path| path.attrs().last())
							.is_some_and(|last| range(last.any()) == at)
					})
					.and_then(written_value);
				Some((range(binding.any()), literal))
			})
			.unwrap_or((at, None));
		if let (Some(literal), Some(value)) = (literal, value)
			&& !literal.can_be(value)
		{
			return None;
		}
		self.files().locate(span_of(&file, &binding))
	}

	/// The value of the expression at `at` in the code that failed, if it was
	/// computed.
	fn computed<'t>(
		&self,
		file: &Arc<codemap::File>,
		tree: &'t Tree<'t>,
		at: &Range<u32>,
		frame: Option<usize>,
	) -> Option<Value> {
		let expr = syntax::expression_at(tree, at).filter(|expr| range(expr.any()) == *at)?;
		ready(&self.evaluate(file, expr, frame, 0)?.value)
	}

	/// Where the value of the attribute at `path` of the expression at `at`
	/// came from. `shown` is the source to name it by, `value` what the error
	/// says it was, and `missing` an attribute it did not have.
	fn trace(
		&self,
		file: &Arc<File>,
		frame: Option<usize>,
		wanted: &Wanted,
		value: Option<&Value>,
		missing: Option<&str>,
	) -> Option<Operand> {
		self.budget.set(MAX_STEPS);
		let expression = self
			.files()
			.locate(span_of(file, &wanted.shown))?
			.expression;
		let mut operand = Operand {
			expression,
			passed_to: None,
			through: vec![],
			definitions: vec![],
			set_at: None,
			set_at_attribute: false,
			unknown: None,
			call: None,
		};
		let actual = self
			.with_tree(file, |tree| {
				let expr = syntax::expression_at(tree, &wanted.at)
					.filter(|expr| range(expr.any()) == wanted.at)?;
				self.evaluate(file, expr, frame, 0)
			})
			.and_then(|found| self.descend(found, wanted.path.as_deref()?)?);
		let value = actual
			.as_ref()
			.and_then(|found| ready(&found.value))
			.or_else(|| value.cloned());
		let mut certain = true;
		if let Some(path) = &wanted.path {
			let start = Point {
				file: file.clone(),
				at: wanted.at.clone(),
				path: path.clone(),
				frame,
			};
			let known = actual.clone().or_else(|| {
				Some(Found {
					value: value.clone()?,
					position: None,
				})
			});
			let (end, sure) = self.follow(start, known.as_ref(), &mut operand);
			certain = sure;
			if !certain {
				operand.call = None;
			}
			if let Some(end) = end.filter(|end| end.path.is_empty())
				&& let Some(literal) = self.with_tree(&end.file, |tree| {
					syntax::expression_at(tree, &end.at)
						.filter(|expr| range(expr.any()) == end.at)
						.and_then(written_value)
				}) {
				let has_missing = matches!(
					(&literal, missing),
					(Literal::Set(names, _), Some(missing)) if names.iter().any(|name| name == missing)
				);
				// The value in the message can be what a set is coerced to.
				let coerced = actual.is_none()
					&& matches!(&literal, Literal::Set(names, all) if !all
					|| names.iter().any(|name| {
						matches!(name.as_str(), "outPath" | "__toString" | "__functor")
					}))
					&& !matches!(value, Some(Value::Attrs(_)));
				let differs = value.as_ref().is_some_and(|value| !literal.can_be(value));
				if has_missing || differs && !coerced {
					operand.through.clear();
					operand.unknown =
						Some("it is not the value its name leads to in the source".into());
				}
			}
			if !certain && operand.unknown.is_none() {
				operand.unknown = Some(
					"this is what the call that is still running passed; a call that has returned can have passed an equal value"
						.into(),
				);
			}
		} else {
			operand.unknown = Some("the attribute name is computed".into());
		}
		if operand.unknown.is_some() && operand.definitions.is_empty() {
			let position = actual.as_ref().and_then(|found| found.position);
			operand.set_at = position.and_then(|position| self.set_at(position, value.as_ref()));
			if operand.set_at.is_none()
				&& missing.is_some()
				&& let Some(Value::Attrs(set)) = &value
				// One attribute of a package set says nothing about it.
				&& set.len() <= MAX_NAMED_SET
			{
				operand.set_at = set.iter_sorted().find_map(|(name, value)| {
					self.set_at(set.get_attr_pos(name)?, ready(value).as_ref())
				});
				operand.set_at_attribute = operand.set_at.is_some();
			}
			if operand.set_at.is_some() {
				if !certain {
					operand.through.clear();
				}
				operand.unknown = None;
			}
		}
		let empty = operand.through.is_empty()
			&& operand.definitions.is_empty()
			&& operand.set_at.is_none()
			&& operand.unknown.is_none();
		// A literal or call written right here has nothing to add.
		(!empty).then_some(operand)
	}
}

/// Note why `operand` cannot be followed further.
fn stop(operand: &mut Operand, reason: String) -> Option<Point> {
	operand.unknown = Some(reason);
	None
}

/// The value that `expr` writes down, unless a name in it can be bound to
/// something else.
fn written_value(expr: ast::Expr<'_>) -> Option<Literal> {
	let expr = unwrap_parens(expr)?;
	if let ast::Expr::Ident(name) = expr
		&& !matches!(lookup_scope(name.any(), name.text()), Some(false))
	{
		return None;
	}
	syntax::literal(expr)
}

/// Whether a scope around `node` binds `name`.
fn lookup_scope(node: ast::AnyNode<'_>, name: &str) -> Option<bool> {
	let path = [name.to_owned()];
	let mut child = node;
	while let Some(parent) = child.parent() {
		let found = if let Some(scope) = parent.cast::<ast::LetIn>() {
			entry(scope, &path)
		} else if let Some(scope) = parent.cast::<ast::AttrSet>()
			&& scope.rec_token().is_some()
		{
			entry(scope, &path)
		} else {
			Lookup::Missing
		};
		if !matches!(found, Lookup::Missing) {
			return Some(true);
		}
		if let Some(lambda) = parent.cast::<ast::Lambda>() {
			let binds = match lambda.param()? {
				ast::Param::IdentParam(param) => param.text() == name,
				ast::Param::Pattern(pattern) => pattern.any().descendants().any(|node| {
					node.cast::<ast::Ident>()
						.is_some_and(|ident| ident.text() == name)
				}),
			};
			if binds {
				return Some(true);
			}
		}
		child = parent;
	}
	Some(false)
}

/// A value the failing expression used.
struct Wanted {
	/// The expression, or the one an attribute is selected from.
	at: Range<u32>,
	/// The attribute of it. `None` if its name is computed.
	path: Option<Vec<String>>,
	/// The source of all of it.
	shown: Range<u32>,
}

impl Wanted {
	fn whole(expr: ast::Expr<'_>) -> Self {
		let at = range(unwrap_parens(expr).unwrap_or(expr).any());
		Self {
			shown: at.clone(),
			at,
			path: Some(vec![]),
		}
	}
}

/// The parts of the failing expression whose values it used. `condition` is
/// set for one that is not a boolean.
fn parts(expr: ast::Expr<'_>, not_callable: bool, condition: bool) -> Vec<Wanted> {
	let exprs: Vec<ast::Expr<'_>> = match expr {
		ast::Expr::Paren(paren) => {
			return paren
				.expr()
				.map(|expr| parts(expr, not_callable, condition))
				.unwrap_or_default();
		}
		ast::Expr::BinOp(operation) => operation.lhs().into_iter().chain(operation.rhs()).collect(),
		ast::Expr::UnaryOp(operation) => operation.expr().into_iter().collect(),
		ast::Expr::Select(_) | ast::Expr::Ident(_) => vec![expr],
		ast::Expr::Str(string) => string
			.parts()
			.filter_map(|part| match part {
				ast::InterpolPart::Interpolation(part) => part.expr(),
				ast::InterpolPart::Literal(_) => None,
			})
			.collect(),
		ast::Expr::Apply(apply) => {
			let mut arguments = vec![];
			let mut function = ast::Expr::Apply(apply);
			while let ast::Expr::Apply(apply) = function {
				arguments.extend(apply.argument());
				let Some(next) = apply.lambda() else { break };
				function = next;
			}
			if not_callable {
				vec![function]
			} else {
				arguments.reverse();
				arguments
			}
		}
		ast::Expr::IfElse(branch) if condition => branch.condition().into_iter().collect(),
		ast::Expr::Assert(assert) if condition => assert.condition().into_iter().collect(),
		// The value at fault is that of the whole expression.
		ast::Expr::IfElse(_) | ast::Expr::Assert(_) | ast::Expr::With(_) | ast::Expr::LetIn(_) => {
			vec![expr]
		}
		_ => vec![],
	};
	exprs.into_iter().map(Wanted::whole).collect()
}

/// The interpolated expressions of `string` that are within `at`.
fn interpolated<'t>(string: ast::Str<'t>, at: &Range<u32>) -> Vec<ast::Expr<'t>> {
	string
		.parts()
		.filter_map(|part| match part {
			ast::InterpolPart::Interpolation(part) => part.expr(),
			ast::InterpolPart::Literal(_) => None,
		})
		.filter(|expr| {
			let part = range(expr.any());
			at.start <= part.start && part.end <= at.end
		})
		.collect()
}

/// The selection that the attribute name at `at` is a part of, and which of
/// its names that is.
fn selection<'t>(tree: &'t Tree<'t>, at: &Range<u32>) -> Option<(ast::Select<'t>, usize)> {
	let expr = syntax::expression_at(tree, at)?;
	let select = match expr.any().parent() {
		Some(path)
			if path.kind() == rnix::SyntaxKind::NODE_ATTRPATH && range(expr.any()) == *at =>
		{
			path.parent()?.cast::<ast::Select>()?
		}
		_ => match expr {
			ast::Expr::Select(select) => select,
			_ => return None,
		},
	};
	let index = select
		.attrpath()?
		.attrs()
		.position(|attr| range(attr.any()) == *at)?;
	Some((select, index))
}

/// A sum in the source.
pub(super) struct Sum {
	pub(super) whole: Span,
	pub(super) left: Span,
	pub(super) right: Span,
}

/// The sum that the expression at `at` is an operand of, or that is there.
fn sum_around<'t>(tree: &'t Tree<'t>, at: &Range<u32>) -> Option<ast::BinOp<'t>> {
	let is_sum = |node: ast::AnyNode<'t>| {
		node.cast::<ast::BinOp>()
			.filter(|operation| operation.operator() == Some(BinOpKind::Add))
	};
	let mut node = syntax::expression_at(tree, at)?.any();
	if range(node) != *at {
		return None;
	}
	loop {
		node = node.parent()?;
		if node.cast::<ast::Paren>().is_none() {
			return is_sum(node);
		}
	}
}

/// The sum whose right operand is at `span`, which is where the evaluator
/// waits for a sum.
pub(super) fn sum_of(source: &crate::SourceCode, span: Span) -> Option<Sum> {
	let span = source.original_span(span);
	let file = source.get_file(span);
	let (whole, left, right) = syntax::with_tree(source, span, |tree, at| {
		let sum = sum_around(tree, &at)?;
		let (left, right) = (range(sum.lhs()?.any()), range(sum.rhs()?.any()));
		(right.start <= at.start && at.end <= right.end).then(|| (range(sum.any()), left, right))
	})?;
	Some(Sum {
		whole: span_of(&file, &whole),
		left: span_of(&file, &left),
		right: span_of(&file, &right),
	})
}

/// The values used by the failing expression at `span` that were written
/// somewhere else, and how many more there are. `sum` tells that it is a sum,
/// or its right operand, that failed, rather than something within.
pub(super) fn operands(
	situation: &Situation<'_>,
	span: Span,
	sum: bool,
	kind: &ErrorKind,
) -> (Vec<Operand>, usize) {
	let files = situation.files;
	let missing = match kind {
		ErrorKind::AttributeNotFound { name, .. } => Some(name.as_str()),
		_ => None,
	};
	let not_callable = matches!(kind, ErrorKind::NotCallable(..));
	let condition = matches!(
		kind,
		ErrorKind::TypeError {
			expected: "bool",
			..
		}
	);
	let no_set = matches!(kind, ErrorKind::TypeError { .. });
	let value = match kind {
		ErrorKind::TypeError { value, .. }
		| ErrorKind::NotCoercibleToString { value, .. }
		| ErrorKind::NotCallable(_, value) => value.as_deref().and_then(ready),
		_ => None,
	};
	let span = files.source.original_span(span);
	let file = files.source.get_file(span);
	let at = (span.low() - file.span.low()) as u32..(span.high() - file.span.low()) as u32;
	let tracer = Tracer {
		situation,
		failed: (file.clone(), at.clone()),
		budget: Cell::new(MAX_STEPS),
		until: None,
		namespaces: RefCell::default(),
		passed: RefCell::default(),
	};
	let frame = situation.environment.innermost();
	// Whether the value in the message is that of one of the operands, and not
	// one within an argument or the result of a call.
	let mut exact = no_set;
	let found = tracer.with_tree(&file, |tree| {
		// A selection fails at the attribute's name. What was selected before
		// it lacks the attribute, or is not a set.
		if (missing.is_some() || no_set)
			&& let Some((select, index)) =
				selection(tree, &at).or_else(|| tracer.lacking(&file, tree, &at, missing?, frame))
		{
			let set = select.expr()?;
			let start = range(set.any());
			let before: Vec<ast::Attr<'_>> = select.attrpath()?.attrs().take(index).collect();
			let end = before
				.last()
				.map_or(start.end, |attr| range(attr.any()).end);
			let path = tracer
				.path(&file, select.attrpath()?, frame)
				.map(|path| path[..index].to_vec())
				.or_else(|| before.iter().map(|attr| static_name(*attr)).collect());
			return Some(vec![Wanted {
				shown: start.start..end,
				at: start,
				path,
			}]);
		}
		let expr = syntax::expression_at(tree, &at)?;
		let node = expr.any();
		// `inherit (set) name;` selects from the set.
		if let Some(inherit) = node.parent().and_then(|node| node.cast::<ast::Inherit>())
			&& let Some(from) = inherit.from().and_then(|from| from.expr())
		{
			return Some(vec![Wanted::whole(from)]);
		}
		if missing.is_some() {
			return None;
		}
		// The value of an attribute is waited for at its name.
		if node
			.parent()
			.is_some_and(|path| path.kind() == rnix::SyntaxKind::NODE_ATTRPATH)
		{
			let select = syntax::selection_around(node)?;
			return Some(vec![Wanted::whole(ast::Expr::Select(select))]);
		}
		// Neither the position nor the value in the message proves which
		// operand of a sum is at fault: `x + 1` with a string `x` fails at 1.
		if sum {
			let sum = match expr {
				ast::Expr::BinOp(sum) if range(node) == at => Some(sum),
				_ => None,
			}
			.filter(|sum| sum.operator() == Some(BinOpKind::Add))
			.or_else(|| sum_around(tree, &at))?;
			let both = sum.lhs().into_iter().chain(sum.rhs());
			return Some(both.map(Wanted::whole).collect());
		}
		// An interpolation is raised at `${…}`.
		if let ast::Expr::Str(string) = expr
			&& range(node) != at
		{
			exact = true;
			return Some(
				interpolated(string, &at)
					.into_iter()
					.map(Wanted::whole)
					.collect(),
			);
		}
		let mut wanted = parts(expr, not_callable, condition);
		let call = matches!(unwrap_parens(expr), Some(ast::Expr::Apply(_)));
		exact = !call;
		// An argument that a builtin has not looked at is not a value it used.
		if call && !matches!(kind, ErrorKind::InfiniteRecursion { .. }) {
			// What is written in a list of its own can be at fault as well,
			// unless it is known to be something else than the message says.
			let elements: Vec<Wanted> = wanted
				.iter()
				.filter_map(|wanted| {
					match unwrap_parens(syntax::expression_at(tree, &wanted.at)?)? {
						ast::Expr::List(list) => Some(list.items().map(Wanted::whole)),
						_ => None,
					}
				})
				.flatten()
				.filter(|wanted| {
					let actual = tracer.computed(&file, tree, &wanted.at, frame);
					match (&actual, &value) {
						(Some(Value::Attrs(_) | Value::List(_)), _) => true,
						(Some(actual), Some(value)) => {
							likeness(actual, value) != Likeness::Different
						}
						(actual, _) => actual.is_some(),
					}
				})
				.collect();
			wanted.retain(|wanted| {
				let found = syntax::expression_at(tree, &wanted.at)
					.filter(|expr| range(expr.any()) == wanted.at)
					.and_then(|expr| tracer.evaluate(&file, expr, frame, 0));
				found.is_none_or(|found| ready(&found.value).is_some())
			});
			wanted.extend(elements);
		}
		// The value in the message tells the operand at fault from the others,
		// which may not even have been computed.
		if let Some(value) = value.as_ref().filter(|_| exact && wanted.len() > 1) {
			let likely: Vec<Option<bool>> = wanted
				.iter()
				.map(|wanted| {
					let expr = syntax::expression_at(tree, &wanted.at)
						.filter(|expr| range(expr.any()) == wanted.at)?;
					let found = tracer.evaluate(&file, expr, frame, 0)?;
					Some(likeness(&found.value, value) != Likeness::Different)
				})
				.collect();
			let operation = match expr {
				ast::Expr::BinOp(operation) => operation.operator(),
				_ => None,
			};
			let logical = matches!(
				operation,
				Some(BinOpKind::And | BinOpKind::Or | BinOpKind::Implication)
			);
			// The value can also be the result of a call, and no argument.
			let told = likely.contains(&Some(true))
				|| operation.is_some() && likely.iter().any(Option::is_none);
			if logical && likely[0] == Some(true) {
				wanted.truncate(1);
			} else if told {
				let mut likely = likely.iter();
				wanted.retain(|_| likely.next() != Some(&Some(false)));
			}
		}
		Some(wanted)
	});
	let found = found.unwrap_or_default();
	let value = value.filter(|_| exact && found.len() == 1);
	let mut seen: Vec<Span> = found
		.iter()
		.map(|wanted| span_of(&file, &wanted.shown))
		.collect();
	let mut operands: Vec<Operand> = found
		.iter()
		.filter_map(|wanted| tracer.trace(&file, frame, wanted, value.as_ref(), missing))
		.collect();
	// What was passed to a call that gave one of them says more than the call.
	let mut calls: Vec<_> = operands.iter().filter_map(|operand| operand.call).collect();
	if matches!(kind, ErrorKind::InfiniteRecursion { .. }) {
		calls.clear();
	}
	let mut next = 0;
	while operands.len() < MAX_TRACED
		&& let Some(&(call, frame)) = calls.get(next).filter(|_| next < MAX_TRACED)
	{
		next += 1;
		let file = files.source.get_file(call);
		if files.origin(file.name()) != Origin::User {
			continue;
		}
		let passed = syntax::with_tree(&files.source, call, |tree, at| {
			let call = syntax::expression_at(tree, &at).filter(|expr| range(expr.any()) == at)?;
			let call = unwrap_parens(call).filter(|expr| matches!(expr, ast::Expr::Apply(_)))?;
			let mut passed = parts(call, false, false);
			passed.retain(|wanted| {
				// One that is known not to have been computed is not at fault.
				let found = syntax::expression_at(tree, &wanted.at)
					.filter(|expr| range(expr.any()) == wanted.at)
					.and_then(|expr| tracer.evaluate(&file, expr, frame, 0));
				found.is_none_or(|found| ready(&found.value).is_some())
			});
			Some(passed)
		});
		for wanted in passed.unwrap_or_default() {
			let span = span_of(&file, &wanted.shown);
			if seen.contains(&span) {
				continue;
			}
			seen.push(span);
			let Some(mut operand) = tracer.trace(&file, frame, &wanted, None, None) else {
				continue;
			};
			calls.extend(operand.call);
			// The call shows an argument that is computed right there.
			if operand.call.is_none_or(|(at, _)| at != span) {
				operand.passed_to = files.locate(call).map(|call| call.expression);
				operands.push(operand);
			}
		}
	}
	let more = operands.len().saturating_sub(MAX_OPERANDS);
	operands.truncate(MAX_OPERANDS);
	(operands, more)
}

/// The expressions whose value the one at `from` in the code of `frame` is or
/// uses, up to the one at `to`, each of which has the value of the next.
/// Also the name that an `inherit` at `to` is needed for. `None` if the names
/// in it do not lead there, or in several ways.
pub(super) fn route(
	situation: &Situation<'_>,
	from: Span,
	frame: Option<usize>,
	to: Span,
) -> Option<(Vec<Span>, Option<String>)> {
	let file = situation.files.source.get_file(from);
	let at = (from.low() - file.span.low()) as u32..(from.high() - file.span.low()) as u32;
	let mut tracer = Tracer {
		situation,
		failed: (file.clone(), at.clone()),
		budget: Cell::new(MAX_STEPS),
		until: Some(to),
		namespaces: RefCell::default(),
		passed: RefCell::default(),
	};
	let starts = tracer.with_tree(&file, |tree| {
		// An `inherit` needs the set first, and then a name of it.
		let expr = syntax::expression_at(tree, &at)?;
		if let syntax::Place::Inherited(names) = syntax::place_of(expr.any()) {
			let paths = names.into_iter().map(|name| vec![name]);
			return Some(
				std::iter::once(vec![])
					.chain(paths)
					.map(|path| (range(expr.any()), path))
					.collect(),
			);
		}
		if let Some((select, _)) = selection(tree, &at) {
			return Some(vec![(range(select.any()), vec![])]);
		}
		if let ast::Expr::Select(select) = expr
			&& select
				.attrpath()
				.is_some_and(|path| range(path.any()) == at)
		{
			return Some(vec![(range(expr.any()), vec![])]);
		}
		let wanted = match expr {
			ast::Expr::Str(string) if range(expr.any()) != at => interpolated(string, &at)
				.into_iter()
				.map(Wanted::whole)
				.collect(),
			// Its position can be that of the operator.
			ast::Expr::BinOp(_) | ast::Expr::UnaryOp(_) => parts(expr, false, false),
			_ if range(expr.any()) != at => return None,
			ast::Expr::Ident(_)
			| ast::Expr::Select(_)
			| ast::Expr::With(_)
			| ast::Expr::LetIn(_)
			| ast::Expr::Assert(_)
			| ast::Expr::IfElse(_)
			| ast::Expr::Paren(_) => vec![Wanted::whole(expr)],
			ast::Expr::HasAttr(has) => has.expr().map(Wanted::whole).into_iter().collect(),
			ast::Expr::Apply(_) => {
				let mut wanted = parts(expr, false, false);
				wanted.extend(parts(expr, true, false));
				wanted
			}
			_ => parts(expr, false, false),
		};
		Some(
			wanted
				.into_iter()
				.map(|wanted| (wanted.at, vec![]))
				.collect(),
		)
	})?;
	let mut found: Option<(Vec<Span>, Option<String>)> = None;
	let mut starts: Vec<Target> = starts;
	let mut branches = 0;
	while let Some((at, path)) = starts.pop() {
		let start = Point {
			file: file.clone(),
			at,
			path,
			frame,
		};
		let mut way = |start: Point| {
			tracer.budget.set(MAX_STEPS);
			tracer.passed = RefCell::default();
			let (_, certain) = tracer.follow(start, None, &mut Operand::default());
			let way = tracer.passed.take();
			(way.arrived && certain).then_some((way.through, way.name))
		};
		let mut known = way(start.clone());
		if known.is_none() {
			// Of an `if` whose condition is not known, the branch that leads
			// there is the one that was taken.
			let sides = tracer.with_tree(&file, |tree| {
				let expr = syntax::expression_at(tree, &start.at).and_then(unwrap_parens)?;
				let ast::Expr::IfElse(branch) = expr else {
					return None;
				};
				let sides = branch.body().into_iter().chain(branch.else_body());
				Some(sides.map(|side| range(side.any())).collect::<Vec<_>>())
			});
			match sides {
				Some(sides) if branches < MAX_BRANCHES => {
					branches += sides.len();
					starts.extend(sides.into_iter().map(|side| (side, start.path.clone())));
					continue;
				}
				_ => known = tracer.by_attribute(start),
			}
		}
		let Some(passed) = known else {
			continue;
		};
		match &found {
			Some(known) if *known != passed => return None,
			_ => found = Some(passed),
		}
	}
	found
}

/// The whole selection whose attribute name is at `span`, where the evaluator
/// raises that what it selects from is not a set.
pub(super) fn selection_of(source: &crate::SourceCode, span: Span) -> Option<Span> {
	let span = source.original_span(span);
	let file = source.get_file(span);
	let whole = syntax::with_tree(source, span, |tree, at| {
		Some(range(selection(tree, &at)?.0.any()))
	})?;
	Some(span_of(&file, &whole))
}

/// The whole selection for a position the evaluator waits for one at.
pub(super) fn waited_selection(source: &crate::SourceCode, span: Span) -> Option<Span> {
	let span = source.original_span(span);
	let file = source.get_file(span);
	let whole = syntax::with_tree(source, span, |tree, at| {
		let node = syntax::expression_at(tree, &at)?.any();
		// The name of an attribute is a place of its own.
		if range(node) != at || node.parent()?.kind() == rnix::SyntaxKind::NODE_ATTRPATH {
			return None;
		}
		Some(range(syntax::selection_around(node)?.any()))
	})?;
	Some(span_of(&file, &whole))
}
