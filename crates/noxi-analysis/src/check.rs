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
//! error. After the walk each finding is followed outwards by [`Reacher`],
//! which decides whether it is dropped or becomes a warning.
//!
//! The body of a function is checked with unknown arguments, and again for
//! each call whose arguments are known, also if the function is in a file that
//! this one imports. What fails only for those arguments is reported at the
//! call; a fault that the other file has by itself is not, nor is one that
//! only a part of what a function of another file returns has.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use noxi_eval::syntax::ast::{self, AstNode, BinOpKind, UnaryOpKind};

use crate::db::{Db, FileId};
use crate::diag::{Diagnostic, Severity, closest, snippet};
use crate::eval::{EnvId, Eval, ROOT, SetId, Value, strip_parens};
use crate::guard::{Envs, Frame, Names, Subject, Subjects};
use crate::reach::{Body, Level, Reacher};
use crate::scope::{
	Resolution, Scopes, call, interpolations, static_attr, top_of_call, whole_call,
};
use crate::supply::{Supplier, Supply};
use crate::walk::walk;

/// Evaluation steps for each checked expression.
const FUEL: u64 = 20_000;

/// How many calls deep the bodies of functions are checked.
const CALLS: usize = 3;

/// How many files an imported file is checked with by itself.
const IMPORTS: usize = 2;

/// How much code, in bytes, the checks of function bodies in one file read.
const BODIES: usize = 4 << 20;

/// The same for the bodies of functions in other files, which must not use up
/// what the functions of the file need.
const IMPORTED_BODIES: usize = 1 << 20;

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

/// A fault that evaluating some code always has.
struct Finding<'a> {
	diagnostic: Diagnostic,
	/// Where it is; `None` if the file fails whatever is evaluated.
	site: Option<ast::AnyNode<'a>>,
	/// The values it is about.
	about: Vec<Subject<'a>>,
	/// The names of the values it is about around the call that causes it.
	outside: Subjects,
	/// The fault itself and where it is, if a call causes it.
	inner: Option<(String, String)>,
	/// The code whose evaluation fails, unless only an attribute of it does.
	fails: Option<ast::AnyNode<'a>>,
}

/// What tells one fault of a file from another.
type Key = (usize, usize, &'static str);

struct Checker<'a> {
	file: FileId,
	/// The file of the code that is walked now.
	here: FileId,
	/// How many files deep the faults of an imported file by itself are looked
	/// for, which tells them from those of a call.
	depth: usize,
	/// The faults that imported files have by themselves.
	imported: HashMap<FileId, Rc<HashSet<Key>>>,
	names: Rc<Names<'a>>,
	reacher: Reacher<'a>,
	supply: Supply,
	findings: Vec<Finding<'a>>,
	envs: Envs,
	/// The calls visited, to check the functions with their arguments.
	calls: Vec<(ast::Apply<'a>, EnvId)>,
	/// The node whose evaluation fails for a fault found now.
	current: Option<ast::AnyNode<'a>>,
	/// The faults that do not depend on the arguments of a call.
	unconditional: HashSet<Key>,
	/// The calls reported.
	failing: HashSet<u32>,
	/// The functions whose bodies are being checked.
	entered: Vec<(FileId, u32)>,
	/// How many of them may be entered at once.
	limit: usize,
	/// How much more code the checks of function bodies may read.
	bodies: usize,
	/// The same for functions of other files.
	imported_bodies: usize,
}

impl<'a> Checker<'a> {
	fn value(&self, eval: &mut Eval<'a, '_>, expr: ast::Expr<'a>, env: EnvId) -> Value<'a> {
		eval.refuel(FUEL);
		eval.eval(expr, env)
	}

	/// Report an error at `node` about the values named `subjects`.
	fn error(
		&mut self,
		node: &impl AstNode<'a>,
		about: Vec<Subject<'a>>,
		code: &'static str,
		message: String,
	) -> &mut Diagnostic {
		let diagnostic = Diagnostic::new(range(node), Severity::Error, code, message);
		self.push(diagnostic, node.any(), about);
		&mut self.findings.last_mut().unwrap().diagnostic
	}

	fn push(&mut self, diagnostic: Diagnostic, site: ast::AnyNode<'a>, about: Vec<Subject<'a>>) {
		self.findings.push(Finding {
			diagnostic,
			site: Some(site),
			about,
			outside: Vec::new(),
			inner: None,
			fails: self.current,
		});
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
				vec![Subject::new(expr, "")],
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
								vec![Subject::new(base, format!("{suffix}.{name}"))],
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
						vec![
							Subject::new(base, suffix.clone()),
							Subject::new(base, format!("{suffix}.{name}")),
						],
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
						vec![Subject::new(function, "")],
						"not-a-function",
						format!(
							"`{}` is a set without `__functor`, so it cannot be called",
							snippet(function.text())
						),
					);
				}
			}
			Value::Lambda(lambda, _) => {
				if !matches!(lambda.param(), Some(ast::Param::Pattern(_))) {
					return;
				}
				let lambda = *lambda;
				let arg = self.value(eval, argument, env);
				let set = match arg {
					Value::Set(set) => set,
					Value::Unknown => return,
					other => {
						let kind = other.describe().unwrap_or("not a set");
						self.error(
							&argument,
							vec![Subject::new(argument, "")],
							"invalid-argument",
							format!(
								"the function takes a set of arguments, but `{}` is {kind}",
								snippet(argument.text())
							),
						);
						return;
					}
				};
				let formals = self.unexpected(eval, apply, lambda, set, None);
				let data = eval.set(set).clone();
				let defined = defined_at(eval, lambda);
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
						if let Some(defined) = &defined {
							diagnostic = diagnostic.note(defined.clone());
						}
						let about = vec![
							Subject::new(argument, format!(".{name}")),
							Subject::new(function, ""),
						];
						self.push(diagnostic, argument.any(), about);
					}
				}
			}
			Value::Unknown => self.call_package(eval, apply, env),
			Value::Builtin(..) => {}
			other => {
				let kind = other.describe().unwrap_or("not a function");
				self.error(
					&function,
					vec![Subject::new(function, "")],
					"not-a-function",
					format!(
						"`{}` is {kind}, so it cannot be called",
						snippet(function.text())
					),
				);
			}
		}
	}

	/// Report the arguments in `set` that `lambda` does not accept. Returns
	/// its formals, and whether each has a default.
	fn unexpected(
		&mut self,
		eval: &mut Eval<'a, '_>,
		apply: ast::Apply<'a>,
		lambda: ast::Lambda<'a>,
		set: SetId,
		reason: Option<&str>,
	) -> Vec<(String, bool)> {
		let (Some(function), Some(argument), Some(ast::Param::Pattern(pattern))) =
			(apply.lambda(), apply.argument(), lambda.param())
		else {
			return Vec::new();
		};
		let formals: Vec<(String, bool)> = pattern
			.pat_entries()
			.filter_map(|entry| Some((entry.ident()?.text().to_owned(), entry.default().is_some())))
			.collect();
		if pattern.ellipsis_token().is_some() {
			return formals;
		}
		let accepted: Vec<&str> = formals.iter().map(|(name, _)| name.as_str()).collect();
		let data = eval.set(set).clone();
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
				format!("the function is called with argument `{name}`, which it does not accept"),
			)
			.note(format!("it accepts: {}", accepted.join(", ")));
			if let Some(similar) = closest(name, accepted.iter().copied()) {
				diagnostic = diagnostic.note(format!("did you mean `{similar}`?"));
			}
			for note in defined_at(eval, lambda)
				.iter()
				.map(String::as_str)
				.chain(reason)
			{
				diagnostic = diagnostic.note(note);
			}
			let about = vec![
				Subject::new(argument, format!(".{name}")),
				Subject::new(function, ""),
			];
			self.push(diagnostic, argument.any(), about);
		}
		formals
	}

	/// `callPackage target { ... }` for a `callPackage` that the analysis does
	/// not know: whatever it adds, it passes the arguments of the call on.
	fn call_package(&mut self, eval: &mut Eval<'a, '_>, apply: ast::Apply<'a>, env: EnvId) {
		let (Some(ast::Expr::Apply(inner)), Some(argument)) =
			(apply.lambda().map(strip_parens), apply.argument())
		else {
			return;
		};
		let (Some(callee), Some(target)) = (inner.lambda(), inner.argument()) else {
			return;
		};
		if call(apply).0 != Some("callPackage")
			|| !matches!(self.value(eval, callee, env), Value::Unknown)
		{
			return;
		}
		let Value::Set(set) = self.value(eval, argument, env) else {
			return;
		};
		if eval.set(set).fields.is_empty() {
			return;
		}
		let function = match self.value(eval, target, env) {
			// Most calls are right, which the first lines of the file show.
			Value::Path(Some(path))
				if eval
					.db
					.takes(&path, eval.set(set).fields.keys().map(String::as_str)) =>
			{
				return;
			}
			Value::Path(Some(path)) => eval.import(&path),
			function => function,
		};
		if let Value::Lambda(lambda, _) = function {
			self.unexpected(
				eval,
				apply,
				lambda,
				set,
				Some("`callPackage` of Nixpkgs passes every argument of the call on"),
			);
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
						vec![Subject::new(lhs, ""), Subject::new(rhs, "")],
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
				let accept: fn(&Value<'a>) -> bool = |v| matches!(v, Value::List(_));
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
					vec![Subject::new(expr, "")],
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
						vec![Subject::new(from, format!(".{name}"))],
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
					vec![Subject::new(from, "")],
					"select-non-set",
					format!(
						"`inherit` reads attributes from `{}`, which is {kind}",
						snippet(from.text())
					),
				);
			}
		}
	}

	/// A name that only a `with` can supply, when no `with` does.
	fn ident(&mut self, ident: ast::Ident<'a>) {
		let names = self.names.clone();
		let Some(Resolution::With(scopes)) = names.resolution(&ident) else {
			return;
		};
		if self.supply.of(ident.text(), scopes) != Supplier::Missing {
			return;
		}
		let mut about = vec![Subject::new(ast::Expr::Ident(ident), "")];
		for scope in scopes {
			if let Some(set) = names
				.scopes
				.with_node(*scope)
				.and_then(|with| with.namespace())
			{
				about.push(Subject::new(set, format!(".{}", ident.text())));
			}
		}
		self.error(
			&ident,
			about,
			"undefined-variable",
			format!(
				"undefined variable `{}`: no binding or builtin supplies it, and no `with` set in scope has it; their attributes are all known",
				ident.text()
			),
		);
	}

	fn visit(&mut self, eval: &mut Eval<'a, '_>, node: ast::AnyNode<'a>, env: EnvId) {
		// The sets are those of every evaluation, not of one call.
		if self.entered.is_empty() {
			self.supply.visit(eval, node, env);
		}
		self.envs.visit(node, env);
		if let Some(inherit) = node.cast::<ast::Inherit>() {
			self.current = None;
			self.inherit(eval, inherit, env);
			return;
		}
		let Some(expr) = node.cast::<ast::Expr>() else {
			return;
		};
		self.current = Some(node);
		match expr {
			// Which `with` supplies a name is only known for the file itself.
			ast::Expr::Ident(ident) if self.here == self.file => self.ident(ident),
			ast::Expr::Select(select) => self.select(eval, select, env),
			ast::Expr::Apply(apply) => {
				self.apply(eval, apply, env);
				if top_of_call(apply).id() == apply.id() {
					self.calls.push((apply, env));
				}
			}
			ast::Expr::BinOp(_) | ast::Expr::UnaryOp(_) if eval.is_rebound(expr, env) => {}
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

/// Where a function is, as a note.
fn defined_at(eval: &Eval<'_, '_>, lambda: ast::Lambda<'_>) -> Option<String> {
	let file = eval.db.file(eval.db.file_of(lambda.tree())?);
	let (line, column) = file.line_col(usize::from(lambda.text_range().start()));
	Some(format!(
		"the function is defined at {}:{line}:{column}",
		file.display()
	))
}

fn data_len(eval: &Eval<'_, '_>, set: crate::eval::SetId) -> usize {
	eval.set(set).fields.len()
}

impl<'a> Checker<'a> {
	/// Check the bodies of the functions that `apply` calls with the
	/// arguments they get here: the first fault that the call always has, or
	/// else one that a part of its result has.
	fn call(
		&mut self,
		eval: &mut Eval<'a, '_>,
		frame: &Frame<'a>,
		apply: ast::Apply<'a>,
		env: EnvId,
	) -> Option<Finding<'a>> {
		let (function, arguments) = whole_call(apply);
		let mut callee = self.value(eval, function?, env);
		let arguments: Vec<_> = arguments
			.into_iter()
			.map(|argument| (argument, eval.expr_thunk(argument, env)))
			.collect();
		let mut rest = arguments.as_slice();
		// `import ./f.nix { ... }`
		while let (Value::Builtin("import", given), [(_, path), after @ ..]) = (&callee, rest)
			&& given.is_empty()
		{
			eval.refuel(FUEL);
			callee = eval.apply(callee, *path);
			rest = after;
		}
		let mut partial = None;
		while !rest.is_empty()
			&& let Value::Lambda(lambda, lambda_env) = callee
		{
			let Some(file) = eval.db.file_of(lambda.tree()) else {
				break;
			};
			let function = (file, lambda.id());
			if file != self.file && self.depth == 0
				|| self.entered.contains(&function)
				|| self.entered.len() >= self.limit
			{
				break;
			}
			let mut body = self
				.reacher
				.enter(eval, frame, (lambda, lambda_env), rest)?;
			let mut known = false;
			for (_, thunk) in &rest[..body.taken] {
				eval.refuel(FUEL);
				known |= !matches!(eval.force(*thunk), Value::Unknown);
			}
			let size = usize::from(body.expr.text_range().len());
			let left = if file == self.file {
				&mut self.bodies
			} else {
				&mut self.imported_bodies
			};
			if known && size <= *left {
				*left -= size;
				self.entered.push(function);
				let found = self.body(eval, &mut body);
				self.entered.pop();
				for (finding, always) in found {
					let finding = at_call(eval, apply, frame, &body, finding, always);
					if always {
						return Some(finding);
					}
					partial = partial.or(Some(finding));
				}
			}
			rest = &rest[body.taken..];
			callee = self.value(eval, body.expr, body.env);
		}
		partial
	}

	/// The faults of a function's body that evaluation reaches for the
	/// arguments of a call, and whether the call always has each of them.
	/// For a function of another file, only those that it always has.
	fn body(&mut self, eval: &mut Eval<'a, '_>, body: &mut Body<'a>) -> Vec<(Finding<'a>, bool)> {
		let findings = std::mem::take(&mut self.findings);
		let envs = std::mem::take(&mut self.envs);
		let calls = std::mem::take(&mut self.calls);
		let here = std::mem::replace(&mut self.here, body.file);
		let parts = body.defaults.iter().copied();
		for (expr, env) in parts.chain([(body.expr, body.env)]) {
			walk(eval, expr, env, &mut |eval, node, env| {
				self.visit(eval, node, env);
				true
			});
		}
		body.frame.envs = Rc::new(std::mem::replace(&mut self.envs, envs));
		self.here = here;
		let mut found = std::mem::replace(&mut self.findings, findings);
		for (apply, env) in std::mem::replace(&mut self.calls, calls) {
			found.extend(self.call(eval, &body.frame, apply, env));
		}
		let mut out = Vec::new();
		for finding in found {
			let Some(site) = finding.site else {
				continue;
			};
			let always = finding
				.fails
				.is_some_and(|node| self.reacher.is_forced(eval, &body.frame, node));
			// An attribute of what a library returns may be meant for other
			// arguments, and nothing here reads it. Most faults end here, so
			// this comes before the questions that take longer.
			if !always && body.file != self.file {
				continue;
			}
			if self.is_unconditional(eval, body.file, &key(&finding.diagnostic)) {
				continue;
			}
			// What a condition may prevent is not certain for this call.
			let subjects = finding.subjects(&body.frame);
			if self.reacher.reach(eval, &body.frame, site, &subjects).level > Level::Live {
				continue;
			}
			out.push((finding, always));
		}
		out
	}

	/// Whether `file` has a fault for any arguments of its functions.
	fn is_unconditional(&mut self, eval: &Eval<'a, '_>, file: FileId, key: &Key) -> bool {
		if file == self.file {
			return self.unconditional.contains(key);
		}
		if let Some(faults) = self.imported.get(&file) {
			return faults.contains(key);
		}
		let faults = self
			.reacher
			.names(eval, file)
			.map(|names| faults(eval.db, file, names, self.depth - 1).2)
			.unwrap_or_default()
			.iter()
			.map(|finding| self::key(&finding.diagnostic))
			.collect::<HashSet<_>>();
		let faults = Rc::new(faults);
		self.imported.insert(file, faults.clone());
		faults.contains(key)
	}
}

impl<'a> Finding<'a> {
	/// The names of the values it is about, in `frame` and around it.
	fn subjects(&self, frame: &Frame<'a>) -> Subjects {
		let mut names = frame.subjects(&self.about);
		names.extend(self.outside.iter().cloned());
		names
	}
}

/// What tells one fault from another.
fn key(diagnostic: &Diagnostic) -> Key {
	(
		diagnostic.range.start,
		diagnostic.range.end,
		diagnostic.code,
	)
}

/// A fault in the body of a function as one of the call that causes it.
fn at_call<'a>(
	eval: &Eval<'a, '_>,
	apply: ast::Apply<'a>,
	frame: &Frame<'a>,
	body: &Body<'a>,
	finding: Finding<'a>,
	always: bool,
) -> Finding<'a> {
	// A fault that a call in the body causes is in another function.
	let (fault, place) = finding.inner.clone().unwrap_or_else(|| {
		let file = eval.db.file(body.file);
		let (line, column) = file.line_col(finding.diagnostic.range.start);
		(
			finding.diagnostic.message.clone(),
			format!("{}:{line}:{column}", file.display()),
		)
	});
	let (severity, what) = if always {
		(Severity::Error, "this call fails in the function")
	} else {
		(
			Severity::Warning,
			"a part of what this call returns fails when it is evaluated",
		)
	};
	let mut diagnostic = Diagnostic::new(
		range(&apply),
		severity,
		finding.diagnostic.code,
		format!("{what}: {fault}"),
	);
	if finding.inner.is_none() {
		diagnostic = diagnostic.note(format!("with these arguments, the fault is at {place}"));
	}
	diagnostic
		.notes
		.extend(finding.diagnostic.notes.iter().cloned());
	let outside = finding.subjects(&body.frame);
	// Without a name for the value here, a test of an argument may be one of
	// the value.
	let about = if outside.iter().any(|(id, _)| *id == frame.id) {
		Vec::new()
	} else {
		let arguments = whole_call(apply).1;
		arguments
			.into_iter()
			.map(|argument| Subject::new(argument, ""))
			.collect()
	};
	Finding {
		diagnostic,
		site: Some(apply.any()),
		about,
		outside,
		inner: Some((fault, place)),
		fails: always.then(|| apply.any()),
	}
}

/// The faults of a file, before it is known which code is evaluated.
fn faults<'a, 'd>(
	db: &'d Db<'a>,
	file: FileId,
	names: Rc<Names<'a>>,
	depth: usize,
) -> (Checker<'a>, Eval<'a, 'd>, Vec<Finding<'a>>, Frame<'a>) {
	let supply = Supply::empty(&names.scopes);
	let reacher = Reacher::default();
	reacher.add(file, names.clone());
	let mut checker = Checker {
		file,
		here: file,
		depth,
		imported: HashMap::new(),
		names: names.clone(),
		reacher,
		supply,
		findings: Vec::new(),
		envs: Envs::default(),
		calls: Vec::new(),
		current: None,
		unconditional: HashSet::new(),
		failing: HashSet::new(),
		entered: Vec::new(),
		limit: 1,
		bodies: BODIES,
		imported_bodies: IMPORTED_BODIES,
	};
	for reference in &names.scopes.refs {
		if reference.resolution == Resolution::Unbound {
			// The compiler rejects the whole file, whichever branch the
			// name is in.
			checker.findings.push(Finding {
				diagnostic: Diagnostic::new(
					range(&reference.ident),
					Severity::Error,
					"undefined-variable",
					format!(
						"undefined variable `{}`: no binding, builtin or `with` in scope supplies it",
						reference.name
					),
				),
				site: None,
				about: Vec::new(),
				outside: Vec::new(),
				inner: None,
				fails: None,
			});
		}
	}
	let mut eval = Eval::new(db, false);
	walk(
		&mut eval,
		names.scopes.tree.expr(),
		ROOT,
		&mut |eval, node, env| {
			checker.visit(eval, node, env);
			true
		},
	);
	let mut findings = std::mem::take(&mut checker.findings);
	checker.unconditional = findings.iter().map(|f| key(&f.diagnostic)).collect();
	let envs = Rc::new(std::mem::take(&mut checker.envs));
	let frame = checker.reacher.file(names.clone(), envs);
	// First the calls that fail by themselves, so that a call of a function
	// around one of them is not blamed for it.
	let calls = std::mem::take(&mut checker.calls);
	for limit in [1, CALLS] {
		checker.limit = limit;
		for &(apply, env) in &calls {
			if checker.failing.contains(&apply.id()) {
				continue;
			}
			if let Some(finding) = checker.call(&mut eval, &frame, apply, env) {
				checker.failing.insert(apply.id());
				findings.push(finding);
			}
		}
		checker
			.unconditional
			.extend(findings.iter().map(|f| key(&f.diagnostic)));
	}
	(checker, eval, findings, frame)
}

/// The static checks of one parsed file, and which `with` supplies the names
/// in it.
pub fn check<'a>(db: &Db<'a>, file: FileId, scopes: Scopes<'a>) -> (Vec<Diagnostic>, Checked<'a>) {
	let names = Rc::new(Names::new(scopes));
	let (checker, mut eval, findings, frame) = faults(db, file, names.clone(), IMPORTS);
	let diagnostics = findings
		.into_iter()
		.filter_map(|finding| {
			let subjects = finding.subjects(&frame);
			let mut diagnostic = finding.diagnostic;
			let Some(site) = finding.site else {
				return Some(diagnostic);
			};
			let reach = checker.reacher.reach(&mut eval, &frame, site, &subjects);
			match reach.level {
				Level::Live => return Some(diagnostic),
				Level::Dead => return None,
				Level::Guarded | Level::Off => {}
			}
			diagnostic.severity = Severity::Warning;
			diagnostic.notes.splice(0..0, reach.notes);
			Some(diagnostic)
		})
		.collect();
	let supply = checker.supply;
	(diagnostics, Checked { names, supply })
}

/// What the static checks found out about the names of a file.
pub struct Checked<'a> {
	pub names: Rc<Names<'a>>,
	pub supply: Supply,
}
