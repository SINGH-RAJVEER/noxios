//! Optional static checking: shape errors that are certain whenever the
//! code in question is evaluated, found before the branch that holds them
//! runs.
//!
//! Every check works on strict answers of the abstract evaluator, so it
//! reports only what holds in every evaluation. Function arguments, `with`
//! lookups and the results of builtins are unknown, and unknown values never
//! produce a diagnostic.

use noxi_eval::syntax::ast::{self, AstNode, BinOpKind, UnaryOpKind};

use crate::db::{Db, FileId};
use crate::diag::{Diagnostic, Severity, closest, snippet};
use crate::eval::{EnvId, Eval, ROOT, Value};
use crate::scope::{Resolution, Scopes, interpolations, static_attr};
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

struct Checker<'s, 'a> {
	diagnostics: Vec<Diagnostic>,
	scopes: &'s Scopes<'a>,
}

impl<'a> Checker<'_, 'a> {
	fn value(&self, eval: &mut Eval<'a, '_>, expr: ast::Expr<'a>, env: EnvId) -> Value<'a> {
		eval.refuel(FUEL);
		eval.eval(expr, env)
	}

	fn error(
		&mut self,
		node: &impl AstNode<'a>,
		code: &'static str,
		message: String,
	) -> &mut Diagnostic {
		self.diagnostics
			.push(Diagnostic::new(range(node), Severity::Error, code, message));
		self.diagnostics.last_mut().unwrap()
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
						self.diagnostics.push(diagnostic);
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
						self.diagnostics.push(diagnostic);
					}
				}
			}
			Value::Builtin(_) | Value::Unknown => {}
			other => {
				let kind = other.describe().unwrap_or("not a function");
				self.error(
					&function,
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
				let accept: fn(&Value<'a>) -> bool = |v| matches!(v, Value::Bool);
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
						|v| matches!(v, Value::Bool),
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
						|v| matches!(v, Value::Bool),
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
						|v| matches!(v, Value::Bool),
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
		let _ = self.scopes;
	}
}

fn data_len(eval: &Eval<'_, '_>, set: crate::eval::SetId) -> usize {
	eval.set(set).fields.len()
}

/// The static checks of one parsed file.
pub fn check<'a>(db: &Db<'a>, file: FileId, scopes: &Scopes<'a>) -> Vec<Diagnostic> {
	let mut checker = Checker {
		diagnostics: Vec::new(),
		scopes,
	};
	for reference in &scopes.refs {
		if reference.resolution == Resolution::Unbound {
			checker.error(
				&reference.ident,
				"undefined-variable",
				format!(
					"undefined variable `{}`: no binding, builtin or `with` in scope supplies it",
					reference.name
				),
			);
		}
	}
	let Some(tree) = db.file(file).tree else {
		return checker.diagnostics;
	};
	let mut eval = Eval::new(db, false);
	walk(&mut eval, tree.expr(), ROOT, &mut |eval, node, env| {
		checker.visit(eval, node, env);
		true
	});
	checker.diagnostics
}
