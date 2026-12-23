//! Whether evaluation reaches a place in the code: the conditions around it,
//! around the uses of the `let` bindings it is in, and in the functions it is
//! an argument of.
//!
//! Each way from the place to the value of the file has an obstacle, the
//! strongest condition on it, and the way with the weakest obstacle counts.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use noxi_eval::syntax::ast::{self, AstNode, BinOpKind, HasEntry, UnaryOpKind};

use crate::db::FileId;
use crate::diag::snippet;
use crate::eval::{EnvId, Eval, Value, short_circuit, strip_parens};
use crate::scope::{DefId, DefKind, Resolution, Scopes, call, static_attr, whole_call};
use crate::walk::walk;

/// Evaluation steps for each condition.
const FUEL: u64 = 20_000;

/// How many bindings to follow from a name to what it stands for.
const ALIASES: u32 = 4;

/// How many calls to follow an argument through.
const CALLS: u32 = 8;

/// How strongly something keeps code from being evaluated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
	/// Nothing does whenever the code around it is evaluated.
	Live,
	/// Something the analysis cannot decide may.
	Guarded,
	/// It is not evaluated as things are now.
	Off,
	/// A certain test of the value it is about rules it out.
	Dead,
}

/// Whether evaluation reaches a site.
#[derive(Clone, Debug)]
pub struct Reach {
	pub level: Level,
	/// What stands in the way, as a note.
	pub note: String,
}

impl Reach {
	fn new(level: Level, note: impl Into<String>) -> Self {
		Self {
			level,
			note: note.into(),
		}
	}
}

/// The names of one file, by the nodes that hold them.
pub struct Names<'a> {
	pub scopes: Scopes<'a>,
	/// The index in `scopes.refs` of each name.
	refs: HashMap<u32, usize>,
	/// Where each binding is used.
	uses: HashMap<DefId, Vec<ast::AnyNode<'a>>>,
	/// The `let` bindings and `rec` attributes of each entry.
	bound: HashMap<u32, Vec<DefId>>,
}

impl<'a> Names<'a> {
	pub fn new(scopes: Scopes<'a>) -> Self {
		let mut refs = HashMap::new();
		let mut uses: HashMap<DefId, Vec<ast::AnyNode<'a>>> = HashMap::new();
		for (at, reference) in scopes.refs.iter().enumerate() {
			refs.insert(reference.ident.id(), at);
			if let Resolution::Lexical(def) = reference.resolution {
				uses.entry(def).or_default().push(reference.ident.any());
			}
		}
		let mut bound: HashMap<u32, Vec<DefId>> = HashMap::new();
		for (id, def) in scopes.defs.iter().enumerate() {
			if matches!(def.kind, DefKind::Let | DefKind::Rec) {
				bound.entry(def.entry.id()).or_default().push(id);
			}
		}
		Self {
			scopes,
			refs,
			uses,
			bound,
		}
	}

	pub fn resolution(&self, ident: &ast::Ident<'a>) -> Option<&Resolution> {
		self.refs
			.get(&ident.id())
			.map(|at| &self.scopes.refs[*at].resolution)
	}

	fn uses_of(&self, def: DefId) -> &[ast::AnyNode<'a>] {
		self.uses.get(&def).map_or(&[], Vec::as_slice)
	}

	/// The names in the body of `with` that attribute `name` of its set may
	/// supply.
	fn supplied_by(&self, with: ast::With<'a>, name: &str) -> Vec<ast::AnyNode<'a>> {
		self.scopes
			.refs
			.iter()
			.filter(|reference| {
				let Resolution::With(scopes) = &reference.resolution else {
					return false;
				};
				reference.name == name
					&& scopes.iter().any(|scope| {
						self.scopes
							.with_node(*scope)
							.is_some_and(|node| node.id() == with.id())
					})
			})
			.map(|reference| reference.ident.any())
			.collect()
	}

	/// The value of a binding `name = value;`.
	fn definition(&self, def: DefId) -> Option<ast::Expr<'a>> {
		let binding = self.scopes.defs[def].entry.cast::<ast::AttrpathValue>()?;
		(binding.attrpath()?.attrs().count() == 1).then(|| binding.value())?
	}

	/// The bindings of a function's parameter, by name.
	fn parameters(&self, lambda: &ast::Lambda<'a>) -> Vec<DefId> {
		self.scopes
			.scopes
			.iter()
			.find(|scope| {
				scope.kind == crate::scope::ScopeKind::Lambda
					&& scope.node.is_some_and(|node| node.id() == lambda.id())
			})
			.map(|scope| scope.names.values().copied().collect())
			.unwrap_or_default()
	}
}

/// The environments of the conditions, applications and attribute values that
/// a walk visits, which deciding whether code is evaluated needs.
#[derive(Default)]
pub struct Envs(HashMap<u32, EnvId>);

impl Envs {
	pub fn visit(&mut self, node: ast::AnyNode<'_>, env: EnvId) {
		let needed = match node.cast::<ast::Expr>() {
			Some(
				ast::Expr::IfElse(_)
				| ast::Expr::Assert(_)
				| ast::Expr::BinOp(_)
				| ast::Expr::Apply(_)
				| ast::Expr::Select(_),
			) => true,
			Some(_) => node.parent().is_some_and(|parent| {
				parent.cast::<ast::AttrpathValue>().is_some()
					|| matches!(parent.cast::<ast::Attr>(), Some(ast::Attr::Dynamic(_)))
			}),
			None => false,
		};
		if needed {
			self.0.insert(node.id(), env);
		}
	}
}

/// The code a search for ways stays in: a file, or the body of a function for
/// the arguments of one call.
#[derive(Clone)]
pub struct Frame<'a> {
	pub names: Rc<Names<'a>>,
	pub envs: Rc<Envs>,
	/// The body, or `None` for the whole file.
	pub root: Option<u32>,
	/// The arguments of the call, by the parameters they are bound to.
	pub arguments: HashMap<DefId, ast::Expr<'a>>,
	/// The call: its frame, and the names of the value in question there.
	pub caller: Option<Rc<(Frame<'a>, Vec<String>)>>,
	pub depth: u32,
}

/// Where a search is.
enum At<'a> {
	Site(ast::AnyNode<'a>),
	/// Outside all code that could stand in the way.
	Top,
}

fn squeezed(text: &str) -> String {
	text.split_whitespace().collect()
}

/// Whether `test` names the value `subject`, or a set it is an attribute of.
fn related(test: &str, subject: &str) -> bool {
	subject
		.strip_prefix(test)
		.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// What counts as a test of a value.
#[derive(Clone, Copy)]
struct Test {
	/// The expression need not be a condition: only calls of predicates such
	/// as `isAttrs s` count.
	argument: bool,
	/// The analysis knows the result.
	certain: bool,
	/// `s ? a` counts only for the attribute `a`, not for all of `s`.
	exact: bool,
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

/// Functions whose usual definitions return nothing of their last argument
/// when the first is false.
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

/// The value of attribute `name` in a set literal: `name = value;`, or the
/// name itself in `inherit name;`.
fn attribute<'a>(set: &ast::AttrSet<'a>, name: &str) -> Option<ast::Expr<'a>> {
	set.entries().find_map(|entry| match entry {
		ast::Entry::AttrpathValue(binding) => {
			let mut attrs = binding.attrpath()?.attrs();
			let first = static_attr(&attrs.next()?)?;
			(first == name && attrs.next().is_none()).then(|| binding.value())?
		}
		ast::Entry::Inherit(inherit) if inherit.from().is_none() => {
			inherit.attrs().find_map(|attr| match attr {
				ast::Attr::Ident(ident) if ident.text() == name => Some(ast::Expr::Ident(ident)),
				_ => None,
			})
		}
		ast::Entry::Inherit(_) => None,
	})
}

/// The parameters of `lambda` and what they stand for in a call with
/// `argument`, as far as it is written out.
fn bind<'a>(
	names: &Names<'a>,
	lambda: &ast::Lambda<'a>,
	argument: ast::Expr<'a>,
) -> Vec<(DefId, ast::Expr<'a>)> {
	let literal = match strip_parens(argument) {
		ast::Expr::AttrSet(set) => Some(set),
		_ => None,
	};
	names
		.parameters(lambda)
		.into_iter()
		.filter_map(|def| {
			let definition = &names.scopes.defs[def];
			let value = match definition.kind {
				DefKind::Formal => attribute(literal.as_ref()?, &definition.name)?,
				_ => argument,
			};
			Some((def, value))
		})
		.collect()
}

impl<'a> Frame<'a> {
	/// The names of the value of `expr`: its text, and what the names in it
	/// stand for. `port` with `inherit (cfg) port;` is also `cfg.port`.
	pub fn names_of(&self, expr: ast::Expr<'a>) -> Vec<String> {
		let mut out = Vec::new();
		self.name(expr, "", ALIASES, &mut out);
		out
	}

	/// The names of the set `expr` followed by `path`, and of its attribute
	/// `attr`, which an operation on the set needs.
	pub fn names_of_attr(&self, expr: ast::Expr<'a>, path: &str, attr: &str) -> Vec<String> {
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
		match self.names.resolution(&ident) {
			Some(Resolution::Lexical(def)) => {
				let entry = self.names.scopes.defs[*def].entry;
				if let Some(inherit) = entry.cast::<ast::Inherit>() {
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
				} else if let Some(value) = self.names.definition(*def)
					&& matches!(
						strip_parens(value),
						ast::Expr::Ident(_) | ast::Expr::Select(_)
					) {
					self.name(value, suffix, depth - 1, out);
				}
			}
			Some(Resolution::With(withs)) => {
				for with in withs {
					let with = self.names.scopes.with_node(*with);
					if let Some(set) = with.and_then(|w| w.namespace()) {
						self.name(set, &suffixed, depth - 1, out);
					}
				}
			}
			_ => {}
		}
	}

	/// What a name or an attribute of a set written out stands for: the
	/// definition, or the argument of the call, which is in the frame of the
	/// caller (`true`).
	fn meaning(&self, expr: ast::Expr<'a>) -> Option<(ast::Expr<'a>, bool)> {
		match strip_parens(expr) {
			ast::Expr::Ident(ident) => {
				let Some(Resolution::Lexical(def)) = self.names.resolution(&ident) else {
					return None;
				};
				match self.arguments.get(def) {
					Some(argument) => Some((*argument, true)),
					None => self.names.definition(*def).map(|value| (value, false)),
				}
			}
			ast::Expr::Select(select) => {
				let mut attrs = select.attrpath()?.attrs();
				let name = static_attr(&attrs.next()?)?;
				if attrs.next().is_some() {
					return None;
				}
				let (set, outside) = self.meaning(select.expr()?)?;
				match strip_parens(set) {
					ast::Expr::AttrSet(set) => Some((attribute(&set, &name)?, outside)),
					_ => None,
				}
			}
			_ => None,
		}
	}

	/// Whether `expr` mentions one of `subjects`, itself or through the
	/// definitions of the names in it: `names` with `names = attrNames s;`
	/// mentions `s`.
	fn mentions(&self, expr: ast::Expr<'a>, subjects: &[String], depth: u32) -> bool {
		let about = |names: Vec<String>| {
			names
				.iter()
				.any(|name| subjects.iter().any(|subject| related(name, subject)))
		};
		if about(self.names_of(expr)) {
			return true;
		}
		if depth == 0 {
			return false;
		}
		expr.descendants()
			.any(|node| match node.cast::<ast::Expr>() {
				Some(inner @ (ast::Expr::Ident(_) | ast::Expr::Select(_))) => {
					about(self.names_of(inner))
						|| match self.meaning(inner) {
							Some((value, true)) => {
								self.caller.as_deref().is_some_and(|(frame, subjects)| {
									frame.mentions(value, subjects, depth - 1)
								})
							}
							Some((value, false)) => self.mentions(value, subjects, depth - 1),
							None => false,
						}
				}
				_ => false,
			})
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
			// A condition with a name: `let hasPort = cfg.port != null;`, or
			// `c` in the function `c: s: if c then s else ""`.
			inner @ (ast::Expr::Ident(_) | ast::Expr::Select(_)) => {
				if depth == 0 {
					return false;
				}
				match self.meaning(inner) {
					Some((value, true)) => {
						return self.caller.as_deref().is_some_and(|(frame, subjects)| {
							frame.tests(value, subjects, test, depth - 1)
						});
					}
					Some((value, false)) => return self.tests(value, subjects, test, depth - 1),
					None => {}
				}
			}
			_ => {}
		}
		let about = |expr: Option<ast::Expr<'a>>, depth| {
			expr.is_some_and(|expr| self.mentions(expr, subjects, depth))
		};
		condition
			.descendants()
			.any(|node| match node.cast::<ast::Expr>() {
				Some(ast::Expr::HasAttr(has)) if test.exact => {
					let path = has.attrpath().map(|p| squeezed(p.text()));
					has.expr().zip(path).is_some_and(|(base, path)| {
						let mut names = Vec::new();
						self.name(base, &format!(".{path}"), ALIASES, &mut names);
						names.iter().any(|name| subjects.contains(name))
					})
				}
				Some(ast::Expr::HasAttr(has)) => about(has.expr(), 0),
				Some(ast::Expr::BinOp(op)) => {
					matches!(
						op.operator(),
						Some(
							BinOpKind::Equal
								| BinOpKind::NotEqual
								| BinOpKind::Less
								| BinOpKind::LessOrEq
								| BinOpKind::More
								| BinOpKind::MoreOrEq
						)
					) && (about(op.lhs(), depth) && (test.certain || is_literal(op.rhs()))
						|| about(op.rhs(), depth) && (test.certain || is_literal(op.lhs())))
				}
				Some(ast::Expr::Apply(apply)) => {
					(!test.argument || is_predicate(call(apply).0))
						&& about(apply.argument(), depth)
				}
				_ => false,
			})
	}

	/// Whether the value of `expr` is itself a test, rather than something
	/// that contains one.
	fn is_test(&self, expr: ast::Expr<'a>, depth: u32) -> bool {
		match strip_parens(expr) {
			ast::Expr::HasAttr(_) => true,
			ast::Expr::UnaryOp(op) => op.operator() == Some(UnaryOpKind::Invert),
			ast::Expr::BinOp(op) => matches!(
				op.operator(),
				Some(
					BinOpKind::And
						| BinOpKind::Or
						| BinOpKind::Implication
						| BinOpKind::Equal
						| BinOpKind::NotEqual
						| BinOpKind::Less
						| BinOpKind::LessOrEq
						| BinOpKind::More
						| BinOpKind::MoreOrEq
				)
			),
			ast::Expr::Apply(apply) => is_predicate(call(apply).0),
			inner @ ast::Expr::Ident(_) if depth > 0 => {
				self.meaning(inner)
					.is_some_and(|(value, outside)| match outside {
						true => self
							.caller
							.as_deref()
							.is_some_and(|(frame, _)| frame.is_test(value, depth - 1)),
						false => self.is_test(value, depth - 1),
					})
			}
			_ => false,
		}
	}

	/// How to quote a condition: the argument for a parameter.
	fn quote(&self, condition: ast::Expr<'a>) -> String {
		if let (Some((argument, true)), Some(caller)) = (self.meaning(condition), &self.caller) {
			return caller.0.quote(argument);
		}
		let text = snippet(strip_parens(condition).text());
		if self.depth == 0 {
			format!("`{text}`")
		} else {
			format!("`{text}` in the function it is passed to")
		}
	}

	fn env(&self, node: &impl AstNode<'a>) -> Option<EnvId> {
		self.envs.0.get(&node.id()).copied()
	}
}

/// Decides whether evaluation reaches places in the files of an analysis.
#[derive(Default)]
pub struct Reacher<'a> {
	/// The names of the files that define the functions called.
	files: RefCell<HashMap<FileId, Rc<Names<'a>>>>,
}

impl<'a> Reacher<'a> {
	/// Use `names` for `file` rather than resolving its names again.
	pub fn add(&self, file: FileId, names: Rc<Names<'a>>) {
		self.files.borrow_mut().insert(file, names);
	}

	fn names(&self, eval: &Eval<'a, '_>, file: FileId) -> Option<Rc<Names<'a>>> {
		if let Some(names) = self.files.borrow().get(&file) {
			return Some(names.clone());
		}
		let names = Rc::new(Names::new(Scopes::new(eval.db.file(file).tree?)));
		self.add(file, names.clone());
		Some(names)
	}

	/// The frame of a function's body for the arguments of a call.
	///
	/// `lambda` takes the first of `arguments`. The parameters of the
	/// functions it returns directly take the next ones, so the body is the
	/// one after the last parameter.
	pub fn enter(
		&self,
		eval: &mut Eval<'a, '_>,
		caller: &Frame<'a>,
		subjects: &[String],
		(mut lambda, mut env): (ast::Lambda<'a>, EnvId),
		arguments: &[(ast::Expr<'a>, u32)],
	) -> Option<Body<'a>> {
		let file = eval.db.file_of(lambda.tree())?;
		let names = self.names(eval, file)?;
		let mut bound = HashMap::new();
		let mut first = Vec::new();
		for (at, (argument, thunk)) in arguments.iter().enumerate() {
			bound.extend(bind(&names, &lambda, *argument));
			if at == 0 {
				first = names.parameters(&lambda);
			}
			env = eval.lambda_env(&lambda, env, *thunk);
			let body = lambda.body()?;
			match strip_parens(body) {
				ast::Expr::Lambda(next) if at + 1 < arguments.len() => lambda = next,
				_ => {
					return Some(Body {
						expr: body,
						env,
						taken: at + 1,
						first,
						file,
						frame: Frame {
							names,
							envs: Rc::default(),
							root: Some(body.id()),
							arguments: bound,
							caller: Some(Rc::new((caller.clone(), subjects.to_vec()))),
							depth: caller.depth + 1,
						},
					});
				}
			}
		}
		None
	}

	/// Whether the function that takes `child` as an argument keeps it from
	/// being evaluated. `attribute` is the attribute of the argument, a set
	/// written out, that the site is in.
	fn callee(
		&self,
		eval: &mut Eval<'a, '_>,
		frame: &Frame<'a>,
		apply: ast::Apply<'a>,
		child: ast::AnyNode<'a>,
		attribute: Option<&str>,
		subjects: &[String],
	) -> Option<Reach> {
		let (function, arguments) = whole_call(apply);
		let index = arguments.iter().position(|a| a.id() == child.id())?;
		let env = frame.env(&apply)?;
		eval.refuel(FUEL);
		let mut callee = eval.eval(function?, env);
		let arguments: Vec<_> = arguments
			.into_iter()
			.map(|argument| (argument, eval.expr_thunk(argument, env)))
			.collect();
		for (_, thunk) in &arguments[..index] {
			callee = eval.apply(callee, *thunk);
		}
		match callee {
			Value::Lambda(lambda, env) => {
				if frame.depth >= CALLS {
					return Some(Reach::new(
						Level::Guarded,
						"the analysis does not follow it through this many calls, so a condition may keep it from being evaluated",
					));
				}
				let mut body =
					self.enter(eval, frame, subjects, (lambda, env), &arguments[index..])?;
				let names = body.frame.names.clone();
				let mut uses = Vec::new();
				for def in &body.first {
					let definition = &names.scopes.defs[*def];
					match (definition.kind, attribute) {
						// The set as a whole is evaluated for its formals.
						(_, None) if definition.kind != DefKind::Argument => return None,
						(DefKind::Formal, Some(name)) => {
							if definition.name == name {
								uses.extend_from_slice(names.uses_of(*def));
							}
						}
						(_, name) => uses.extend(
							names
								.uses_of(*def)
								.iter()
								.filter(|site| may_read(**site, name)),
						),
					}
				}
				if uses.is_empty() {
					return Some(Reach::new(
						Level::Off,
						match attribute {
							Some(name) => format!(
								"it is not evaluated: the function it is passed to does not use the argument `{name}`"
							),
							None => "it is not evaluated: the function it is passed to does not use this argument".to_owned(),
						},
					));
				}
				// The arguments before this one, which functions directly
				// around this one take.
				let mut inner = lambda;
				for (argument, _) in arguments[..index].iter().rev() {
					let mut parent = inner.parent();
					while let Some(paren) = parent.and_then(|p| p.cast::<ast::Paren>()) {
						parent = paren.parent();
					}
					let Some(outer) = parent.and_then(|p| p.cast::<ast::Lambda>()) else {
						break;
					};
					for (def, value) in bind(&names, &outer, *argument) {
						body.frame.arguments.insert(def, value);
					}
					inner = outer;
				}
				body.record(eval);
				let reach = self.search(eval, &body.frame, uses, &[]);
				(reach.level > Level::Live).then_some(reach)
			}
			// No builtin leaves an argument out because of a condition.
			Value::Builtin(..) => None,
			Value::Unknown => self.unknown_callee(eval, frame, apply, child, env, subjects),
			_ => None,
		}
	}

	/// The same for a function the analysis does not know.
	fn unknown_callee(
		&self,
		eval: &mut Eval<'a, '_>,
		frame: &Frame<'a>,
		apply: ast::Apply<'a>,
		child: ast::AnyNode<'a>,
		env: EnvId,
		subjects: &[String],
	) -> Option<Reach> {
		let (name, arguments) = call(apply);
		let function = whole_call(apply)
			.0
			.map(|function| format!("`{}`", snippet(strip_parens(function).text())))
			.unwrap_or_default();
		for (at, argument) in arguments.into_iter().enumerate() {
			if argument.id() == child.id() {
				continue;
			}
			eval.refuel(FUEL);
			let value = eval.truth(argument, env);
			let test = Test {
				argument: true,
				certain: value.is_some(),
				exact: false,
			};
			let tested = frame.tests(argument, subjects, test, ALIASES);
			let quoted = frame.quote(argument);
			match value {
				Some(false) if at == 0 && is_conditional(name) => {
					return Some(if tested {
						Reach::new(Level::Dead, "")
					} else {
						Reach::new(
							Level::Guarded,
							format!(
								"the analysis does not know {function}; the usual function of that name does not evaluate this as long as {quoted} is false"
							),
						)
					});
				}
				Some(false) => {
					return Some(Reach::new(
						Level::Guarded,
						format!(
							"the analysis does not know {function}, which gets {quoted} too and may not evaluate this while that is false"
						),
					));
				}
				None if tested => {
					return Some(Reach::new(
						Level::Guarded,
						format!(
							"the analysis does not know {function}, which may evaluate this only if {quoted} allows it"
						),
					));
				}
				_ => {}
			}
		}
		None
	}

	/// What stands in the way from `child` to `parent`, if anything does.
	fn step(
		&self,
		eval: &mut Eval<'a, '_>,
		frame: &Frame<'a>,
		parent: ast::Expr<'a>,
		child: ast::AnyNode<'a>,
		attribute: Option<&str>,
		subjects: &[String],
	) -> Option<Reach> {
		let is = |expr: Option<ast::Expr<'a>>| expr.is_some_and(|e| e.id() == child.id());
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
				return self.callee(eval, frame, apply, child, attribute, subjects);
			}
			ast::Expr::Select(select) => {
				let path = select.attrpath()?;
				if is(select.expr()) {
					// `{ a = ...; b = ...; }.a` does not evaluate `b`.
					let (first, own) = (static_attr(&path.attrs().next()?)?, attribute?);
					return (first != own).then(|| {
						Reach::new(
							Level::Off,
							format!("it is not evaluated: only `{first}` is read from the set"),
						)
					});
				}
				let base = select.expr()?;
				eval.refuel(FUEL);
				let exists = eval.has_path(base, path, frame.env(&parent)?) == Some(true);
				return (is(select.default_expr()) && exists).then(|| {
					Reach::new(
						Level::Off,
						format!(
							"it is not evaluated as long as `{}.{}` exists",
							snippet(base.text()),
							snippet(path.text())
						),
					)
				});
			}
			_ => return None,
		};
		eval.refuel(FUEL);
		let value = frame
			.env(&parent)
			.and_then(|env| eval.truth(condition, env));
		let test = Test {
			argument: false,
			certain: value.is_some(),
			exact: false,
		};
		let tested = frame.tests(condition, subjects, test, ALIASES);
		let quoted = frame.quote(condition);
		match value {
			Some(value) if value == allowed => None,
			Some(_) if tested => Some(Reach::new(Level::Dead, "")),
			Some(_) => Some(Reach::new(
				Level::Off,
				format!("it is not evaluated as long as {quoted} has the value it has now"),
			)),
			None if tested => Some(Reach::new(
				Level::Guarded,
				format!(
					"it fails only if {quoted} lets evaluation get here, which the analysis cannot tell"
				),
			)),
			None => None,
		}
	}

	/// What a `null` name does to the value of the attribute that has it: in
	/// `{ ${if c then "a" else null} = value; }` the value is not evaluated
	/// if `c` is false.
	fn named(
		&self,
		eval: &mut Eval<'a, '_>,
		frame: &Frame<'a>,
		binding: ast::AttrpathValue<'a>,
		subjects: &[String],
	) -> Option<Reach> {
		for attr in binding.attrpath()?.attrs() {
			let ast::Attr::Dynamic(dynamic) = attr else {
				continue;
			};
			let Some(name) = dynamic.expr() else { continue };
			if static_attr(&attr).is_some() {
				continue;
			}
			eval.refuel(FUEL);
			let value = match frame.env(&name) {
				Some(env) => eval.eval(name, env),
				None => Value::Unknown,
			};
			let absent = matches!(value, Value::Null);
			if !absent && !matches!(value, Value::Unknown) {
				continue;
			}
			let test = Test {
				argument: false,
				certain: absent,
				exact: false,
			};
			let mut inner = strip_parens(name);
			if let Some((value, false)) = frame.meaning(inner) {
				inner = value;
			}
			let tested = frame.tests(inner, subjects, test, ALIASES);
			let quoted = frame.quote(name);
			if absent {
				return Some(if tested {
					Reach::new(Level::Dead, "")
				} else {
					Reach::new(
						Level::Off,
						format!(
							"it is not evaluated as long as {quoted}, the name of the attribute, is null"
						),
					)
				});
			}
			if tested {
				return Some(Reach::new(
					Level::Guarded,
					format!(
						"it is not evaluated if {quoted}, the name of the attribute, is null, which the analysis cannot tell"
					),
				));
			}
		}
		None
	}

	/// A test of the same value in another attribute of the set, which code
	/// that reads both may use as the condition: the `enable` of a service.
	fn sibling(
		&self,
		eval: &mut Eval<'a, '_>,
		frame: &Frame<'a>,
		set: ast::AttrSet<'a>,
		own: ast::AnyNode<'a>,
		subjects: &[String],
	) -> Option<Reach> {
		let mut candidates = Vec::new();
		for entry in set.entries() {
			match entry {
				ast::Entry::AttrpathValue(binding) if binding.id() != own.id() => {
					let name = binding.attrpath().map(|p| p.text());
					candidates.extend(name.zip(binding.value()));
				}
				ast::Entry::Inherit(inherit) if inherit.from().is_none() => {
					candidates.extend(inherit.attrs().filter_map(|attr| match attr {
						ast::Attr::Ident(ident) => Some((ident.text(), ast::Expr::Ident(ident))),
						_ => None,
					}));
				}
				_ => {}
			}
		}
		for (name, value) in candidates {
			if !frame.is_test(value, ALIASES) {
				continue;
			}
			eval.refuel(FUEL);
			let certain = frame
				.env(&value)
				.is_some_and(|env| eval.truth(value, env).is_some());
			let test = Test {
				argument: false,
				certain,
				exact: true,
			};
			if frame.tests(value, subjects, test, ALIASES) {
				return Some(Reach::new(
					Level::Guarded,
					format!(
						"the attribute `{}` beside it tests the same value, so code that uses the set may not evaluate this",
						snippet(name)
					),
				));
			}
		}
		None
	}

	/// The condition around every use of an attribute of a `rec` set in the
	/// set itself. Other code may still read the attribute.
	fn used_in_rec(
		&self,
		eval: &mut Eval<'a, '_>,
		frame: &Frame<'a>,
		def: DefId,
		subjects: &[String],
	) -> Option<Reach> {
		let scope = frame.names.scopes.defs[def].scope;
		let set = frame.names.scopes.scopes[scope].node?.id();
		let mut weakest: Option<Reach> = None;
		for site in frame.names.uses_of(def) {
			let mut child = *site;
			let mut found: Option<Reach> = None;
			while let Some(parent) = child.parent()
				&& parent.id() != set
			{
				if let Some(expr) = parent.cast::<ast::Expr>()
					&& let Some(reach) = self.step(eval, frame, expr, child, None, subjects)
					&& found.as_ref().is_none_or(|f| f.level < reach.level)
				{
					found = Some(reach);
				}
				child = parent;
			}
			let found = found?;
			if weakest.as_ref().is_none_or(|w| found.level < w.level) {
				weakest = Some(found);
			}
		}
		weakest.map(|_| {
			Reach::new(
				Level::Guarded,
				format!(
					"the set uses `{}` only behind a condition, but other code may read the attribute",
					frame.names.scopes.defs[def].name
				),
			)
		})
	}

	/// Whether evaluation reaches `site`, for a fault of the values named
	/// `subjects`.
	pub fn reach(
		&self,
		eval: &mut Eval<'a, '_>,
		frame: &Frame<'a>,
		site: ast::AnyNode<'a>,
		subjects: &[String],
	) -> Reach {
		self.search(eval, frame, vec![site], subjects)
	}

	/// The weakest obstacle on any way from one of `sites` to the top of the
	/// frame.
	fn search(
		&self,
		eval: &mut Eval<'a, '_>,
		frame: &Frame<'a>,
		sites: Vec<ast::AnyNode<'a>>,
		subjects: &[String],
	) -> Reach {
		// The ways to follow, those with the weakest obstacle first. Obstacles
		// only grow, so the first one to arrive has the weakest.
		let mut open: BTreeMap<(Level, usize), (At<'a>, Reach)> = BTreeMap::new();
		for site in sites {
			open.insert(
				(Level::Live, open.len()),
				(At::Site(site), Reach::new(Level::Live, "")),
			);
		}
		let mut serial = open.len();
		let mut followed = HashSet::new();
		let mut unused = None;
		let mut dead = false;
		while let Some((_, (at, mut reach))) = open.pop_first() {
			let At::Site(mut child) = at else {
				return reach;
			};
			// The set written out that `child` is an attribute of, and which.
			let mut inside: Option<(u32, String)> = None;
			let mut next = Vec::new();
			loop {
				if Some(child.id()) == frame.root {
					next.push(At::Top);
					break;
				}
				let Some(parent) = child.parent() else {
					next.push(At::Top);
					break;
				};
				let mut found = Vec::new();
				let mut bindings = Vec::new();
				let attribute = inside
					.as_ref()
					.filter(|(set, _)| {
						child
							.cast::<ast::Expr>()
							.is_some_and(|e| strip_parens(e).id() == *set)
					})
					.map(|(_, name)| name.clone());
				let attribute = attribute.as_deref();
				if let Some(expr) = parent.cast::<ast::Expr>() {
					found.extend(self.step(eval, frame, expr, child, attribute, subjects));
				}
				if let Some(binding) = parent.cast::<ast::AttrpathValue>()
					&& child.cast::<ast::Attrpath>().is_none()
				{
					found.extend(self.named(eval, frame, binding, subjects));
					if let Some(set) = parent.parent().and_then(|p| p.cast::<ast::AttrSet>()) {
						found.extend(self.sibling(eval, frame, set, parent, subjects));
						let name = binding
							.attrpath()
							.and_then(|p| p.attrs().next())
							.and_then(|a| static_attr(&a));
						// Other attributes of a `rec` set may read this one.
						inside = name
							.filter(|_| set.rec_token().is_none())
							.map(|name| (set.id(), name));
					}
				}
				if let Some(defs) = frame.names.bound.get(&parent.id())
					&& child.cast::<ast::Attrpath>().is_none()
				{
					// A name in `inherit` is one binding; the set it is read
					// from is part of all of them.
					let own =
						|def: &&DefId| frame.names.scopes.defs[**def].range == child.text_range();
					bindings = match defs.iter().find(own) {
						Some(def) => vec![*def],
						None => defs.clone(),
					};
				}
				let is_let = bindings
					.first()
					.is_some_and(|def| frame.names.scopes.defs[*def].kind == DefKind::Let);
				if !is_let {
					for def in bindings.drain(..) {
						found.extend(self.used_in_rec(eval, frame, def, subjects));
					}
				}
				for obstacle in found {
					if obstacle.level > reach.level {
						reach = obstacle;
					}
				}
				if reach.level == Level::Dead {
					dead = true;
					break;
				}
				if is_let {
					for def in bindings {
						// The binding is the set, and not one with more
						// attributes defined elsewhere.
						let attribute = attribute.filter(|_| frame.names.definition(def).is_some());
						let uses: Vec<_> = frame
							.names
							.uses_of(def)
							.iter()
							.filter(|site| may_read(**site, attribute))
							.copied()
							.collect();
						if uses.is_empty() {
							let name = &frame.names.scopes.defs[def].name;
							unused = Some(match attribute {
								Some(attribute) => format!(
									"no use of the `let` binding `{name}` reads its attribute `{attribute}`"
								),
								None => format!("the `let` binding `{name}` has no use"),
							});
						}
						if followed.insert((def, attribute.map(str::to_owned))) {
							next.extend(uses.into_iter().map(At::Site));
						}
					}
					break;
				}
				// The names in the body of a `with` that its set may supply.
				if let (Some(with), Some(name)) = (parent.cast::<ast::With>(), attribute)
					&& with.namespace().is_some_and(|set| set.id() == child.id())
				{
					let sites = frame.names.supplied_by(with, name);
					if sites.is_empty() {
						unused = Some(format!(
							"no name in the body of the `with` reads the attribute `{name}`"
						));
					}
					next.extend(sites.into_iter().map(At::Site));
					break;
				}
				child = parent;
			}
			for at in next {
				open.insert((reach.level, serial), (at, reach.clone()));
				serial += 1;
			}
		}
		match unused {
			Some(reason) => Reach::new(Level::Off, format!("it is not evaluated: {reason}")),
			None if dead => Reach::new(Level::Dead, ""),
			None => Reach::new(
				Level::Off,
				"it is not evaluated: the `let` bindings it is in are used only by each other",
			),
		}
	}

	/// Whether evaluating the frame's body always evaluates `node`.
	pub fn is_forced(
		&self,
		eval: &mut Eval<'a, '_>,
		frame: &Frame<'a>,
		node: ast::AnyNode<'a>,
	) -> bool {
		let mut open = vec![node];
		let mut followed = HashSet::new();
		while let Some(mut child) = open.pop() {
			loop {
				if Some(child.id()) == frame.root {
					return true;
				}
				let Some(parent) = child.parent() else {
					break;
				};
				if let Some(expr) = parent.cast::<ast::Expr>() {
					if !self.forces(eval, frame, expr, child) {
						break;
					}
				} else if parent.cast::<ast::AttrpathValue>().is_some() {
					let defs = frame.names.bound.get(&parent.id());
					for def in defs.into_iter().flatten() {
						let is_let = frame.names.scopes.defs[*def].kind == DefKind::Let
							&& frame.names.definition(*def).is_some();
						if is_let && followed.insert(*def) {
							open.extend_from_slice(frame.names.uses_of(*def));
						}
					}
					break;
				} else if parent.cast::<ast::Interpol>().is_none() {
					break;
				}
				child = parent;
			}
		}
		false
	}

	/// Whether evaluating `parent` always evaluates `child`.
	fn forces(
		&self,
		eval: &mut Eval<'a, '_>,
		frame: &Frame<'a>,
		parent: ast::Expr<'a>,
		child: ast::AnyNode<'a>,
	) -> bool {
		let is = |expr: Option<ast::Expr<'a>>| expr.is_some_and(|e| e.id() == child.id());
		let mut truth = |condition: Option<ast::Expr<'a>>| {
			eval.refuel(FUEL);
			eval.truth(condition?, frame.env(&parent)?)
		};
		match parent {
			ast::Expr::Paren(_)
			| ast::Expr::Assert(_)
			| ast::Expr::Str(_)
			| ast::Expr::PathAbs(_)
			| ast::Expr::PathRel(_)
			| ast::Expr::PathHome(_)
			| ast::Expr::UnaryOp(_) => true,
			ast::Expr::LetIn(e) => is(e.body()),
			ast::Expr::With(e) => is(e.body()),
			ast::Expr::Select(e) => is(e.expr()),
			ast::Expr::HasAttr(e) => is(e.expr()),
			ast::Expr::IfElse(e) => {
				is(e.condition())
					|| is(e.body()) && truth(e.condition()) == Some(true)
					|| is(e.else_body()) && truth(e.condition()) == Some(false)
			}
			ast::Expr::BinOp(op) => match op.operator() {
				Some(kind @ (BinOpKind::And | BinOpKind::Or | BinOpKind::Implication)) => {
					is(op.lhs()) || truth(op.lhs()) == Some(!short_circuit(kind).0)
				}
				Some(_) => true,
				None => false,
			},
			ast::Expr::Apply(apply) => {
				if is(apply.lambda()) {
					return true;
				}
				let (function, arguments) = whole_call(apply);
				let index = arguments.iter().position(|a| a.id() == child.id());
				let (Some(function), Some(index), Some(env)) = (function, index, frame.env(&apply))
				else {
					return false;
				};
				eval.refuel(FUEL);
				match eval.eval(function, env) {
					Value::Builtin(name, given) => {
						let arity = crate::builtins::function(name).map_or(0, |(_, n)| n);
						given.is_empty()
							&& arguments.len() >= arity
							&& crate::builtins::evaluates(name, index)
					}
					_ => false,
				}
			}
			_ => false,
		}
	}
}

/// The body of a function with the arguments of one call.
pub struct Body<'a> {
	pub expr: ast::Expr<'a>,
	pub env: EnvId,
	/// How many of the arguments the functions around the body take.
	pub taken: usize,
	/// The parameters of the first argument.
	first: Vec<DefId>,
	pub file: FileId,
	pub frame: Frame<'a>,
}

impl<'a> Body<'a> {
	/// Note the environments in the body for a search of the frame.
	fn record(&mut self, eval: &mut Eval<'a, '_>) {
		let mut envs = Envs::default();
		walk(eval, self.expr, self.env, &mut |_, node, env| {
			envs.visit(node, env);
			true
		});
		self.frame.envs = Rc::new(envs);
	}
}

/// Whether a use of a parameter may read attribute `name` of its value, or
/// the value itself.
fn may_read(site: ast::AnyNode<'_>, name: Option<&str>) -> bool {
	let Some(parent) = site.parent() else {
		return true;
	};
	let Some(name) = name else { return true };
	if parent.cast::<ast::HasAttr>().is_some() {
		return false;
	}
	let Some(select) = parent
		.cast::<ast::Select>()
		.filter(|select| select.expr().is_some_and(|base| base.id() == site.id()))
	else {
		return true;
	};
	let first = select
		.attrpath()
		.and_then(|path| path.attrs().next())
		.and_then(|attr| static_attr(&attr));
	first.is_none_or(|first| first == name)
}
