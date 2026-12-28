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

mod builtin;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use noxi_eval::syntax::ast::{self, AstNode, BinOpKind, HasEntry, UnaryOpKind};

use self::builtin::Argument;
use crate::db::{Db, FileId};
use crate::diag::{Diagnostic, Severity, closest, snippet};
use crate::eval::{EnvId, Eval, ROOT, SetId, Value, strip_parens};
use crate::guard::{Envs, Frame, Names, Subject, Subjects, attribute_text};
use crate::reach::{Body, Level, Reacher};
use crate::scope::{
	Resolution, ScopeId, Scopes, interpolations, static_attr, top_of_call, whole_call,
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

/// The same for functions in other files, which must not use up what the
/// functions of the file need. It counts all that is read of other files, also
/// to find the faults that they have by themselves.
const IMPORTED_BODIES: usize = 1 << 20;

fn range<'a>(node: &impl AstNode<'a>) -> std::ops::Range<usize> {
	let r = node.text_range();
	usize::from(r.start())..usize::from(r.end())
}

/// Whether a value can become a string: `Some(false)` only when it certainly
/// cannot. `toString` also takes `null`, Booleans, numbers and lists, which
/// an interpolation does not.
fn coercible(eval: &Eval<'_, '_>, value: &Value<'_>, any: bool) -> Option<bool> {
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
		Value::Lambda(..) | Value::Builtin(..) => Some(false),
		_ => Some(any),
	}
}

/// Whether `<` certainly fails for two values: it compares numbers, strings,
/// paths and lists, each with their own kind.
fn incomparable(left: &Value<'_>, right: &Value<'_>) -> bool {
	let never = |value: &Value<'_>| {
		matches!(
			value,
			Value::Null | Value::Bool(_) | Value::Set(_) | Value::Lambda(..) | Value::Builtin(..)
		)
	};
	if never(left) || never(right) {
		return true;
	}
	match (left.describe(), right.describe()) {
		(Some(a), Some(b)) => a != b && !(left.is_number() && right.is_number()),
		_ => false,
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
	/// The code whose evaluation where it is always leads to the fault, unless
	/// only an attribute of it does.
	fails: Option<ast::AnyNode<'a>>,
}

/// What tells one fault of a file from another.
type Key = (usize, usize, &'static str);

/// The faults that a file has by itself. `None` if its check stopped early.
type Faults = Option<Rc<HashSet<Key>>>;

/// What the check of a file shares with those of the files that it imports.
struct Shared<'a> {
	reacher: Reacher<'a>,
	/// The faults that imported files have by themselves, looking a number of
	/// files deep.
	imported: RefCell<HashMap<(FileId, usize), Faults>>,
	/// How much more code the checks of functions of other files may read.
	left: Cell<usize>,
	/// Whether they left something out because of that.
	stopped: Cell<bool>,
}

impl Shared<'_> {
	/// Whether the checks may read `size` more bytes of other files.
	fn spend(&self, size: usize) -> bool {
		match self.left.get().checked_sub(size) {
			Some(left) => self.left.set(left),
			None => {
				self.stopped.set(true);
				return false;
			}
		}
		true
	}
}

struct Checker<'a> {
	file: FileId,
	/// The file of the code that is walked now.
	here: FileId,
	/// How many files deep the faults of an imported file by itself are looked
	/// for, which tells them from those of a call.
	depth: usize,
	names: Rc<Names<'a>>,
	shared: Rc<Shared<'a>>,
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
	/// How much more code the checks of the functions of the file may read, if
	/// it is the file asked about.
	bodies: Option<usize>,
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

	/// Whether the checks may read `size` more bytes of functions in `file`.
	fn spend(&mut self, file: FileId, size: usize) -> bool {
		match &mut self.bodies {
			Some(left) if file == self.file => match left.checked_sub(size) {
				Some(rest) => {
					*left = rest;
					true
				}
				None => false,
			},
			_ => self.shared.spend(size),
		}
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
			// `a && b` fails for `b` only if it evaluates it.
			let finding = self.findings.last_mut();
			finding.expect("the one just added").fails = Some(expr.any());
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
								vec![Subject::new(
									base,
									format!("{suffix}.{}", attribute_text(&name)),
								)],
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
							Subject::new(base, format!("{suffix}.{}", attribute_text(&name))),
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
			suffix.push_str(&attribute_text(&name));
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
				let value = self.value(eval, argument, env);
				let what = format!("`{}`", snippet(argument.text()));
				self.pattern(eval, *lambda, function, (argument, &what), value);
			}
			Value::Unknown => self.call_package(eval, apply, env),
			Value::Builtin(name, given) => self.builtin(eval, name, given, apply, env),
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

	/// Report what is wrong with the `value` that `lambda` gets for its set of
	/// arguments. `function` and `argument` are what the call has for them, and
	/// `what` is what messages call the argument.
	fn pattern(
		&mut self,
		eval: &mut Eval<'a, '_>,
		lambda: ast::Lambda<'a>,
		function: ast::Expr<'a>,
		(argument, what): (ast::Expr<'a>, &str),
		value: Value<'a>,
	) {
		let set = match value {
			Value::Set(set) => set,
			Value::Unknown => return,
			other => {
				let kind = other.describe().unwrap_or("not a set");
				self.error(
					&argument,
					vec![Subject::new(argument, "")],
					"invalid-argument",
					format!("the function takes a set of arguments, but {what} is {kind}"),
				);
				return;
			}
		};
		let formals = self.unexpected(eval, (function, argument), lambda, set, None);
		let data = eval.set(set).clone();
		if !data.complete {
			return;
		}
		let defined = defined_at(eval, lambda);
		for (name, has_default) in &formals {
			if *has_default || data.fields.contains_key(name) {
				continue;
			}
			let mut diagnostic = Diagnostic::new(
				range(&argument),
				Severity::Error,
				"missing-argument",
				format!("the function is called without its required argument `{name}`"),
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

	/// Report the arguments in `set` that `lambda` does not accept. Returns
	/// its formals, and whether each has a default.
	fn unexpected(
		&mut self,
		eval: &mut Eval<'a, '_>,
		(function, argument): (ast::Expr<'a>, ast::Expr<'a>),
		lambda: ast::Lambda<'a>,
		set: SetId,
		reason: Option<&str>,
	) -> Vec<(String, bool)> {
		let Some(ast::Param::Pattern(pattern)) = lambda.param() else {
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
				.filter(|loc| Some(loc.file) == eval.db.file_of(argument.tree()))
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
	/// not know: whatever it adds, it passes the arguments of the call on. The
	/// arguments after these go to what the function returns.
	fn call_package(&mut self, eval: &mut Eval<'a, '_>, apply: ast::Apply<'a>, env: EnvId) {
		let (Some(function), Some(argument)) = (apply.lambda(), apply.argument()) else {
			return;
		};
		let ast::Expr::Apply(inner) = strip_parens(function) else {
			return;
		};
		let (Some(callee), Some(target)) = (inner.lambda().map(strip_parens), inner.argument())
		else {
			return;
		};
		let named = match callee {
			ast::Expr::Ident(ident) => ident.text() == "callPackage",
			ast::Expr::Select(select) => select
				.attrpath()
				.and_then(|path| path.attrs().last())
				.and_then(|attr| static_attr(&attr))
				.is_some_and(|name| name == "callPackage"),
			_ => false,
		};
		if !named || !matches!(self.value(eval, callee, env), Value::Unknown) {
			return;
		}
		let Value::Set(set) = self.value(eval, argument, env) else {
			return;
		};
		if eval.set(set).fields.is_empty() {
			return;
		}
		let package = match self.value(eval, target, env) {
			// Most calls are right, which the first lines of the file show.
			Value::Path(Some(path))
				if eval
					.db
					.takes(&path, eval.set(set).fields.keys().map(String::as_str)) =>
			{
				return;
			}
			Value::Path(Some(path)) => eval.import(&path),
			package => package,
		};
		if let Value::Lambda(lambda, _) = package {
			self.unexpected(
				eval,
				(function, argument),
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
		// After a `throw` nothing else fails. `&&`, `||` and `->` need the left
		// operand first, and the others both.
		let is_lazy = matches!(
			kind,
			BinOpKind::And | BinOpKind::Or | BinOpKind::Implication
		);
		if eval.stops(lhs, env) || !is_lazy && eval.stops(rhs, env) {
			return;
		}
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
					coercible(eval, &right, false) == Some(false)
				} else {
					coercible(eval, &left, false) == Some(false)
						|| coercible(eval, &right, false) == Some(false)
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
			BinOpKind::Less | BinOpKind::LessOrEq | BinOpKind::More | BinOpKind::MoreOrEq => {
				let left = self.value(eval, lhs, env);
				let right = self.value(eval, rhs, env);
				let symbol = match kind {
					BinOpKind::Less => "<",
					BinOpKind::LessOrEq => "<=",
					BinOpKind::More => ">",
					_ => ">=",
				};
				self.compared(&op, symbol, (lhs, &left), (rhs, &right));
			}
			_ => {}
		}
	}

	/// Report the comparison at `node` if it fails for the two values.
	fn compared(
		&mut self,
		node: &impl AstNode<'a>,
		symbol: &str,
		(lhs, left): (ast::Expr<'a>, &Value<'a>),
		(rhs, right): (ast::Expr<'a>, &Value<'a>),
	) {
		if !incomparable(left, right) {
			return;
		}
		let kind = |value: &Value<'a>| value.describe().unwrap_or("another value");
		let mut about = vec![Subject::new(lhs, "")];
		about.push(Subject::new(rhs, ""));
		self.error(
			node,
			about,
			"invalid-operand",
			format!(
				"`{symbol}` cannot compare {} with {}: `{}` and `{}`",
				kind(left),
				kind(right),
				snippet(lhs.text()),
				snippet(rhs.text())
			),
		);
	}

	/// The name of an attribute that is written as `${...}`, which must be a
	/// string, or in a definition may be `null`.
	fn attribute_name(&mut self, eval: &mut Eval<'a, '_>, name: ast::Expr<'a>, env: EnvId) {
		let Some(attr) = name.any().parent() else {
			return;
		};
		if !matches!(attr.cast::<ast::Attr>(), Some(ast::Attr::Dynamic(_))) {
			return;
		}
		let Some(path) = attr.parent() else { return };
		let Some(user) = path.parent() else { return };
		let is_first = path
			.cast::<ast::Attrpath>()
			.and_then(|path| path.attrs().next())
			.is_some_and(|first| first.id() == attr.id());
		let is_definition = user.cast::<ast::AttrpathValue>().is_some();
		let is_read = is_definition
			|| match user.cast::<ast::Expr>() {
				// A name after one that does not exist is not read.
				Some(ast::Expr::Select(select)) => is_first || select.or_token().is_none(),
				_ => is_first,
			};
		if !is_read {
			return;
		}
		// What is evaluated before the name.
		let mut before = match user.cast::<ast::Expr>() {
			Some(ast::Expr::Select(select)) => Vec::from_iter(select.expr()),
			Some(ast::Expr::HasAttr(has)) => Vec::from_iter(has.expr()),
			_ => Vec::new(),
		};
		let set = user.parent().and_then(|set| set.cast::<ast::AttrSet>());
		let definitions = set.filter(|_| is_definition).into_iter();
		let paths = definitions
			.flat_map(|set| set.attrpath_values())
			.take_while(|binding| binding.id() != user.id())
			.filter_map(|binding| binding.attrpath())
			.chain(path.cast::<ast::Attrpath>());
		before.extend(
			paths
				.flat_map(|path| path.attrs())
				.take_while(|other| other.id() != attr.id())
				.filter_map(|other| match other {
					ast::Attr::Dynamic(dynamic) => dynamic.expr(),
					_ => None,
				}),
		);
		if before.into_iter().any(|expr| eval.stops(expr, env)) {
			return;
		}
		let value = self.value(eval, name, env);
		let Some(kind) = value.describe() else { return };
		if matches!(value, Value::Str(_)) || is_definition && matches!(value, Value::Null) {
			return;
		}
		self.error(
			&name,
			vec![Subject::new(name, "")],
			"invalid-attribute-name",
			format!(
				"the name of an attribute must be a string, but `{}` is {kind}",
				snippet(name.text())
			),
		);
	}

	fn interpolations(&mut self, eval: &mut Eval<'a, '_>, node: ast::AnyNode<'a>, env: EnvId) {
		for expr in interpolations(node) {
			if eval.stops(expr, env) {
				return;
			}
			let value = self.value(eval, expr, env);
			if coercible(eval, &value, false) == Some(false) {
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
						vec![Subject::new(from, format!(".{}", attribute_text(&name)))],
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
	fn ident(&mut self, eval: &mut Eval<'a, '_>, ident: ast::Ident<'a>, env: EnvId) {
		let names = self.names.clone();
		let Some(Resolution::With(scopes)) = names.resolution(&ident) else {
			return;
		};
		if self.not_a_set(eval, ident, scopes, env) {
			return;
		}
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

	/// Report `ident` if it is looked up in a `with` that has no set. Those
	/// inside that one must certainly not have the name.
	fn not_a_set(
		&mut self,
		eval: &mut Eval<'a, '_>,
		ident: ast::Ident<'a>,
		scopes: &[ScopeId],
		env: EnvId,
	) -> bool {
		for (scope, set) in scopes.iter().zip(eval.with_sets(env)) {
			eval.refuel(FUEL);
			let value = eval.force(set);
			if let Value::Set(set) = value {
				let set = eval.set(set);
				if set.complete && !set.fields.contains_key(ident.text()) {
					continue;
				}
				return false;
			}
			let Some(kind) = value.describe() else {
				return false;
			};
			let names = self.names.clone();
			let with = names.scopes.with_node(*scope);
			let Some(namespace) = with.and_then(|with| with.namespace()) else {
				return false;
			};
			self.error(
				&ident,
				vec![
					Subject::new(ast::Expr::Ident(ident), ""),
					Subject::new(namespace, ""),
				],
				"select-non-set",
				format!(
					"`{}` is looked up in `with {}`, which is {kind}",
					ident.text(),
					snippet(namespace.text())
				),
			);
			return true;
		}
		false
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
		self.attribute_name(eval, expr, env);
		match expr {
			// Which `with` supplies a name is only known for the file itself.
			ast::Expr::Ident(ident) if self.here == self.file => self.ident(eval, ident, env),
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
			.map(|argument| (Some(argument), eval.expr_thunk(argument, env)))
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
		if let Value::Builtin(name, given) = &callee {
			return self.higher_order(eval, frame, apply, (*name, given), rest);
		}
		self.follow(eval, frame, apply, callee, rest, true)
	}

	/// The same for a call of `callee` with the arguments `rest`. If it is not
	/// `strict`, evaluating `apply` does not evaluate the call.
	fn follow(
		&mut self,
		eval: &mut Eval<'a, '_>,
		frame: &Frame<'a>,
		apply: ast::Apply<'a>,
		mut callee: Value<'a>,
		mut rest: &[Argument<'a>],
		strict: bool,
	) -> Option<Finding<'a>> {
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
				.shared
				.reacher
				.enter(eval, frame, (lambda, lambda_env), rest)?;
			let mut known = false;
			for (_, thunk) in &rest[..body.taken] {
				eval.refuel(FUEL);
				known |= !matches!(eval.force(*thunk), Value::Unknown);
			}
			let size = usize::from(body.expr.text_range().len());
			if known && self.spend(file, size) {
				self.entered.push(function);
				let found = self.body(eval, &mut body);
				self.entered.pop();
				for (finding, always) in found {
					let always = always && strict;
					let finding = at_call(eval, apply, &body, finding, always);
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
				.is_some_and(|node| self.shared.reacher.is_forced(eval, &body.frame, node));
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
			let reach = self
				.shared
				.reacher
				.reach(eval, &body.frame, site, &subjects);
			if reach.level > Level::Live {
				continue;
			}
			out.push((finding, always));
		}
		out
	}

	/// Whether `file` has a fault for any arguments of its functions, or has it
	/// as far as the checks could look.
	fn is_unconditional(&mut self, eval: &Eval<'a, '_>, file: FileId, key: &Key) -> bool {
		if file == self.file {
			return self.unconditional.contains(key);
		}
		let depth = self.depth - 1;
		let known = self.shared.imported.borrow().get(&(file, depth)).cloned();
		let faults = known.unwrap_or_else(|| {
			let faults = self.faults_of(eval, file, depth);
			let mut imported = self.shared.imported.borrow_mut();
			imported.insert((file, depth), faults.clone());
			faults
		});
		faults.is_none_or(|faults| faults.contains(key))
	}

	/// The faults that another file has by itself, or `None` if there was too
	/// much to read.
	fn faults_of(&self, eval: &Eval<'a, '_>, file: FileId, depth: usize) -> Faults {
		if !self.shared.spend(eval.db.file(file).src.len()) {
			return None;
		}
		let names = self.shared.reacher.names(eval, file)?;
		let stopped = self.shared.stopped.replace(false);
		let (_, _, found, _) = faults(eval.db, file, names, depth, Some(self.shared.clone()));
		let complete = !self.shared.stopped.get();
		self.shared.stopped.set(stopped || !complete);
		complete.then(|| Rc::new(found.iter().map(|f| self::key(&f.diagnostic)).collect()))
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
			"with these arguments, a part of the function fails when it is evaluated",
		)
	};
	let mut diagnostic = Diagnostic::new(
		range(&apply),
		severity,
		finding.diagnostic.code,
		format!("{what}: {fault}"),
	);
	if finding.inner.is_none() {
		diagnostic = diagnostic.note(format!("the fault is at {place}"));
	}
	diagnostic
		.notes
		.extend(finding.diagnostic.notes.iter().cloned());
	let outside = finding.subjects(&body.frame);
	// Without a name for the value here, a test of an argument may be one of
	// the value.
	let about = if outside.iter().any(|name| name.frame != body.frame.id) {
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

/// The faults of a file, before it is known which code is evaluated. `around`
/// is what the check of the file that imports it has, if there is one.
fn faults<'a, 'd>(
	db: &'d Db<'a>,
	file: FileId,
	names: Rc<Names<'a>>,
	depth: usize,
	around: Option<Rc<Shared<'a>>>,
) -> (Checker<'a>, Eval<'a, 'd>, Vec<Finding<'a>>, Frame<'a>) {
	let supply = Supply::empty(&names.scopes);
	let bodies = around.is_none().then_some(BODIES);
	let shared = around.unwrap_or_else(|| {
		Rc::new(Shared {
			reacher: Reacher::default(),
			imported: RefCell::default(),
			left: Cell::new(IMPORTED_BODIES),
			stopped: Cell::new(false),
		})
	});
	shared.reacher.add(file, names.clone());
	let mut checker = Checker {
		file,
		here: file,
		depth,
		names: names.clone(),
		shared,
		supply,
		findings: Vec::new(),
		envs: Envs::default(),
		calls: Vec::new(),
		current: None,
		unconditional: HashSet::new(),
		failing: HashSet::new(),
		entered: Vec::new(),
		limit: 1,
		bodies,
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
	let frame = checker.shared.reacher.file(file, names.clone(), envs);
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
	let (checker, mut eval, findings, frame) = faults(db, file, names.clone(), IMPORTS, None);
	let diagnostics = findings
		.into_iter()
		.filter_map(|finding| {
			let subjects = finding.subjects(&frame);
			let mut diagnostic = finding.diagnostic;
			let Some(site) = finding.site else {
				return Some(diagnostic);
			};
			let reach = checker
				.shared
				.reacher
				.reach(&mut eval, &frame, site, &subjects);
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
