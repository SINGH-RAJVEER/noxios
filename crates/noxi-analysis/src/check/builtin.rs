//! Calls of builtins: their arguments, and the calls that they make with
//! elements of a list or a set.

use std::rc::Rc;

use noxi_eval::syntax::ast::{self, AstNode};

use super::{Checker, FUEL, Finding, coercible, range};
use crate::builtins::{self, Accepts};
use crate::diag::{Diagnostic, Severity, closest, snippet};
use crate::eval::{EnvId, Eval, ThunkId, Value, strip_parens};
use crate::guard::{Frame, Subject};
use crate::scope::static_attr;

/// How many elements the calls that a builtin makes are checked for.
const ELEMENTS: usize = 8;

/// An argument: how it is written, if that is known here, and its value.
pub type Argument<'a> = (Option<ast::Expr<'a>>, ThunkId);

/// The calls that a builtin makes.
struct Calls<'a> {
	/// The arguments of each one.
	calls: Vec<Vec<Argument<'a>>>,
	/// Whether evaluating the call of the builtin evaluates them.
	strict: bool,
}

const ORDINALS: [&str; 3] = ["first", "second", "third"];

/// How deep the values of `outPath` are followed.
const OUT_PATHS: u32 = 8;

/// Whether a value is certainly not one of those that a builtin takes.
fn rejected<'a>(eval: &mut Eval<'a, '_>, accepts: Accepts, value: &Value<'a>, depth: u32) -> bool {
	let lacks_functor = |eval: &Eval<'a, '_>| match value {
		Value::Set(set) => {
			let set = eval.set(*set);
			set.complete && !set.fields.contains_key("__functor")
		}
		_ => false,
	};
	let is_function = matches!(value, Value::Lambda(..) | Value::Builtin(..));
	if matches!(value, Value::Unknown) {
		return false;
	}
	match accepts {
		Accepts::Any => false,
		Accepts::Set => !matches!(value, Value::Set(_)),
		Accepts::List => !matches!(value, Value::List(_)),
		Accepts::Function => match value {
			Value::Set(_) => lacks_functor(eval),
			_ => !is_function,
		},
		Accepts::Lambda => !is_function,
		Accepts::Integer => !matches!(value, Value::Int(_)),
		Accepts::Number => !value.is_number(),
		Accepts::Str => !matches!(value, Value::Str(_)),
		Accepts::StrOrSet => !matches!(value, Value::Str(_) | Value::Set(_)),
		Accepts::Tree => !matches!(value, Value::Str(_) | Value::Path(_) | Value::Set(_)),
		Accepts::Json => is_function,
		Accepts::Text | Accepts::Printable => {
			let any = accepts == Accepts::Printable;
			if coercible(eval, value, any) == Some(false) {
				return true;
			}
			// `outPath` becomes a string in the same way.
			let Value::Set(set) = value else { return false };
			let set = eval.set(*set);
			if !set.complete || set.fields.contains_key("__toString") || depth == 0 {
				return false;
			}
			let Some(path) = set.fields.get("outPath").map(|field| field.thunk) else {
				return false;
			};
			let path = eval.force(path);
			rejected(eval, accepts, &path, depth - 1)
		}
	}
}

/// The elements of a list as they are written, if `list` is one with `len`.
fn written<'a>(list: Option<ast::Expr<'a>>, len: usize) -> Vec<Option<ast::Expr<'a>>> {
	if let Some(ast::Expr::List(list)) = list.map(strip_parens)
		&& list.items().count() == len
	{
		return list.items().map(Some).collect();
	}
	vec![None; len]
}

impl<'a> Checker<'a> {
	/// Check the arguments of a builtin that `apply` gives its last one.
	pub(super) fn builtin(
		&mut self,
		eval: &mut Eval<'a, '_>,
		name: &'static str,
		given: &Rc<[ThunkId]>,
		apply: ast::Apply<'a>,
		env: EnvId,
	) {
		let (Some(function), Some(last)) = (apply.lambda(), apply.argument()) else {
			return;
		};
		if builtins::function(name).is_none_or(|(_, arity)| given.len() + 1 != arity) {
			return;
		}
		let last_thunk = eval.expr_thunk(last, env);
		let mut arguments: Vec<Argument<'a>> = given.iter().map(|thunk| (None, *thunk)).collect();
		arguments.push((Some(last), last_thunk));
		// The arguments before that are written in the same call.
		let mut callee = function;
		for index in (0..given.len()).rev() {
			let ast::Expr::Apply(inner) = strip_parens(callee) else {
				break;
			};
			let (Some(before), Some(argument)) = (inner.lambda(), inner.argument()) else {
				break;
			};
			match self.value(eval, before, env) {
				Value::Builtin(same, fewer) if same == name && fewer.len() == index => {}
				_ => break,
			}
			arguments[index].0 = Some(argument);
			callee = before;
		}
		// The call may end with a `throw` in one argument before it looks at
		// another one.
		let mut written = arguments.iter().filter_map(|(expr, _)| *expr);
		if written.any(|expr| eval.stops(expr, env)) {
			return;
		}
		let thunks: Vec<ThunkId> = arguments.iter().map(|(_, thunk)| *thunk).collect();
		let mut values = Vec::new();
		for thunk in &thunks {
			eval.refuel(FUEL);
			values.push(eval.force(*thunk));
		}
		if name == "lessThan" {
			let left = arguments[0].0.unwrap_or(function);
			self.compared(&apply, name, (left, &values[0]), (last, &values[1]));
			return;
		}
		for (index, value) in values.iter().enumerate() {
			eval.refuel(FUEL);
			if !eval.certainly_evaluates(name, index, &thunks) {
				continue;
			}
			let accepts = builtins::argument(name, index).1;
			if rejected(eval, accepts, value, OUT_PATHS) {
				let is_swapped = values.len() == 2 && {
					let other = builtins::argument(name, 1 - index).1;
					let of_other = &values[1 - index];
					!matches!(of_other, Value::Unknown)
						&& accepts != other
						&& !rejected(eval, accepts, of_other, OUT_PATHS)
						&& !rejected(eval, other, value, OUT_PATHS)
				};
				let kind = value.describe().unwrap_or("another value");
				let what = match arguments[index].0 {
					Some(expr) => format!("`{}` is {kind}", snippet(expr.text())),
					None => format!("it is {kind}"),
				};
				let mut notes = Vec::new();
				if is_swapped {
					notes.push("the arguments may be in the wrong order".to_owned());
				}
				self.argument(
					apply,
					arguments[index].0,
					"invalid-argument",
					format!(
						"{} must be {}, but {what}",
						named(name, index),
						accepts.describe()
					),
					notes,
				);
				return;
			}
			if self.elements(eval, (name, index), (apply, env), arguments[index].0, value) {
				return;
			}
		}
		self.particular(eval, name, (apply, env), &arguments, &values);
	}

	/// Check the elements of a list in argument `index`, if the builtin
	/// evaluates all of them. Returns whether one is wrong.
	fn elements(
		&mut self,
		eval: &mut Eval<'a, '_>,
		(name, index): (&str, usize),
		(apply, env): (ast::Apply<'a>, EnvId),
		argument: Option<ast::Expr<'a>>,
		value: &Value<'a>,
	) -> bool {
		let (Some(accepts), Value::List(Some(items))) = (builtins::elements(name, index), value)
		else {
			return false;
		};
		for (item, expr) in items.iter().zip(written(argument, items.len())) {
			if expr.is_some_and(|expr| eval.stops(expr, env)) {
				return false;
			}
			eval.refuel(FUEL);
			let item = eval.force(*item);
			if !rejected(eval, accepts, &item, OUT_PATHS) {
				continue;
			}
			let kind = item.describe().unwrap_or("another value");
			let what = match expr {
				Some(expr) => format!("`{}` is {kind}", snippet(expr.text())),
				None => format!("one is {kind}"),
			};
			self.argument(
				apply,
				expr.or(argument),
				"invalid-argument",
				format!(
					"each element of {} must be {}, but {what}",
					named(name, index),
					accepts.describe()
				),
				Vec::new(),
			);
			return true;
		}
		false
	}

	/// What some builtins need besides the right kinds of values.
	fn particular(
		&mut self,
		eval: &mut Eval<'a, '_>,
		name: &str,
		(apply, env): (ast::Apply<'a>, EnvId),
		arguments: &[Argument<'a>],
		values: &[Value<'a>],
	) {
		match (name, values) {
			("getAttr", [Value::Str(Some(attr)), Value::Set(set)]) => {
				let set = eval.set(*set);
				if !set.complete || set.fields.contains_key(&**attr) {
					return;
				}
				let similar = closest(attr, set.fields.keys().map(String::as_str));
				let notes = similar.map(|name| format!("did you mean `{name}`?"));
				self.argument(
					apply,
					arguments[0].0,
					"missing-attribute",
					format!(
						"`getAttr` reads attribute `{attr}`, which is missing from the set, whose attributes are all known"
					),
					notes.into_iter().collect(),
				);
			}
			("head" | "tail", [Value::List(Some(items))]) if items.is_empty() => self.argument(
				apply,
				arguments[0].0,
				"invalid-argument",
				format!("`{name}` is called with an empty list"),
				Vec::new(),
			),
			("elemAt", [Value::List(Some(items)), Value::Int(Some(at))])
				if usize::try_from(*at).map_or(true, |at| at >= items.len()) =>
			{
				let message = format!(
					"`elemAt` reads element {at} of a list with {} elements, counted from 0",
					items.len()
				);
				self.argument(
					apply,
					arguments[1].0,
					"invalid-argument",
					message,
					Vec::new(),
				);
			}
			("listToAttrs", [Value::List(Some(items))]) => {
				let exprs = written(arguments[0].0, items.len());
				for (at, (item, expr)) in items.iter().zip(exprs).enumerate() {
					if expr.is_some_and(|expr| eval.stops(expr, env)) {
						return;
					}
					eval.refuel(FUEL);
					let Value::Set(set) = eval.force(*item) else {
						continue;
					};
					let set = eval.set(set);
					let lacks = |name: &str| set.complete && !set.fields.contains_key(name);
					// The value of a name that comes again is not read.
					let lacking = match (lacks("name"), at == 0 && lacks("value")) {
						(true, _) => "name",
						(_, true) => "value",
						_ => {
							let Some(field) = set.fields.get("name") else {
								continue;
							};
							let thunk = field.thunk;
							let name = eval.force(thunk);
							if !rejected(eval, Accepts::Str, &name, 0) {
								continue;
							}
							let kind = name.describe().unwrap_or("another value");
							self.argument(
								apply,
								expr.or(arguments[0].0),
								"invalid-argument",
								format!(
									"the `name` in each element for `listToAttrs` must be a string, but one is {kind}"
								),
								Vec::new(),
							);
							return;
						}
					};
					self.argument(
						apply,
						expr.or(arguments[0].0),
						"missing-attribute",
						format!(
							"`listToAttrs` reads attribute `{lacking}` of each element, which is missing from one"
						),
						Vec::new(),
					);
					return;
				}
			}
			_ => {}
		}
	}

	/// Report a fault of an argument of `apply`, which fails for it.
	fn argument(
		&mut self,
		apply: ast::Apply<'a>,
		argument: Option<ast::Expr<'a>>,
		code: &'static str,
		message: String,
		notes: Vec<String>,
	) {
		let at = argument.unwrap_or(ast::Expr::Apply(apply));
		let mut diagnostic = Diagnostic::new(range(&at), Severity::Error, code, message);
		diagnostic.notes = notes;
		// Without the argument, only the function has a name here.
		let about = argument.or(apply.lambda()).into_iter();
		let about = about.map(|expr| Subject::new(expr, "")).collect();
		self.push(diagnostic, apply.any(), about);
	}

	/// The calls that builtin `name` makes of its first argument, for the
	/// elements that are known.
	fn calls_of(
		&mut self,
		eval: &mut Eval<'a, '_>,
		name: &str,
		arguments: &[Argument<'a>],
	) -> Option<Calls<'a>> {
		eval.refuel(FUEL);
		let last = arguments.last()?;
		if name == "genList" {
			let Value::Int(Some(len)) = eval.force(last.1) else {
				return None;
			};
			let calls = (0..len.min(ELEMENTS as i64))
				.map(|at| vec![(None, eval.value_thunk(Value::Int(Some(at))))])
				.collect();
			return Some(Calls {
				calls,
				strict: false,
			});
		}
		if name == "mapAttrs" {
			let Value::Set(set) = eval.force(last.1) else {
				return None;
			};
			let fields = eval.set(set).fields.iter().take(ELEMENTS);
			let fields: Vec<_> = fields
				.map(|(name, field)| (name.clone(), field.thunk))
				.collect();
			// The values that the set has where it is written.
			let mut values = Vec::new();
			if let Some(ast::Expr::AttrSet(set)) = last.0.map(strip_parens) {
				for binding in ast::HasEntry::attrpath_values(&set) {
					let Some(path) = binding.attrpath() else {
						continue;
					};
					let mut attrs = path.attrs();
					if let (Some(attr), None) = (attrs.next(), attrs.next())
						&& let (Some(name), Some(value)) = (static_attr(&attr), binding.value())
					{
						values.push((name, value));
					}
				}
			}
			let calls = fields
				.into_iter()
				.map(|(name, thunk)| {
					let written = values.iter().find(|(other, _)| *other == name);
					let value = (written.map(|(_, value)| *value), thunk);
					let name = Value::Str(Some(Rc::from(name)));
					vec![(None, eval.value_thunk(name)), value]
				})
				.collect();
			return Some(Calls {
				calls,
				strict: false,
			});
		}
		let count = match name {
			"map" | "filter" | "partition" | "groupBy" | "concatMap" | "foldl'" => ELEMENTS,
			// They stop at the first element that decides the result.
			"any" | "all" => 1,
			_ => return None,
		};
		let Value::List(Some(items)) = eval.force(last.1) else {
			return None;
		};
		let elements = written(last.0, items.len());
		let elements = elements.into_iter().zip(items.iter().copied()).take(count);
		let calls = if name == "foldl'" {
			let mut so_far = arguments[1];
			elements
				.map(|element| {
					let call = vec![so_far, element];
					let partial = eval.apply_thunk(arguments[0].1, so_far.1);
					so_far = (None, eval.apply_thunk(partial, element.1));
					call
				})
				.collect()
		} else {
			elements.map(|element| vec![element]).collect()
		};
		Some(Calls {
			calls,
			strict: name != "map",
		})
	}

	/// Check the calls that builtin `name` makes when `apply` is evaluated,
	/// which gives it `rest` after the arguments `given`.
	pub(super) fn higher_order(
		&mut self,
		eval: &mut Eval<'a, '_>,
		frame: &Frame<'a>,
		apply: ast::Apply<'a>,
		(name, given): (&'static str, &Rc<[ThunkId]>),
		rest: &[Argument<'a>],
	) -> Option<Finding<'a>> {
		let (_, arity) = builtins::function(name)?;
		let missing = arity.checked_sub(given.len())?;
		if rest.len() < missing {
			return None;
		}
		let (last, after) = rest.split_at(missing);
		let mut arguments: Vec<Argument<'a>> = given.iter().map(|thunk| (None, *thunk)).collect();
		arguments.extend(last);
		let mut lazy = None;
		if let Some(Calls { calls, strict }) = self.calls_of(eval, name, &arguments) {
			let list = arguments.last().and_then(|(expr, _)| *expr);
			let env = frame.env(&apply);
			for call in calls {
				// A `throw` ends the call of the builtin.
				let mut written = call.iter().filter_map(|(expr, _)| *expr);
				if strict
					&& let Some(env) = env
					&& written.any(|expr| eval.stops(expr, env))
				{
					break;
				}
				let found = self.made(eval, frame, apply, (arguments[0], &call, list), strict);
				match found {
					Some(finding) if strict && finding.fails.is_some() => return Some(finding),
					found => lazy = lazy.or(found),
				}
			}
		}
		if after.is_empty() {
			return lazy;
		}
		eval.refuel(FUEL);
		let mut value = Value::Builtin(name, given.clone());
		for (_, thunk) in last {
			value = eval.apply(value, *thunk);
		}
		match self.follow(eval, frame, apply, value, after, true) {
			Some(finding) if finding.fails.is_some() => Some(finding),
			found => lazy.or(found),
		}
	}

	/// Check one call that a builtin makes: first whether the function takes
	/// the arguments, and then its body. `list` is what the arguments that
	/// are not written are from.
	fn made(
		&mut self,
		eval: &mut Eval<'a, '_>,
		frame: &Frame<'a>,
		apply: ast::Apply<'a>,
		(function, arguments, list): (Argument<'a>, &[Argument<'a>], Option<ast::Expr<'a>>),
		strict: bool,
	) -> Option<Finding<'a>> {
		eval.refuel(FUEL);
		let first = eval.force(function.1);
		let mut callee = first.clone();
		for (written, thunk) in arguments {
			let Value::Lambda(lambda, _) = callee else {
				break;
			};
			if matches!(lambda.param(), Some(ast::Param::Pattern(_))) {
				let place = written.or(list).unwrap_or(ast::Expr::Apply(apply));
				let what = match written {
					Some(expr) => format!("`{}`", snippet(expr.text())),
					None => "what the builtin passes to it".to_owned(),
				};
				let value = eval.force(*thunk);
				let known = self.findings.len();
				self.current = strict.then(|| apply.any());
				let called = function.0.unwrap_or(ast::Expr::Apply(apply));
				self.pattern(eval, lambda, called, (place, &what), value);
				let mut found = self.findings.drain(known..);
				if let Some(mut finding) = found.next() {
					finding.site = Some(apply.any());
					if !strict {
						finding.diagnostic.severity = Severity::Warning;
						finding.diagnostic.message = format!(
							"a part of what this call returns fails when it is evaluated: {}",
							finding.diagnostic.message
						);
					}
					return Some(finding);
				}
			}
			eval.refuel(FUEL);
			callee = eval.apply(callee, *thunk);
		}
		self.follow(eval, frame, apply, first, arguments, strict)
	}
}

/// How messages name an argument of a builtin.
fn named(name: &str, index: usize) -> String {
	if builtins::function(name).is_some_and(|(_, arity)| arity == 1) {
		return format!("the argument of `{name}`");
	}
	match ORDINALS.get(index) {
		Some(ordinal) => format!("the {ordinal} argument of `{name}`"),
		None => format!("an argument of `{name}`"),
	}
}
