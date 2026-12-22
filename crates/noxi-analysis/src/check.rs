//! Optional static checking: shape errors that are certain whenever the
//! code in question is evaluated, found before the branch that holds them
//! runs.
//!
//! Every check works on strict answers of the abstract evaluator, so it
//! reports only what holds in every evaluation. Function arguments, `with`
//! lookups and the results of builtins are unknown, and unknown values never
//! produce a diagnostic.
//!
//! A fault in code that a condition keeps from being evaluated is not an
//! error. After the walk each finding is followed outwards, through the
//! conditions around it and around the uses of its `let` binding. One that a
//! certain test of the same value rules out is dropped. One that depends on a
//! test the analysis cannot decide, or that is switched off by an unrelated
//! constant or by a binding without uses, is a warning.

use std::collections::HashMap;

use noxi_eval::syntax::ast::{self, AstNode, BinOpKind, UnaryOpKind};

use crate::db::{Db, FileId};
use crate::diag::{Diagnostic, Severity, closest, snippet};
use crate::eval::{EnvId, Eval, ROOT, Value, short_circuit, strip_parens};
use crate::scope::{DefId, DefKind, Resolution, Scopes, call, interpolations, static_attr};
use crate::walk::walk;

/// Evaluation steps for each checked expression.
const FUEL: u64 = 20_000;

fn range<'a>(node: &impl AstNode<'a>) -> std::ops::Range<usize> {
	let r = node.text_range();
	usize::from(r.start())..usize::from(r.end())
}

/// Whether a value can be interpolated into a string: `Some(false)` only
/// when it certainly cannot.
fn coercible(eval: &Eval<'_, '_>, value: &Value<'_>) -> Option<bool> {
	match value {
		Value::Unknown => None,
		Value::Str(_) | Value::Path(_) => Some(true),
		Value::Set(set) => {
			let set = eval.set(*set);
			if set.fields.contains_key("outPath") || set.fields.contains_key("__toString") {
				Some(true)
			} else if set.complete {
				Some(false)
			} else {
				None
			}
		}
		_ => Some(false),
	}
}

/// Whether evaluation reaches a site.
#[derive(Clone)]
enum Reach {
	/// Whenever the code around it is evaluated.
	Live,
	/// Only if this condition, which the analysis cannot decide and which
	/// tests the value the diagnostic is about, lets it.
	Guarded(String),
	/// Only if this condition, which always rules it out now, changes.
	Off(String),
	/// Only if this `let` binding, which has no use, gets one.
	Unused(String),
	/// Never: a certain test of the value it is about rules it out.
	Dead,
}

struct Checker<'s, 'a> {
	diagnostics: Vec<Diagnostic>,
	/// For each diagnostic, where it is and the names of the values it is
	/// about.
	sites: Vec<Option<(ast::AnyNode<'a>, Vec<String>)>>,
	scopes: &'s Scopes<'a>,
	/// The environment of each node with a condition.
	envs: HashMap<u32, EnvId>,
	/// The resolution of each name, by its node.
	resolutions: HashMap<u32, &'s Resolution>,
	/// Where each binding is used.
	uses: HashMap<DefId, Vec<ast::AnyNode<'a>>>,
	/// The `let` bindings of each entry.
	bound: HashMap<u32, Vec<DefId>>,
}

/// How many `let` bindings to follow from a name to what it stands for.
const ALIASES: u32 = 4;

fn squeezed(text: &str) -> String {
	text.split_whitespace().collect()
}

/// Whether `test` names the value `subject`, or a set it is an attribute of.
fn related(test: &str, subject: &str) -> bool {
	subject
		.strip_prefix(test)
		.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// How strict to be about what counts as a test.
#[derive(Clone, Copy)]
struct Test {
	/// The expression is an argument of a call, which need not be a
	/// condition: only calls of predicates such as `isAttrs s` count.
	argument: bool,
	/// The analysis knows the result.
	certain: bool,
}

/// Whether an expression is a value written out: `null`, `"x"`, `{ }`.
fn is_literal(expr: Option<ast::Expr<'_>>) -> bool {
	match expr.map(strip_parens) {
		Some(ast::Expr::Ident(ident)) => matches!(ident.text(), "null" | "true" | "false"),
		Some(
			ast::Expr::Literal(_) | ast::Expr::Str(_) | ast::Expr::List(_) | ast::Expr::AttrSet(_),
		) => true,
		_ => false,
	}
}

/// Functions that return nothing of their last argument when the first is
/// false.
fn is_conditional(function: Option<&str>) -> bool {
	matches!(
		function,
		Some("optionalString" | "optional" | "optionals" | "optionalAttrs" | "mkIf")
	)
}

/// Whether a function's name says it tests its argument.
fn is_predicate(function: Option<&str>) -> bool {
	function.is_some_and(|name| {
		name.strip_prefix("is")
			.or_else(|| name.strip_prefix("has"))
			.is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_uppercase()))
			|| matches!(name, "typeOf" | "elem" | "any" | "all")
	})
}

impl<'a> Checker<'_, 'a> {
	fn value(&self, eval: &mut Eval<'a, '_>, expr: ast::Expr<'a>, env: EnvId) -> Value<'a> {
		eval.refuel(FUEL);
		eval.eval(expr, env)
	}

	/// Report an error at `node` about the values named `subjects`.
	fn error(
		&mut self,
		node: &impl AstNode<'a>,
		subjects: Vec<String>,
		code: &'static str,
		message: String,
	) -> &mut Diagnostic {
		let diagnostic = Diagnostic::new(range(node), Severity::Error, code, message);
		self.push(diagnostic, node.any(), subjects);
		self.diagnostics.last_mut().unwrap()
	}

	fn push(&mut self, diagnostic: Diagnostic, site: ast::AnyNode<'a>, subjects: Vec<String>) {
		self.diagnostics.push(diagnostic);
		self.sites.push(Some((site, subjects)));
	}

	/// The names of the value of `expr`: its text, and what the names in it
	/// stand for. `port` with `inherit (cfg) port;` is also `cfg.port`.
	fn names_of(&self, expr: ast::Expr<'a>) -> Vec<String> {
		let mut out = Vec::new();
		self.name(expr, "", ALIASES, &mut out);
		out
	}

	/// The names of the set `expr` followed by `path`, and of its attribute
	/// `attr`, which an operation on the set needs.
	fn names_of_attr(&self, expr: ast::Expr<'a>, path: &str, attr: &str) -> Vec<String> {
		let mut out = Vec::new();
		for suffix in [path.to_owned(), format!("{path}.{attr}")] {
			self.name(expr, &suffix, ALIASES, &mut out);
		}
		out
	}

	/// Add the names of `expr` followed by the attributes `suffix`.
	fn name(&self, expr: ast::Expr<'a>, suffix: &str, depth: u32, out: &mut Vec<String>) {
		let (base, suffix) = match strip_parens(expr) {
			ast::Expr::Select(select) => match (select.expr(), select.attrpath()) {
				(Some(base), Some(path)) => (
					strip_parens(base),
					format!(".{}{suffix}", squeezed(path.text())),
				),
				_ => return,
			},
			other => (other, suffix.to_owned()),
		};
		out.push(format!("{}{suffix}", squeezed(base.text())));
		if let ast::Expr::Ident(ident) = base {
			self.alias(ident, &suffix, depth, out);
		}
	}

	/// Add the names of what `ident` stands for.
	fn alias(&self, ident: ast::Ident<'a>, suffix: &str, depth: u32, out: &mut Vec<String>) {
		if depth == 0 {
			return;
		}
		let suffixed = format!(".{}{suffix}", ident.text());
		match self.resolutions.get(&ident.id()) {
			Some(Resolution::Lexical(def)) => {
				if let Some(inherit) = self.scopes.defs[*def].entry.cast::<ast::Inherit>() {
					match inherit.from().and_then(|from| from.expr()) {
						Some(from) => self.name(from, &suffixed, depth - 1, out),
						None => {
							for attr in inherit.attrs() {
								if let ast::Attr::Ident(outer) = attr
									&& outer.text() == ident.text()
								{
									self.alias(outer, suffix, depth - 1, out);
								}
							}
						}
					}
				} else if let Some(value) = self.definition(*def)
					&& matches!(
						strip_parens(value),
						ast::Expr::Ident(_) | ast::Expr::Select(_)
					) {
					self.name(value, suffix, depth - 1, out);
				}
			}
			Some(Resolution::With(withs)) => {
				for with in withs {
					if let Some(set) = self.scopes.with_node(*with).and_then(|w| w.namespace()) {
						self.name(set, &suffixed, depth - 1, out);
					}
				}
			}
			_ => {}
		}
	}

	/// The value of a binding `name = value;`.
	fn definition(&self, def: DefId) -> Option<ast::Expr<'a>> {
		let binding = self.scopes.defs[def].entry.cast::<ast::AttrpathValue>()?;
		(binding.attrpath()?.attrs().count() == 1).then(|| binding.value())?
	}

	/// Whether `condition` tests one of `subjects`: `s ? a`, `s == null`,
	/// `s != null`, or a call about `s`. Comparing `s` with something unknown
	/// does not make code that fails for `s` safe, so it counts only when the
	/// result is certain.
	fn tests(&self, condition: ast::Expr<'a>, subjects: &[String], test: Test, depth: u32) -> bool {
		let either = |a: Option<ast::Expr<'a>>, b: Option<ast::Expr<'a>>| {
			[a, b]
				.into_iter()
				.flatten()
				.any(|e| self.tests(e, subjects, test, depth))
		};
		match strip_parens(condition) {
			ast::Expr::BinOp(op)
				if matches!(
					op.operator(),
					Some(BinOpKind::And | BinOpKind::Or | BinOpKind::Implication)
				) =>
			{
				return either(op.lhs(), op.rhs());
			}
			ast::Expr::UnaryOp(op) if op.operator() == Some(UnaryOpKind::Invert) => {
				return either(op.expr(), None);
			}
			// A condition with a name: `let hasPort = cfg.port != null;`.
			ast::Expr::Ident(ident) if depth > 0 => {
				return match self.resolutions.get(&ident.id()) {
					Some(Resolution::Lexical(def)) => self
						.definition(*def)
						.is_some_and(|value| self.tests(value, subjects, test, depth - 1)),
					_ => false,
				};
			}
			_ => {}
		}
		let about = |expr: Option<ast::Expr<'a>>| {
			expr.is_some_and(|expr| {
				self.names_of(expr)
					.iter()
					.any(|name| subjects.iter().any(|subject| related(name, subject)))
			})
		};
		condition
			.descendants()
			.any(|node| match node.cast::<ast::Expr>() {
				Some(ast::Expr::HasAttr(has)) => about(has.expr()),
				Some(ast::Expr::BinOp(op)) => {
					matches!(op.operator(), Some(BinOpKind::Equal | BinOpKind::NotEqual))
						&& (about(op.lhs()) && (test.certain || is_literal(op.rhs()))
							|| about(op.rhs()) && (test.certain || is_literal(op.lhs())))
				}
				Some(ast::Expr::Apply(apply)) => {
					(!test.argument || is_predicate(call(apply).0)) && about(apply.argument())
				}
				_ => false,
			})
	}

	/// Whether evaluation reaches `child` in `parent`: `None` if nothing in
	/// `parent` stands in its way.
	fn step(
		&self,
		eval: &mut Eval<'a, '_>,
		parent: ast::Expr<'a>,
		child: ast::AnyNode<'a>,
		subjects: &[String],
	) -> Option<Reach> {
		let is = |expr: Option<ast::Expr<'a>>| expr.is_some_and(|e| e.id() == child.id());
		let env = self.envs.get(&parent.id()).copied();
		let mut truth = |condition| {
			eval.refuel(FUEL);
			env.and_then(|env| eval.truth(condition, env))
		};
		// The condition, and the value of it that lets evaluation through.
		let (condition, allowed) = match parent {
			ast::Expr::IfElse(e) if is(e.body()) => (e.condition()?, true),
			ast::Expr::IfElse(e) if is(e.else_body()) => (e.condition()?, false),
			ast::Expr::Assert(e) if is(e.body()) => (e.condition()?, true),
			ast::Expr::BinOp(op) if is(op.rhs()) => match op.operator()? {
				kind @ (BinOpKind::And | BinOpKind::Or | BinOpKind::Implication) => {
					(op.lhs()?, !short_circuit(kind).0)
				}
				_ => return None,
			},
			ast::Expr::Apply(apply) if is(apply.argument()) => {
				let (function, arguments) = call(apply);
				for argument in arguments.into_iter().filter(|a| a.id() != child.id()) {
					let value = truth(argument);
					let test = Test {
						argument: true,
						certain: value.is_some(),
					};
					let tested = self.tests(argument, subjects, test, ALIASES);
					if value == Some(false) {
						return Some(if tested && is_conditional(function) {
							Reach::Dead
						} else {
							Reach::Off(argument.text().to_owned())
						});
					}
					if tested && value.is_none() {
						return Some(Reach::Guarded(argument.text().to_owned()));
					}
				}
				return None;
			}
			_ => return None,
		};
		let value = truth(condition);
		let test = Test {
			argument: false,
			certain: value.is_some(),
		};
		let tested = self.tests(condition, subjects, test, ALIASES);
		match value {
			Some(value) if value == allowed => None,
			Some(_) if tested => Some(Reach::Dead),
			Some(_) => Some(Reach::Off(condition.text().to_owned())),
			None if tested => Some(Reach::Guarded(condition.text().to_owned())),
			None => None,
		}
	}

	/// Whether evaluation reaches `site`, as the conditions around it and
	/// around the uses of the `let` bindings it is in decide.
	fn reach(
		&self,
		eval: &mut Eval<'a, '_>,
		site: ast::AnyNode<'a>,
		subjects: &[String],
		bindings: &mut HashMap<DefId, Option<Reach>>,
	) -> Reach {
		let mut weak = None;
		let mut child = site;
		while let Some(parent) = child.parent() {
			if let Some(expr) = parent.cast::<ast::Expr>() {
				match self.step(eval, expr, child, subjects) {
					Some(Reach::Dead) => return Reach::Dead,
					found => weak = weak.or(found),
				}
			} else if let Some(defs) = self.bound.get(&parent.id())
				&& child.cast::<ast::Attrpath>().is_none()
			{
				// A name in `inherit` is one binding; the set it is read from
				// is part of all of them.
				let own = |def: &&DefId| self.scopes.defs[**def].range == child.text_range();
				let defs: Vec<DefId> = match defs.iter().find(own) {
					Some(def) => vec![*def],
					None => defs.clone(),
				};
				let mut reaches = Vec::new();
				for def in defs {
					reaches.extend(self.uses_reach(eval, def, subjects, bindings));
				}
				let all_dead =
					!reaches.is_empty() && reaches.iter().all(|r| matches!(r, Reach::Dead));
				if all_dead {
					return Reach::Dead;
				}
				let live = reaches.is_empty() || reaches.iter().any(|r| matches!(r, Reach::Live));
				let uses = if live {
					Reach::Live
				} else {
					reaches
						.into_iter()
						.find(|r| !matches!(r, Reach::Dead))
						.unwrap_or(Reach::Live)
				};
				return weak.unwrap_or(uses);
			}
			child = parent;
		}
		weak.unwrap_or(Reach::Live)
	}

	/// Whether evaluation reaches a `let` binding through any of its uses;
	/// `None` for one that is being followed already.
	fn uses_reach(
		&self,
		eval: &mut Eval<'a, '_>,
		def: DefId,
		subjects: &[String],
		bindings: &mut HashMap<DefId, Option<Reach>>,
	) -> Option<Reach> {
		if let Some(known) = bindings.get(&def) {
			return known.clone();
		}
		bindings.insert(def, None);
		let mut best = None;
		for site in self.uses.get(&def).into_iter().flatten() {
			let reach = self.reach(eval, *site, subjects, bindings);
			match (&reach, &best) {
				(Reach::Live, _) => {
					best = Some(reach);
					break;
				}
				(_, None | Some(Reach::Dead)) => best = Some(reach),
				_ => {}
			}
		}
		let best = best.unwrap_or_else(|| Reach::Unused(self.scopes.defs[def].name.clone()));
		bindings.insert(def, Some(best.clone()));
		Some(best)
	}

	/// An operand that must have one kind of value.
	fn operand(
		&mut self,
		eval: &mut Eval<'a, '_>,
		expr: ast::Expr<'a>,
		env: EnvId,
		wanted: &str,
		accept: fn(&Value<'a>) -> bool,
		context: &str,
	) {
		let value = self.value(eval, expr, env);
		if let Some(kind) = value.describe()
			&& !accept(&value)
		{
			self.error(
				&expr,
				self.names_of(expr),
				"invalid-operand",
				format!(
					"{context} must be {wanted}, but `{}` is {kind}",
					snippet(expr.text())
				),
			);
		}
	}

	fn select(&mut self, eval: &mut Eval<'a, '_>, select: ast::Select<'a>, env: EnvId) {
		if select.or_token().is_some() {
			return;
		}
		let (Some(base), Some(path)) = (select.expr(), select.attrpath()) else {
			return;
		};
		let mut value = self.value(eval, base, env);
		let mut selected = base.text().to_owned();
		let mut suffix = String::new();
		for attr in path.attrs() {
			let Some(name) = static_attr(&attr) else {
				return;
			};
			match value {
				Value::Set(set) => {
					let data = eval.set(set);
					match data.fields.get(&name) {
						Some(field) => {
							let thunk = field.thunk;
							eval.refuel(FUEL);
							value = eval.force(thunk);
						}
						None if data.complete => {
							let suggestion = closest(&name, data.fields.keys().map(String::as_str))
								.map(str::to_owned);
							let known: Vec<_> = data.fields.keys().take(12).cloned().collect();
							let diagnostic = self.error(
								&attr,
								self.names_of_attr(base, &suffix, &name),
								"missing-attribute",
								format!(
									"attribute `{name}` is missing from `{}`, whose attributes are all known",
									snippet(&selected)
								),
							);
							match suggestion {
								Some(similar) => {
									diagnostic.notes.push(format!("did you mean `{similar}`?"));
									let edit = crate::diag::Edit {
										range: range(&attr),
										text: similar,
									};
									diagnostic.fix = Some(crate::diag::Fix {
										title: "use the similar attribute".to_owned(),
										edits: vec![edit],
									});
								}
								None => diagnostic.notes.push(format!(
									"its attributes are: {}{}",
									known.join(", "),
									if data_len(eval, set) > known.len() {
										", ..."
									} else {
										""
									}
								)),
							}
							return;
						}
						None => return,
					}
				}
				Value::Unknown => return,
				other => {
					let kind = other.describe().unwrap_or("not a set");
					self.error(
						&attr,
						self.names_of_attr(base, &suffix, &name),
						"select-non-set",
						format!(
							"attribute `{name}` cannot be selected from `{}`, which is {kind}",
							snippet(&selected)
						),
					);
					return;
				}
			}
			selected.push('.');
			selected.push_str(attr.text());
			suffix.push('.');
			suffix.push_str(attr.text());
		}
	}

	fn apply(&mut self, eval: &mut Eval<'a, '_>, apply: ast::Apply<'a>, env: EnvId) {
		let (Some(function), Some(argument)) = (apply.lambda(), apply.argument()) else {
			return;
		};
		let callee = self.value(eval, function, env);
		match &callee {
			Value::Set(set) => {
				let data = eval.set(*set);
				if data.complete && !data.fields.contains_key("__functor") {
					self.error(
						&function,
						self.names_of(function),
						"not-a-function",
						format!(
							"`{}` is a set without `__functor`, so it cannot be called",
							snippet(function.text())
						),
					);
				}
			}
			Value::Lambda(lambda, _) => {
				let Some(ast::Param::Pattern(pattern)) = lambda.param() else {
					return;
				};
				let lambda = *lambda;
				let arg = self.value(eval, argument, env);
				let set = match arg {
					Value::Set(set) => set,
					Value::Unknown => return,
					other => {
						let kind = other.describe().unwrap_or("not a set");
						self.error(
							&argument,
							self.names_of(argument),
							"invalid-argument",
							format!(
								"the function takes a set of arguments, but `{}` is {kind}",
								snippet(argument.text())
							),
						);
						return;
					}
				};
				let data = eval.set(set).clone();
				let formals: Vec<(String, bool)> = pattern
					.pat_entries()
					.filter_map(|entry| {
						Some((entry.ident()?.text().to_owned(), entry.default().is_some()))
					})
					.collect();
				let accepted: Vec<&str> = formals.iter().map(|(name, _)| name.as_str()).collect();
				let defined = eval
					.loc(&lambda)
					.map(|loc| {
						let file = eval.db.file(loc.file);
						let (line, column) = file.line_col(usize::from(loc.range.start()));
						format!(
							"the function is defined at {}:{line}:{column}",
							file.display()
						)
					})
					.unwrap_or_default();
				if pattern.ellipsis_token().is_none() {
					for (name, field) in &data.fields {
						if accepted.contains(&name.as_str()) {
							continue;
						}
						let here = field
							.loc
							.filter(|loc| Some(loc.file) == eval.db.file_of(apply.tree()))
							.map(|loc| usize::from(loc.range.start())..usize::from(loc.range.end()))
							.unwrap_or_else(|| range(&argument));
						let mut diagnostic = Diagnostic::new(
							here,
							Severity::Error,
							"unexpected-argument",
							format!(
								"the function is called with argument `{name}`, which it does not accept"
							),
						)
						.note(format!("it accepts: {}", accepted.join(", ")));
						if let Some(similar) = closest(name, accepted.iter().copied()) {
							diagnostic = diagnostic.note(format!("did you mean `{similar}`?"));
						}
						if !defined.is_empty() {
							diagnostic = diagnostic.note(defined.clone());
						}
						let subjects = [self.names_of(argument), self.names_of(function)].concat();
						self.push(diagnostic, argument.any(), subjects);
					}
				}
				if data.complete {
					for (name, has_default) in &formals {
						if *has_default || data.fields.contains_key(name) {
							continue;
						}
						let mut diagnostic = Diagnostic::new(
							range(&argument),
							Severity::Error,
							"missing-argument",
							format!(
								"the function is called without its required argument `{name}`"
							),
						);
						if !defined.is_empty() {
							diagnostic = diagnostic.note(defined.clone());
						}
						let subjects = [self.names_of(argument), self.names_of(function)].concat();
						self.push(diagnostic, argument.any(), subjects);
					}
				}
			}
			Value::Builtin(_) | Value::Unknown => {}
			other => {
				let kind = other.describe().unwrap_or("not a function");
				self.error(
					&function,
					self.names_of(function),
					"not-a-function",
					format!(
						"`{}` is {kind}, so it cannot be called",
						snippet(function.text())
					),
				);
			}
		}
	}

	fn bin_op(&mut self, eval: &mut Eval<'a, '_>, op: ast::BinOp<'a>, env: EnvId) {
		let (Some(lhs), Some(rhs), Some(kind)) = (op.lhs(), op.rhs(), op.operator()) else {
			return;
		};
		match kind {
			BinOpKind::Add => {
				let left = self.value(eval, lhs, env);
				let right = self.value(eval, rhs, env);
				let (Some(left_kind), Some(right_kind)) = (left.describe(), right.describe())
				else {
					return;
				};
				let invalid = if left.is_number() {
					!right.is_number()
				} else if matches!(left, Value::Path(_)) {
					coercible(eval, &right) == Some(false)
				} else {
					coercible(eval, &left) == Some(false) || coercible(eval, &right) == Some(false)
				};
				if invalid {
					self.error(
						&op,
						[self.names_of(lhs), self.names_of(rhs)].concat(),
						"invalid-operand",
						format!(
							"`+` cannot add {right_kind} to {left_kind}: `{}` + `{}`",
							snippet(lhs.text()),
							snippet(rhs.text())
						),
					);
				}
			}
			BinOpKind::Sub | BinOpKind::Mul | BinOpKind::Div => {
				let symbol = match kind {
					BinOpKind::Sub => "`-`",
					BinOpKind::Mul => "`*`",
					_ => "`/`",
				};
				let context = format!("an operand of {symbol}");
				self.operand(eval, lhs, env, "a number", Value::is_number, &context);
				self.operand(eval, rhs, env, "a number", Value::is_number, &context);
			}
			BinOpKind::Concat => {
				let accept: fn(&Value<'a>) -> bool = |v| matches!(v, Value::List);
				self.operand(eval, lhs, env, "a list", accept, "an operand of `++`");
				self.operand(eval, rhs, env, "a list", accept, "an operand of `++`");
			}
			BinOpKind::Update => {
				let accept: fn(&Value<'a>) -> bool = |v| matches!(v, Value::Set(_));
				self.operand(eval, lhs, env, "a set", accept, "an operand of `//`");
				self.operand(eval, rhs, env, "a set", accept, "an operand of `//`");
			}
			BinOpKind::And | BinOpKind::Or | BinOpKind::Implication => {
				let accept: fn(&Value<'a>) -> bool = |v| matches!(v, Value::Bool(_));
				let context = match kind {
					BinOpKind::And => "an operand of `&&`",
					BinOpKind::Or => "an operand of `||`",
					_ => "an operand of `->`",
				};
				self.operand(eval, lhs, env, "a Boolean", accept, context);
				self.operand(eval, rhs, env, "a Boolean", accept, context);
			}
			_ => {}
		}
	}

	fn interpolations(&mut self, eval: &mut Eval<'a, '_>, node: ast::AnyNode<'a>, env: EnvId) {
		for expr in interpolations(node) {
			let value = self.value(eval, expr, env);
			if coercible(eval, &value) == Some(false) {
				let kind = value.describe().unwrap_or("this value");
				self.error(
					&expr,
					self.names_of(expr),
					"invalid-interpolation",
					format!(
						"`{}` is {kind}, which cannot be interpolated into a string",
						snippet(expr.text())
					),
				);
			}
		}
	}

	fn inherit(&mut self, eval: &mut Eval<'a, '_>, inherit: ast::Inherit<'a>, env: EnvId) {
		let Some(from) = inherit.from().and_then(|f| f.expr()) else {
			return;
		};
		let value = self.value(eval, from, env);
		match value {
			Value::Set(set) => {
				let data = eval.set(set).clone();
				if !data.complete {
					return;
				}
				for attr in inherit.attrs() {
					let Some(name) = static_attr(&attr) else {
						continue;
					};
					if data.fields.contains_key(&name) {
						continue;
					}
					let suggestion =
						closest(&name, data.fields.keys().map(String::as_str)).map(str::to_owned);
					let diagnostic = self.error(
						&attr,
						self.names_of_attr(from, "", &name),
						"missing-attribute",
						format!(
							"`inherit` reads attribute `{name}`, which is missing from `{}`, whose attributes are all known",
							snippet(from.text())
						),
					);
					if let Some(similar) = suggestion {
						diagnostic.notes.push(format!("did you mean `{similar}`?"));
					}
				}
			}
			Value::Unknown => {}
			other => {
				let kind = other.describe().unwrap_or("not a set");
				self.error(
					&from,
					self.names_of(from),
					"select-non-set",
					format!(
						"`inherit` reads attributes from `{}`, which is {kind}",
						snippet(from.text())
					),
				);
			}
		}
	}

	fn visit(&mut self, eval: &mut Eval<'a, '_>, node: ast::AnyNode<'a>, env: EnvId) {
		if let Some(inherit) = node.cast::<ast::Inherit>() {
			self.inherit(eval, inherit, env);
			return;
		}
		let Some(expr) = node.cast::<ast::Expr>() else {
			return;
		};
		match expr {
			ast::Expr::Select(select) => self.select(eval, select, env),
			ast::Expr::Apply(apply) => self.apply(eval, apply, env),
			ast::Expr::BinOp(op) => self.bin_op(eval, op, env),
			ast::Expr::UnaryOp(op) => {
				let Some(operand) = op.expr() else { return };
				match op.operator() {
					Some(UnaryOpKind::Invert) => self.operand(
						eval,
						operand,
						env,
						"a Boolean",
						|v| matches!(v, Value::Bool(_)),
						"the operand of `!`",
					),
					Some(UnaryOpKind::Negate) => self.operand(
						eval,
						operand,
						env,
						"a number",
						Value::is_number,
						"the operand of `-`",
					),
					None => {}
				}
			}
			ast::Expr::IfElse(if_else) => {
				if let Some(condition) = if_else.condition() {
					self.operand(
						eval,
						condition,
						env,
						"a Boolean",
						|v| matches!(v, Value::Bool(_)),
						"the condition of `if`",
					);
				}
			}
			ast::Expr::Assert(assert) => {
				if let Some(condition) = assert.condition() {
					self.operand(
						eval,
						condition,
						env,
						"a Boolean",
						|v| matches!(v, Value::Bool(_)),
						"the condition of `assert`",
					);
				}
			}
			ast::Expr::Str(_)
			| ast::Expr::PathAbs(_)
			| ast::Expr::PathRel(_)
			| ast::Expr::PathHome(_) => self.interpolations(eval, expr.any(), env),
			_ => {}
		}
	}
}

fn data_len(eval: &Eval<'_, '_>, set: crate::eval::SetId) -> usize {
	eval.set(set).fields.len()
}

/// The static checks of one parsed file.
pub fn check<'a>(db: &Db<'a>, file: FileId, scopes: &Scopes<'a>) -> Vec<Diagnostic> {
	let mut resolutions = HashMap::new();
	let mut uses: HashMap<DefId, Vec<ast::AnyNode<'a>>> = HashMap::new();
	for reference in &scopes.refs {
		resolutions.insert(reference.ident.id(), &reference.resolution);
		if let Resolution::Lexical(def) = reference.resolution {
			uses.entry(def).or_default().push(reference.ident.any());
		}
	}
	let mut bound: HashMap<u32, Vec<DefId>> = HashMap::new();
	for (id, def) in scopes.defs.iter().enumerate() {
		if def.kind == DefKind::Let {
			bound.entry(def.entry.id()).or_default().push(id);
		}
	}
	let mut checker = Checker {
		diagnostics: Vec::new(),
		sites: Vec::new(),
		scopes,
		envs: HashMap::new(),
		resolutions,
		uses,
		bound,
	};
	for reference in &scopes.refs {
		if reference.resolution == Resolution::Unbound {
			// The compiler rejects the whole file, whichever branch the
			// name is in.
			checker.diagnostics.push(Diagnostic::new(
				range(&reference.ident),
				Severity::Error,
				"undefined-variable",
				format!(
					"undefined variable `{}`: no binding, builtin or `with` in scope supplies it",
					reference.name
				),
			));
			checker.sites.push(None);
		}
	}
	let Some(tree) = db.file(file).tree else {
		return checker.diagnostics;
	};
	let mut eval = Eval::new(db, false);
	walk(&mut eval, tree.expr(), ROOT, &mut |eval, node, env| {
		if matches!(
			node.cast::<ast::Expr>(),
			Some(
				ast::Expr::IfElse(_)
					| ast::Expr::Assert(_)
					| ast::Expr::BinOp(_)
					| ast::Expr::Apply(_)
			)
		) {
			checker.envs.insert(node.id(), env);
		}
		checker.visit(eval, node, env);
		true
	});
	let diagnostics = std::mem::take(&mut checker.diagnostics);
	let sites = std::mem::take(&mut checker.sites);
	diagnostics
		.into_iter()
		.zip(sites)
		.filter_map(|(mut diagnostic, site)| {
			let Some((node, subjects)) = site else {
				return Some(diagnostic);
			};
			let condition = match checker.reach(&mut eval, node, &subjects, &mut HashMap::new()) {
				Reach::Live => return Some(diagnostic),
				Reach::Dead => return None,
				Reach::Guarded(condition) => format!(
					"it fails only if `{}` lets evaluation get here, which the analysis cannot tell",
					snippet(&condition)
				),
				Reach::Off(condition) => format!(
					"it is not evaluated as long as `{}` has the value it has now",
					snippet(&condition)
				),
				Reach::Unused(name) => {
					format!("it is not evaluated: the `let` binding `{name}` has no use")
				}
			};
			diagnostic.severity = Severity::Warning;
			diagnostic.notes.insert(0, condition);
			Some(diagnostic)
		})
		.collect()
}
