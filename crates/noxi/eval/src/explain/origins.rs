//! Where the values used by a failing expression were written.
//!
//! An evaluated value has no position of its own, so its origin is read from
//! the source: a name is followed to its binding, a function's parameter to
//! the argument of the recorded call, and a selection into the set it selects
//! from. That is exact as far as it goes. It stops, and says why, where the
//! source alone does not decide: the result of a call, a name from `with`, or
//! a computed attribute name. The value of a module option is the one thing
//! searched for by name, and its candidates are marked as such.

use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use codemap::{File, Span};
use rnix::ast::BinOpKind;
use serde::Serialize;

use super::failure::{Step, StepKind};
use super::files::{Files, Location, Origin};
use super::syntax;
use crate::Value;
use crate::errors::ErrorKind;
use crate::syntax::ast::{self, AstNode, HasEntry};
use crate::value::NixAttrs;

/// A value used by the failing expression.
#[derive(Clone, Debug, Serialize)]
pub struct Operand {
	/// The expression as written.
	pub expression: String,
	/// The positions the value came through, nearest first. The last one is
	/// where it was written, or as far as it could be followed.
	pub through: Vec<Location>,
	/// Definitions of the option the value is read from, found by its name.
	/// The module system decides which of them take effect.
	pub definitions: Vec<Location>,
	/// Where the value was set, for one the source does not lead to: the only
	/// set the failing code could use that has such an attribute says so.
	pub set_at: Option<Location>,
	/// Why the value could not be followed further.
	pub unknown: Option<String>,
}

/// The most attributes of a set that is named by one of them.
const MAX_NAMED_SET: usize = 64;
/// The most operands explained.
const MAX_OPERANDS: usize = 4;
/// The most bindings, arguments and files one value is followed through.
const MAX_HOPS: usize = 64;

/// An expression and the attributes still to be selected from its value.
type Target = (Range<u32>, Vec<String>);

enum Next {
	/// The value is written here.
	Written,
	/// The value is that of another expression in the file.
	Follow(Target),
	/// The value is a parameter of the function at `lambda`, which is
	/// followed by `inner` more parameters up to the function that runs.
	Parameter {
		name: String,
		lambda: Range<u32>,
		inner: usize,
		path: Vec<String>,
		/// The default of a parameter in a pattern, for an argument without it.
		default: Option<Range<u32>>,
	},
	/// The value is in the file an `import` names.
	Import {
		file: String,
		path: Vec<String>,
	},
	Unknown(String),
}

fn range(node: ast::AnyNode<'_>) -> Range<u32> {
	let range = node.text_range();
	range.start().into()..range.end().into()
}

/// The names of a static attribute path.
fn names(path: ast::Attrpath<'_>) -> Option<Vec<String>> {
	path.attrs()
		.map(|attr| match attr {
			ast::Attr::Ident(ident) => Some(ident.text().to_owned()),
			ast::Attr::Str(string) => match string.normalized_parts().as_slice() {
				[ast::InterpolPart::Literal(text)] => Some(text.clone()),
				_ => None,
			},
			ast::Attr::Dynamic(_) => None,
		})
		.collect()
}

enum Lookup {
	Found(Target),
	/// Bound outside of the entries by `inherit name;`.
	Outside,
	/// Not among the entries, and none of them is computed.
	Missing,
	/// An entry with a computed name could be the one.
	Computed,
}

/// Find the entry that binds the first of `path`.
fn entry<'a>(entries: impl HasEntry<'a>, path: &[String]) -> Lookup {
	let mut computed = false;
	for entry in entries.entries() {
		match entry {
			ast::Entry::AttrpathValue(binding) => {
				let (Some(bound), Some(value)) = (binding.attrpath(), binding.value()) else {
					continue;
				};
				let Some(bound) = names(bound) else {
					computed = true;
					continue;
				};
				if path.starts_with(&bound) {
					return Lookup::Found((range(value.any()), path[bound.len()..].to_vec()));
				}
				if bound.starts_with(path) {
					return Lookup::Found((range(binding.any()), vec![]));
				}
			}
			ast::Entry::Inherit(inherit) => {
				for attr in inherit.attrs() {
					let ast::Attr::Ident(ident) = attr else {
						continue;
					};
					if ident.text() != path[0] {
						continue;
					}
					return match inherit.from().and_then(|from| from.expr()) {
						Some(from) => Lookup::Found((range(from.any()), path.to_vec())),
						None => Lookup::Outside,
					};
				}
			}
		}
	}
	if computed {
		Lookup::Computed
	} else {
		Lookup::Missing
	}
}

/// Follow the name `path[0]`, used at `node`, to its binding.
fn lookup(node: ast::AnyNode<'_>, path: Vec<String>) -> Next {
	let name = path[0].clone();
	let mut with = false;
	let mut inner = 0;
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
		match found {
			Lookup::Found(target) => return Next::Follow(target),
			Lookup::Computed => {
				return Next::Unknown(format!("the set binding `{name}` has computed names"));
			}
			Lookup::Outside | Lookup::Missing => {}
		}
		if let Some(lambda) = parent.cast::<ast::Lambda>() {
			let mut default = None;
			let selected = match lambda.param() {
				Some(ast::Param::IdentParam(param)) => {
					(param.text() == name).then(|| path[1..].to_vec())
				}
				Some(ast::Param::Pattern(pattern)) => {
					let bound = pattern.child_nodes().any(|node| {
						node.kind() == rnix::SyntaxKind::NODE_PAT_BIND
							&& node.child_nodes().any(|ident| ident.text() == name)
					});
					if bound {
						Some(path[1..].to_vec())
					} else {
						let entry = pattern
							.pat_entries()
							.find(|entry| entry.ident().is_some_and(|ident| ident.text() == name));
						default = entry
							.as_ref()
							.and_then(|entry| entry.default())
							.map(|default| range(default.any()));
						entry.map(|_| path.clone())
					}
				}
				None => None,
			};
			if let Some(path) = selected {
				return Next::Parameter {
					name,
					lambda: range(parent),
					inner,
					path,
					default,
				};
			}
			inner += 1;
		} else if inner > 0 && parent.cast::<ast::Paren>().is_none() {
			// The functions passed so far are not further parameters of an
			// enclosing one, but values it computes.
			inner = usize::MAX / 2;
		}
		if let Some(scope) = parent.cast::<ast::With>()
			&& scope.body().is_some_and(|body| body.id() == child.id())
		{
			with = true;
		}
		child = parent;
	}
	Next::Unknown(if with {
		format!("`{name}` comes from a `with`")
	} else {
		format!("`{name}` is not bound in the file")
	})
}

/// One hop from the expression at `at` towards where its value is written.
fn step<'t>(
	tree: &'t crate::syntax::Tree<'t>,
	(at, path): Target,
	file: &str,
	loaded: &dyn Fn(&str) -> bool,
) -> Option<Next> {
	let expr = syntax::expression_at(tree, &at)?;
	let node = expr.any();
	let inside = |expr: Option<ast::Expr<'_>>, path: Vec<String>| {
		expr.map(|expr| Next::Follow((range(expr.any()), path)))
	};
	Some(match expr {
		// A binding whose path is longer than the one asked for.
		_ if range(node) != at => Next::Written,
		ast::Expr::Paren(paren) => inside(paren.expr(), path)?,
		// Names, but of values that are written by using them.
		ast::Expr::Ident(ident) if matches!(ident.text(), "null" | "true" | "false") => {
			let mut full = vec![ident.text().to_owned()];
			full.extend(path);
			match lookup(node, full) {
				Next::Unknown(_) => Next::Written,
				bound => bound,
			}
		}
		ast::Expr::Ident(ident) => {
			let mut full = vec![ident.text().to_owned()];
			full.extend(path);
			lookup(node, full)
		}
		ast::Expr::Select(select) => match select.attrpath().and_then(names) {
			Some(mut full) => {
				full.extend(path);
				inside(select.expr(), full)?
			}
			None => Next::Unknown("the attribute name is computed".into()),
		},
		_ if path.is_empty() => Next::Written,
		ast::Expr::AttrSet(set) => match entry(set, &path) {
			Lookup::Found(target) => Next::Follow(target),
			Lookup::Outside => lookup(node, path),
			Lookup::Missing => Next::Written,
			Lookup::Computed => Next::Unknown("the set has computed names".into()),
		},
		ast::Expr::LetIn(scope) => inside(scope.body(), path)?,
		ast::Expr::With(scope) => inside(scope.body(), path)?,
		ast::Expr::Assert(scope) => inside(scope.body(), path)?,
		ast::Expr::BinOp(update) if update.operator() == Some(BinOpKind::Update) => {
			let mut right = update.rhs()?;
			while let ast::Expr::Paren(paren) = right {
				right = paren.expr()?;
			}
			match right {
				ast::Expr::AttrSet(set) => match entry(set, &path) {
					Lookup::Found(target) => Next::Follow(target),
					Lookup::Outside => lookup(right.any(), path),
					Lookup::Missing => inside(update.lhs(), path)?,
					Lookup::Computed => Next::Unknown("the set has computed names".into()),
				},
				_ => Next::Unknown("the set is the result of an update".into()),
			}
		}
		ast::Expr::Apply(apply) => {
			let imported = match (apply.lambda()?, apply.argument()?) {
				(ast::Expr::Ident(function), ast::Expr::PathRel(path))
					if function.text() == "import" =>
				{
					resolve_import(file, path.text(), loaded)
				}
				_ => None,
			};
			match imported {
				Some(file) => Next::Import { file, path },
				None => Next::Unknown(format!(
					"it is computed by `{}`",
					super::files::shorten(apply.text())
				)),
			}
		}
		_ => Next::Unknown(format!(
			"it is computed by `{}`",
			super::files::shorten(expr.text())
		)),
	})
}

/// Whether the set at `at` has the attribute `name`, if that can be told
/// from its literal entries.
fn has_attribute(tree: &crate::syntax::Tree<'_>, at: Range<u32>, name: &str) -> Option<bool> {
	let mut expr = syntax::expression_at(tree, &at)?;
	while let ast::Expr::Paren(paren) = expr {
		expr = paren.expr()?;
	}
	let path = [name.to_owned()];
	match expr {
		ast::Expr::AttrSet(set) => match entry(set, &path) {
			Lookup::Found(_) | Lookup::Outside => Some(true),
			Lookup::Missing => Some(false),
			Lookup::Computed => None,
		},
		ast::Expr::BinOp(update) if update.operator() == Some(BinOpKind::Update) => {
			let range = |expr: ast::Expr<'_>| range(expr.any());
			match has_attribute(tree, range(update.rhs()?), name)? {
				true => Some(true),
				false => has_attribute(tree, range(update.lhs()?), name),
			}
		}
		_ => None,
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

/// The argument for a parameter: that of the call at `call`, leaving out the
/// last `inner` arguments.
fn argument<'t>(
	tree: &'t crate::syntax::Tree<'t>,
	call: Range<u32>,
	inner: usize,
) -> Option<Range<u32>> {
	let mut expr = syntax::expression_at(tree, &call)?;
	for _ in 0..inner {
		while let ast::Expr::Paren(paren) = expr {
			expr = paren.expr()?;
		}
		let ast::Expr::Apply(apply) = expr else {
			return None;
		};
		expr = apply.lambda()?;
	}
	match expr {
		ast::Expr::Apply(apply) => Some(range(apply.argument()?.any())),
		_ => None,
	}
}

struct Tracer<'a> {
	files: &'a Files,
	steps: &'a [Step],
	/// The computed sets the failing code could use.
	scope: &'a [NixAttrs],
	/// The attribute the failing expression did not find.
	missing: Option<&'a str>,
}

impl Tracer<'_> {
	fn span(file: &File, range: &Range<u32>) -> Span {
		file.span.subspan(range.start.into(), range.end.into())
	}

	/// The call of the function that `lambda` in `file` is `inner` parameters
	/// out from.
	fn call(&self, file: &File, lambda: &Range<u32>, inner: usize) -> Option<Span> {
		let ran = syntax::with_tree(&self.files.source, Self::span(file, lambda), |tree, at| {
			let mut expr = syntax::expression_at(tree, &at)?;
			for _ in 0..inner {
				let ast::Expr::Lambda(lambda) = expr else {
					return None;
				};
				expr = lambda.body()?;
				while let ast::Expr::Paren(paren) = expr {
					expr = paren.expr()?;
				}
			}
			Some(range(expr.any()))
		})?;
		let ran = Self::span(file, &ran);
		self.steps
			.iter()
			.rev()
			.filter(|step| step.kind == StepKind::Call)
			.find(|step| {
				step.function
					.is_some_and(|function| function.0.low() == ran.low())
			})?
			.call_site
			.map(|site| site.0)
	}

	/// Definitions of the option `path` in the user's files, or its
	/// declaration if nothing defines it.
	fn option(&self, path: &[String]) -> Vec<Location> {
		let find = |path: &[String]| {
			let mut found = vec![];
			for file in &self.files.loaded {
				if self.files.origin(file.name()) != Origin::User {
					continue;
				}
				for range in syntax::definitions(file.source(), path) {
					found.extend(self.files.locate(Self::span(file, &range)));
				}
			}
			found
		};
		let found = find(path);
		if !found.is_empty() {
			return found;
		}
		let mut declared = vec!["options".to_owned()];
		declared.extend_from_slice(path);
		find(&declared)
	}

	/// Where the value at `range`, a parameter or an attribute of one, was
	/// set, as the attributes of the sets in scope tell. `None` unless all of
	/// those that could be meant agree.
	fn set_at(&self, file: &File, range: &Range<u32>) -> Option<Location> {
		let path = syntax::with_tree(&self.files.source, Self::span(file, range), |tree, at| {
			match syntax::expression_at(tree, &at)? {
				ast::Expr::Ident(_) => Some(vec![]),
				ast::Expr::Select(select) => match select.expr()? {
					ast::Expr::Ident(_) => names(select.attrpath()?),
					_ => None,
				},
				_ => None,
			}
		})?;
		let mut found: Vec<Span> = vec![];
		for set in self.scope {
			let position = if let Some((last, path)) = path.split_last() {
				let mut set = set.clone();
				let nested = path.iter().all(|name| {
					match set.select(name.as_str()).and_then(super::context::ready) {
						Some(Value::Attrs(inner)) => {
							set = inner;
							true
						}
						_ => false,
					}
				});
				if !nested || set.select(last.as_str()).is_none() {
					continue;
				}
				set.get_attr_pos(last.as_str())
			} else if self
				.missing
				.is_some_and(|missing| set.select(missing).is_none())
				// One attribute of a package set says nothing about it.
				&& set.len() <= MAX_NAMED_SET
			{
				set.iter_sorted()
					.find_map(|(name, _)| set.get_attr_pos(name))
			} else {
				continue;
			};
			let position = position?;
			if !found.contains(&position) {
				found.push(position);
			}
		}
		let [position] = found.as_slice() else {
			return None;
		};
		let binding = syntax::binding_at(&self.files.source, *position).unwrap_or(*position);
		self.files.locate(binding)
	}

	fn trace(&self, file: Arc<File>, start: Range<u32>) -> Option<Operand> {
		self.trace_path(file, start, vec![], None)
	}

	/// The origin of the attribute at `path` of the value at `start`, shown
	/// as the source at `shown`.
	fn trace_path(
		&self,
		file: Arc<File>,
		start: Range<u32>,
		path: Vec<String>,
		shown: Option<Range<u32>>,
	) -> Option<Operand> {
		let mut operand = self.follow(file.clone(), start.clone(), path, shown)?;
		if operand.unknown.is_some() {
			operand.set_at = self.set_at(&file, &start);
			if operand.set_at.is_some() {
				operand.unknown = None;
			}
		}
		Some(operand)
	}

	fn follow(
		&self,
		mut file: Arc<File>,
		start: Range<u32>,
		path: Vec<String>,
		shown: Option<Range<u32>>,
	) -> Option<Operand> {
		let expression = self
			.files
			.locate(Self::span(&file, shown.as_ref().unwrap_or(&start)))?
			.expression;
		let mut operand = Operand {
			expression,
			through: vec![],
			definitions: vec![],
			set_at: None,
			unknown: None,
		};
		let mut target: Target = (start.clone(), path);
		let mut visited: Vec<(Span, Vec<String>)> = vec![];
		for _ in 0..MAX_HOPS {
			let loaded = |name: &str| self.files.loaded.iter().any(|file| file.name() == name);
			let span = Self::span(&file, &target.0);
			let here = (span, target.1.clone());
			if visited.contains(&here) {
				// Names that only stand for each other.
				break;
			}
			visited.push(here);
			let next = syntax::with_tree(&self.files.source, span, |tree, at| {
				step(tree, (at, target.1.clone()), file.name(), &loaded)
			})?;
			match next {
				Next::Written => break,
				Next::Follow(next) => target = next,
				Next::Import { file: name, path } => {
					file = self
						.files
						.loaded
						.iter()
						.rev()
						.find(|file| file.name() == name)?
						.clone();
					let whole = syntax::with_tree(&self.files.source, file.span, |tree, _| {
						Some(range(tree.expr().any()))
					})?;
					target = (whole, path);
				}
				Next::Parameter {
					name,
					lambda,
					inner,
					path,
					default,
				} => {
					let site = self.call(&file, &lambda, inner);
					let passed = site.and_then(|site| {
						syntax::with_tree(&self.files.source, site, |tree, at| {
							argument(tree, at, inner)
						})
						.map(|argument| (self.files.source.get_file(site), argument))
					});
					let is_config = path.first().is_some_and(|name| name == "config");
					// Whether the argument has the attribute, if a default
					// would be used otherwise.
					let given = |caller: &Arc<File>, argument: &Range<u32>| {
						default.as_ref()?;
						let span = Self::span(caller, argument);
						syntax::with_tree(&self.files.source, span, |tree, at| {
							Some(has_attribute(tree, at, &name))
						})
						.flatten()
					};
					let default_text = || {
						default
							.as_ref()
							.and_then(|default| self.files.locate(Self::span(&file, default)))
							.map(|default| {
								format!(
									"the default `{}` at {}:{}:{}",
									default.expression,
									super::files::file_name(&default.file),
									default.line,
									default.column
								)
							})
							.unwrap_or_else(|| "its default".into())
					};
					match passed {
						Some((caller, argument))
							if self.files.origin(caller.name()) != Origin::Framework =>
						{
							match (default.clone(), given(&caller, &argument)) {
								(Some(default), Some(false)) => {
									// The argument lacks it, so the default is used.
									target = (default, path[1..].to_vec());
								}
								(Some(_), None) => {
									operand.unknown = Some(format!(
										"`{name}` is the argument's attribute if it has one, and otherwise {}",
										default_text()
									));
									return Some(operand);
								}
								_ => {
									file = caller;
									target = (argument, path);
								}
							}
						}
						_ if is_config && path.len() > 1 => {
							operand.definitions = self.option(&path[1..]);
							if operand.definitions.is_empty() {
								operand.unknown = Some(format!(
									"no file of yours defines the option `{}`",
									super::failure::binding_name(&path[1..])
								));
							}
							return Some(operand);
						}
						_ if default.is_some() => {
							operand.unknown = Some(format!(
								"`{name}` is an argument, and the call that passed it is not part of the failure; if the argument does not have it, it is {}",
								default_text()
							));
							return Some(operand);
						}
						_ => {
							operand.unknown = Some(format!(
								"`{name}` is an argument, and the call that passed it is not part of the failure"
							));
							return Some(operand);
						}
					}
				}
				Next::Unknown(reason) => {
					operand.unknown = Some(reason);
					return Some(operand);
				}
			}
			// Selections and parentheses move within the same expression.
			let here = Self::span(&file, &target.0);
			let within = |outer: Span, inner: Span| {
				outer.low() <= inner.low() && inner.high() <= outer.high()
			};
			if within(span, here) && operand.through.is_empty() {
				continue;
			}
			if let Some(mut location) = self.files.locate(here) {
				// A set the value is an attribute of is not the value.
				location.attribute =
					(!target.1.is_empty()).then(|| super::failure::binding_name(&target.1));
				if operand.through.last() != Some(&location) {
					operand.through.push(location);
				}
			}
		}
		// A literal or call written right here has nothing to add.
		(!operand.through.is_empty()).then_some(operand)
	}
}

/// The parts of the failing expression whose values it used.
fn parts(expr: ast::Expr<'_>, missing_attribute: bool, not_callable: bool) -> Vec<Range<u32>> {
	let exprs: Vec<ast::Expr<'_>> = match expr {
		ast::Expr::Paren(paren) => {
			return paren
				.expr()
				.map(|expr| parts(expr, missing_attribute, not_callable))
				.unwrap_or_default();
		}
		ast::Expr::BinOp(operation) => operation.lhs().into_iter().chain(operation.rhs()).collect(),
		ast::Expr::UnaryOp(operation) => operation.expr().into_iter().collect(),
		ast::Expr::Select(select) if missing_attribute => select.expr().into_iter().collect(),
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
		ast::Expr::IfElse(branch) => branch.condition().into_iter().collect(),
		ast::Expr::Assert(assert) => assert.condition().into_iter().collect(),
		_ => vec![],
	};
	exprs.into_iter().map(|expr| range(expr.any())).collect()
}

/// The values used by the failing expression at `span` that were written
/// somewhere else.
pub(super) fn operands(
	files: &Files,
	span: Span,
	kind: &ErrorKind,
	steps: &[Step],
	scope: &[NixAttrs],
) -> Vec<Operand> {
	let missing_name = match kind {
		ErrorKind::AttributeNotFound { name, .. } => Some(name.as_str()),
		_ => None,
	};
	let missing = missing_name.is_some();
	let not_callable = matches!(kind, ErrorKind::NotCallable(..));
	let file = files.source.get_file(files.source.original_span(span));
	// Selecting from a value that is not a set fails at the attribute's
	// name. The value at fault is what was selected before it.
	if matches!(kind, ErrorKind::TypeError { .. })
		&& let Some((start, path, shown)) =
			syntax::with_tree(&files.source, span, |tree, at| selected_before(tree, &at))
	{
		let tracer = Tracer {
			files,
			steps,
			scope,
			missing: None,
		};
		return tracer
			.trace_path(file, start, path, Some(shown))
			.into_iter()
			.collect();
	}
	let found = syntax::with_tree(&files.source, span, |tree, at| {
		let mut expr = syntax::expression_at(tree, &at)?;
		// The position of a missing attribute is its name.
		let mut node = expr.any();
		if missing {
			while !matches!(expr, ast::Expr::Select(_)) {
				node = node.parent()?;
				if let Some(select) = node.cast::<ast::Select>() {
					expr = ast::Expr::Select(select);
				}
			}
		}
		// The position of a sum is that of its right operand. The value at
		// fault can be either one if that is written right there.
		if !missing
			&& matches!(expr, ast::Expr::Literal(_) | ast::Expr::Str(_))
			&& let Some(sum) = node.parent().and_then(|node| node.cast::<ast::BinOp>())
		{
			expr = ast::Expr::BinOp(sum);
		}
		Some(parts(expr, missing, not_callable))
	})
	.unwrap_or_default();
	let tracer = Tracer {
		files,
		steps,
		scope,
		missing: missing_name,
	};
	found
		.into_iter()
		.take(MAX_OPERANDS)
		.filter_map(|range| tracer.trace(file.clone(), range))
		.collect()
}

/// For the name at `at` of an attribute selected in an expression `x.a.b`,
/// the set expression `x`, the names selected before that one, and the
/// source of what they select.
fn selected_before(
	tree: &crate::syntax::Tree<'_>,
	at: &Range<u32>,
) -> Option<(Range<u32>, Vec<String>, Range<u32>)> {
	let name = syntax::expression_at(tree, at)?;
	let attrpath = name
		.any()
		.parent()
		.filter(|node| node.kind() == rnix::SyntaxKind::NODE_ATTRPATH)?;
	let select = attrpath.parent()?.cast::<ast::Select>()?;
	let path = select.attrpath()?;
	let index = path.attrs().position(|attr| attr.id() == name.any().id())?;
	let before: Vec<String> = names(path)?.into_iter().take(index).collect();
	let set = range(select.expr()?.any());
	let shown = match index
		.checked_sub(1)
		.and_then(|previous| path.attrs().nth(previous))
	{
		Some(attr) => set.start..range(attr.any()).end,
		None => set.clone(),
	};
	Some((set, before, shown))
}

/// The set of the innermost `with` whose body holds `node`.
fn with_namespace(node: ast::AnyNode<'_>) -> Option<ast::Expr<'_>> {
	let mut child = node;
	while let Some(parent) = child.parent() {
		if let Some(with) = parent.cast::<ast::With>()
			&& with.body().is_some_and(|body| body.id() == child.id())
		{
			return with.namespace();
		}
		child = parent;
	}
	None
}

/// What a name stands for: the attribute at `path` of the value at `value`.
pub(super) struct Bound {
	pub(super) name: String,
	pub(super) value: Span,
	pub(super) path: Vec<String>,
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

/// The expression whose value was needed at the position `at`.
fn needed_at<'t>(tree: &'t crate::syntax::Tree<'t>, at: &Range<u32>) -> Option<ast::Expr<'t>> {
	let mut expr = syntax::expression_at(tree, at)?;
	// An interpolation is raised at `${…}`.
	if let ast::Expr::Str(string) = expr {
		let [part] = interpolated(string, at)[..] else {
			return None;
		};
		expr = part;
	}
	// An attribute name is raised at itself, not at its selection.
	if let Some(path) = expr.any().parent()
		&& path.kind() == rnix::SyntaxKind::NODE_ATTRPATH
		&& let Some(select) = path.parent().and_then(|node| node.cast::<ast::Select>())
	{
		expr = ast::Expr::Select(select);
	}
	Some(expr)
}

/// The expressions whose values the one at `span` can have needed: any of
/// those interpolated in a string, or itself.
pub(super) fn needed_parts(source: &crate::SourceCode, span: Span) -> Vec<Span> {
	let file = source.get_file(source.original_span(span));
	syntax::with_tree(source, span, |tree, at| {
		let ast::Expr::Str(string) = syntax::expression_at(tree, &at)? else {
			return None;
		};
		Some(
			interpolated(string, &at)
				.into_iter()
				.map(|part| {
					let part = range(part.any());
					file.span.subspan(part.start.into(), part.end.into())
				})
				.collect(),
		)
	})
	.unwrap_or_else(|| vec![span])
}

/// The name that the expression at `span` consists of, or the last one of
/// the selection it is.
pub(super) fn name_at(source: &crate::SourceCode, span: Span) -> Option<String> {
	syntax::with_tree(source, span, |tree, at| {
		let mut expr = needed_at(tree, &at)?;
		loop {
			expr = match expr {
				ast::Expr::Paren(paren) => paren.expr()?,
				ast::Expr::With(with) => with.body()?,
				ast::Expr::Ident(ident) => return Some(ident.text().to_owned()),
				ast::Expr::Select(select) => return names(select.attrpath()?)?.pop(),
				_ => return None,
			};
		}
	})
}

/// What the attribute at `path` of the expression at `span` is bound to, if
/// that expression only names a value of the file.
pub(super) fn binding_of(source: &crate::SourceCode, span: Span, path: &[String]) -> Option<Bound> {
	let file = source.get_file(source.original_span(span));
	let (name, (value, path)) = syntax::with_tree(source, span, |tree, at| {
		let expr = needed_at(tree, &at)?;
		let mut target: Target = (range(expr.any()), path.to_vec());
		let mut name = None;
		for _ in 0..MAX_HOPS {
			let expr = syntax::expression_at(tree, &target.0)?;
			let mut named = None;
			let next = match expr {
				ast::Expr::Ident(ident) => {
					let mut full = vec![ident.text().to_owned()];
					full.extend(target.1.clone());
					name = full.last().cloned();
					match lookup(ident.any(), full.clone()) {
						// A name no scope binds comes from the innermost
						// `with` around it.
						Next::Unknown(_) => {
							Next::Follow((range(with_namespace(ident.any())?.any()), full))
						}
						next => {
							named = Some(full);
							next
						}
					}
				}
				// The same value, not one that a name is bound to.
				ast::Expr::With(with) => {
					target.0 = range(with.body()?.any());
					continue;
				}
				ast::Expr::Paren(paren) => {
					target.0 = range(paren.expr()?.any());
					continue;
				}
				ast::Expr::Select(select) => {
					let mut full = names(select.attrpath()?)?;
					full.extend(target.1.clone());
					name = full.last().cloned();
					Next::Follow((range(select.expr()?.any()), full))
				}
				ast::Expr::AttrSet(set) if !target.1.is_empty() => match entry(set, &target.1) {
					Lookup::Found(found) => Next::Follow(found),
					_ => return None,
				},
				_ => return None,
			};
			let Next::Follow(next) = next else {
				return None;
			};
			// The value of a binding, or the set `inherit (set) name;` takes
			// it from, which keeps the whole path.
			if next.1.is_empty() || named.as_ref() == Some(&next.1) && next.1.len() == 1 {
				return Some((name?, next));
			}
			target = next;
		}
		None
	})?;
	Some(Bound {
		name,
		value: file.span.subspan(value.start.into(), value.end.into()),
		path,
	})
}

/// The whole selection whose attribute name is at `span`, where the evaluator
/// raises that what it selects from is not a set.
pub(super) fn selection_of(source: &crate::SourceCode, span: Span) -> Option<Span> {
	let file = source.get_file(source.original_span(span));
	let whole = syntax::with_tree(source, span, |tree, at| {
		let path = syntax::expression_at(tree, &at)?.any().parent()?;
		(path.kind() == rnix::SyntaxKind::NODE_ATTRPATH).then_some(())?;
		Some(range(path.parent()?.cast::<ast::Select>()?.any()))
	})?;
	Some(file.span.subspan(whole.start.into(), whole.end.into()))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// What the text `at` in `code` is bound to, and the attribute of it.
	fn bound(code: &str, at: &str) -> Option<(String, String)> {
		let source = crate::SourceCode::default();
		let file = source.add_file("test.nix".into(), code.into());
		let start = code.rfind(at).expect("the text is in the code");
		let span = file.span.subspan(start as u64, (start + at.len()) as u64);
		let bound = binding_of(&source, span, &[])?;
		Some((
			source.source_slice(bound.value).to_owned(),
			bound.path.join("."),
		))
	}

	#[test]
	fn follows_a_name_to_its_binding() {
		let to = |value: &str, path: &str| Some((value.to_owned(), path.to_owned()));
		assert_eq!(bound("rec { a = b; c = \"x${a}\"; }", "${a}"), to("b", ""));
		assert_eq!(
			bound("rec { a = with s; b; s = { b = 1; }; }", "with s; b"),
			to("1", "")
		);
		assert_eq!(
			bound("let s = { t.b = 1; }; in s.t.b", "s.t.b"),
			to("1", "")
		);
		// The attribute of the set it is inherited from.
		assert_eq!(
			bound("rec { inherit (q) z; q = { z = 1; }; y = z + 1; }", "z + 1"),
			None
		);
		assert_eq!(
			bound("rec { inherit (q) z; q = { z = 1; }; y = [ z ]; }", "z ]"),
			None
		);
		assert_eq!(
			bound("rec { inherit (q) z; q = { z = 1; }; y = (z); }", "(z)"),
			to("q", "z")
		);
		// The interpolation at the position, not the first one.
		let code = "rec { a = 1; b = 2; c = \"${a}-${b}\"; }";
		assert_eq!(bound(code, "${b}"), to("2", ""));
		assert_eq!(bound(code, "\"${a}-${b}\""), None);
		// Not known from the source.
		assert_eq!(bound("let f = x: { b = x; }; in (f 1).b", "(f 1).b"), None);
		assert_eq!(
			bound("with import ./s.nix; b", "with import ./s.nix; b"),
			None
		);
	}
}
