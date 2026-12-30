//! How builtins start without a generator, once their strict arguments are
//! evaluated and checked. Each function agrees with the generator of the same
//! builtin, which it leaves every failure to.

use std::rc::Rc;

use rustc_hash::{FxHashMap, FxHashSet};

use super::{ArgumentType, BuiltinState, argument_matches, match_groups, substring};
use crate::NixContext;
use crate::value::{CoercionKind, NixString, Thunk, Value};
use crate::vm::native;
use crate::vm::tasks::{Begin, Body, Loop, Native, Need, ready, settle};
use codemap::Span;

/// Take the list argument the argument plan has checked.
macro_rules! list {
	($value:expr) => {
		match &$value {
			Value::List(list) => list.clone(),
			_ => unreachable!("the argument steps check the list"),
		}
	};
}

fn take(value: &mut Value) -> Value {
	std::mem::replace(value, Value::Null)
}

/// Where a mapped function is applied: a lambda at its definition.
fn position(function: &Value, span: &dyn Fn() -> Span) -> Span {
	match function {
		Value::Closure(closure) if let Some(position) = closure.lambda().span => position,
		_ => span(),
	}
}

fn map(args: &mut [Value], span: &dyn Fn() -> Span) -> Begin {
	let list = list!(args[1]);
	if list.is_empty() {
		return Begin::Done(Ok(Value::List(list)));
	}
	if !settle(&mut args[0]) {
		return Begin::Need(
			0,
			Need::Force(Some(
				"while evaluating the first argument passed to builtins.map",
			)),
		);
	}
	if !argument_matches(&args[0], ArgumentType::Function) {
		return Begin::Generator;
	}
	let function = take(&mut args[0]);
	let position = position(&function, span);
	args[1] = Value::Null;
	let lambda = Thunk::map_lambda(function, position);
	let mut out = Vec::with_capacity(list.len());
	for value in list {
		out.push(Value::Thunk(Thunk::mapped_value(lambda.clone(), value)));
	}
	Begin::Done(Ok(Value::List(out.into())))
}

fn gen_list(args: &mut [Value], span: &dyn Fn() -> Span) -> Begin {
	let Value::Integer(length) = args[1] else {
		return Begin::Generator;
	};
	let mut out = Vec::new();
	if !usize::try_from(length).is_ok_and(|count| out.try_reserve_exact(count).is_ok()) {
		return Begin::Generator;
	}
	if !settle(&mut args[0]) {
		return Begin::Need(
			0,
			Need::Force(Some(
				"while evaluating the first argument passed to builtins.genList",
			)),
		);
	}
	if !argument_matches(&args[0], ArgumentType::Function) {
		return Begin::Generator;
	}
	let function = take(&mut args[0]);
	let position = position(&function, span);
	let lambda = Thunk::map_lambda(function, position);
	for index in 0..length {
		out.push(Value::Thunk(Thunk::mapped_value(
			lambda.clone(),
			index.into(),
		)));
	}
	Begin::Done(Ok(Value::List(out.into())))
}

fn substring_of(args: &mut [Value], _: &dyn Fn() -> Span) -> Begin {
	match (&args[0], &args[1], &args[2]) {
		(Value::Integer(start), Value::Integer(length), Value::String(string)) => {
			Begin::Done(substring(string, *start, *length))
		}
		_ => Begin::Generator,
	}
}

fn string_length(args: &mut [Value], _: &dyn Fn() -> Span) -> Begin {
	if !settle(&mut args[0]) {
		return Begin::Need(0, Need::Enter);
	}
	match &args[0] {
		Value::String(string) => Begin::Done(Ok(Value::Integer(string.len() as i64))),
		_ => Begin::Generator,
	}
}

fn less_than(args: &mut [Value], _: &dyn Fn() -> Span) -> Begin {
	match native::compare(&args[0], &args[1]) {
		Some(ordering) => Begin::Done(Ok(Value::Bool(ordering.is_lt()))),
		None => Begin::Generator,
	}
}

fn to_string(args: &mut [Value], _: &dyn Fn() -> Span) -> Begin {
	if !settle(&mut args[0]) {
		return Begin::Need(0, Need::Force(None));
	}
	let kind = CoercionKind {
		strong: true,
		import_paths: false,
	};
	match native::coerce(&args[0], kind) {
		Some(value) => Begin::Done(Ok(value)),
		None => Begin::Generator,
	}
}

fn seq(args: &mut [Value], _: &dyn Fn() -> Span) -> Begin {
	if !settle(&mut args[1]) {
		return Begin::Need(1, Need::Force(None));
	}
	Begin::Done(Ok(take(&mut args[1])))
}

fn add_error_context(args: &mut [Value], _: &dyn Fn() -> Span) -> Begin {
	match ready(take(&mut args[1])) {
		Ok(value) if !value.is_catchable() => Begin::Done(Ok(value)),
		Ok(value) => Begin::Context(take(&mut args[0]), value),
		Err(thunk) => Begin::Context(take(&mut args[0]), Value::Thunk(thunk)),
	}
}

fn looped(list: &Value, body: Body) -> Begin {
	Begin::Loop(Loop::new(list!(*list), body))
}

fn all(args: &mut [Value], _: &dyn Fn() -> Span) -> Begin {
	let predicate = take(&mut args[0]);
	looped(
		&args[1],
		Body::Test {
			predicate,
			any: false,
		},
	)
}

fn any(args: &mut [Value], _: &dyn Fn() -> Span) -> Begin {
	let predicate = take(&mut args[0]);
	looped(
		&args[1],
		Body::Test {
			predicate,
			any: true,
		},
	)
}

fn filter(args: &mut [Value], _: &dyn Fn() -> Span) -> Begin {
	let predicate = take(&mut args[0]);
	let out = vec![];
	looped(&args[1], Body::Filter { predicate, out })
}

fn concat_map(args: &mut [Value], _: &dyn Fn() -> Span) -> Begin {
	let function = take(&mut args[0]);
	let out = vec![];
	looped(&args[1], Body::ConcatMap { function, out })
}

fn concat_lists(args: &mut [Value], _: &dyn Fn() -> Span) -> Begin {
	looped(&args[0], Body::ConcatLists { out: vec![] })
}

fn cat_attrs(args: &mut [Value], _: &dyn Fn() -> Span) -> Begin {
	let Value::String(key) = take(&mut args[0]) else {
		return Begin::Generator;
	};
	looped(&args[1], Body::CatAttrs { key, out: vec![] })
}

fn fold(args: &mut [Value], _: &dyn Fn() -> Span) -> Begin {
	let (operator, accumulator) = (take(&mut args[0]), take(&mut args[1]));
	looped(
		&args[2],
		Body::Fold {
			operator,
			accumulator,
			applied: false,
		},
	)
}

fn list_to_attrs(args: &mut [Value], _: &dyn Fn() -> Span) -> Begin {
	let list = list!(args[0]);
	let bindings = Vec::with_capacity(list.len());
	Begin::Loop(Loop::new(
		list,
		Body::ListToAttrs {
			bindings,
			entry: None,
		},
	))
}

fn remove_attrs(args: &mut [Value], _: &dyn Fn() -> Span) -> Begin {
	let Value::Attrs(attrs) = take(&mut args[0]) else {
		return Begin::Generator;
	};
	let names = FxHashSet::default();
	looped(&args[1], Body::RemoveAttrs { attrs, names })
}

fn elem(args: &mut [Value], _: &dyn Fn() -> Span) -> Begin {
	// Kept as it is: a function equals itself only as the same value cell.
	let needle = take(&mut args[0]);
	looped(&args[1], Body::Elem { needle })
}

fn concat_strings_sep(args: &mut [Value], _: &dyn Fn() -> Span) -> Begin {
	let Value::String(mut separator) = take(&mut args[0]) else {
		return Begin::Generator;
	};
	let mut context = NixContext::new();
	if let Some(own) = separator.take_context() {
		context.extend(*own);
	}
	looped(
		&args[1],
		Body::Join {
			separator,
			context,
			out: Default::default(),
		},
	)
}

fn zip_attrs_with(args: &mut [Value], span: &dyn Fn() -> Span) -> Begin {
	let function = take(&mut args[0]);
	let span = position(&function, span);
	looped(
		&args[1],
		Body::Zip {
			function,
			merged: FxHashMap::<NixString, Vec<Value>>::default(),
			span,
		},
	)
}

/// Register the native starts of builtins that have one.
pub(super) fn attach(builtins: &mut [(&'static str, Value)], state: &Rc<BuiltinState>) {
	for (name, value) in builtins {
		let start: Native = match *name {
			"map" => Rc::new(map),
			"genList" => Rc::new(gen_list),
			"substring" => Rc::new(substring_of),
			"stringLength" => Rc::new(string_length),
			"lessThan" => Rc::new(less_than),
			"toString" => Rc::new(to_string),
			"seq" => Rc::new(seq),
			"all" => Rc::new(all),
			"any" => Rc::new(any),
			"filter" => Rc::new(filter),
			"concatMap" => Rc::new(concat_map),
			"concatLists" => Rc::new(concat_lists),
			"catAttrs" => Rc::new(cat_attrs),
			"foldl'" => Rc::new(fold),
			"listToAttrs" => Rc::new(list_to_attrs),
			"removeAttrs" => Rc::new(remove_attrs),
			"elem" => Rc::new(elem),
			"concatStringsSep" => Rc::new(concat_strings_sep),
			"zipAttrsWith" => Rc::new(zip_attrs_with),
			"match" => {
				let state = state.clone();
				Rc::new(move |args: &mut [Value], _: &dyn Fn() -> Span| {
					let Value::String(pattern) = &args[0] else {
						return Begin::Generator;
					};
					// An invalid pattern wins over a failing subject.
					let Ok(regex) = state.get_regex(pattern.as_bytes()) else {
						return Begin::Generator;
					};
					if !settle(&mut args[1]) {
						return Begin::Need(
							1,
							Need::Force(Some(
								"while evaluating the second argument passed to builtins.match",
							)),
						);
					}
					match &args[1] {
						Value::String(subject) => {
							Begin::Done(Ok(match_groups(&regex, subject.as_bytes())))
						}
						_ => Begin::Generator,
					}
				})
			}
			_ => continue,
		};
		set(value, start);
	}
}

/// [`attach`] for the builtins of `placeholders`.
pub(super) fn attach_placeholders(builtins: &mut [(&'static str, Value)]) {
	for (name, value) in builtins {
		if *name == "addErrorContext" {
			set(value, Rc::new(add_error_context));
		}
	}
}

fn set(value: &mut Value, start: Native) {
	if let Value::Builtin(builtin) = value {
		*builtin = builtin.clone().with_native(start);
	}
}
