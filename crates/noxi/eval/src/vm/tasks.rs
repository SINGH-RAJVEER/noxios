//! Builtins that run on the VM's frame stack without a generator.
//!
//! A [`PendingBuiltin`](crate::value::PendingBuiltin) advances until it needs
//! the VM, and says what it needs with an [`Action`]. Its state is a plain
//! enum, so a builtin that suspends once per list element allocates once per
//! call, and moves no request or response in between.
//!
//! The generators remain the reference for everything unusual. Before a
//! builtin has called anything, it can always hand its arguments to its
//! generator, which finds them evaluated and raises the same error, with the
//! same trace, as if it had forced them itself. Observers and the recording
//! of explanations use the generators throughout.

use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::hash_map::Entry;

use bstr::BString;

use super::*;
use crate::NixContext;
use crate::builtins::{ArgumentType, argument_matches, check_argument, list_entry_name};
use crate::value::PendingBuiltin;

/// What a pending builtin needs before it can go on.
pub enum Action {
	/// Force a thunk, under a context frame if a hint is given.
	Force(Thunk, Option<&'static str>),
	/// Enter the code of a thunk without a `Force` frame, as a generator
	/// awaiting `Thunk::force_` does. The builtin stores the result itself.
	Enter(Thunk),
	/// Call an evaluated function with one argument.
	Call(Value, Value),
	/// Compare two values.
	Equal(Value, Value),
	/// Coerce a value to a string, under a context frame.
	Coerce(Value, CoercionKind, &'static str),
	/// Force the second value under the lazy error context of the first.
	Context(Value, Value),
	Done(Result<Value, ErrorKind>),
	/// Return an error that was evaluated before, under a context frame.
	Fail(Value, &'static str),
	/// Continue with a generator in this frame's place.
	Generator(Generator),
}

/// How a builtin starts once its strict arguments are evaluated.
pub(crate) enum Begin {
	Done(Result<Value, ErrorKind>),
	Loop(Loop),
	/// Force the argument at this index, then begin again.
	Need(usize, Need),
	Context(Value, Value),
	/// Leave the arguments to the builtin's generator.
	Generator,
}

pub(crate) enum Need {
	Force(Option<&'static str>),
	Enter,
}

pub(crate) type Native = Rc<dyn Fn(&mut [Value], &dyn Fn() -> Span) -> Begin>;

/// Force one strict argument, as the builtin macro's generated steps do.
#[derive(Clone, Copy, Debug)]
pub struct ArgumentStep {
	pub index: usize,
	/// The context frame while the argument is forced.
	pub hint: Option<&'static str>,
	pub check: Option<ArgumentType>,
	/// Skip the step if the argument at this index is an empty list.
	pub unless_empty: Option<usize>,
}

impl ArgumentStep {
	pub(crate) fn skipped(&self, args: &[Value]) -> bool {
		self.unless_empty
			.is_some_and(|index| matches!(&args[index], Value::List(list) if list.is_empty()))
	}

	pub(crate) fn accepts(&self, value: &Value) -> bool {
		self.check
			.is_none_or(|expected| argument_matches(value, expected))
	}
}

/// The value of an evaluated argument, or the thunk that must be forced.
#[inline]
pub(crate) fn ready(value: Value) -> Result<Value, Thunk> {
	match value {
		Value::Thunk(thunk) => thunk.force_if_evaluated(),
		value => Ok(value),
	}
}

/// Replace an evaluated thunk by its value. Whether `slot` is evaluated.
pub(crate) fn settle(slot: &mut Value) -> bool {
	if !matches!(slot, Value::Thunk(_)) {
		return true;
	}
	match ready(std::mem::replace(slot, Value::Null)) {
		Ok(value) => {
			*slot = value;
			true
		}
		Err(thunk) => {
			*slot = Value::Thunk(thunk);
			false
		}
	}
}

/// A builtin that handles the elements of a list one after another.
pub(crate) struct Loop {
	list: NixList,
	next: usize,
	body: Body,
}

pub(crate) enum Body {
	/// `all`, or `any`.
	Test {
		predicate: Value,
		any: bool,
	},
	Filter {
		predicate: Value,
		out: Vec<Value>,
	},
	ConcatMap {
		function: Value,
		out: Vec<Value>,
	},
	ConcatLists {
		out: Vec<Value>,
	},
	CatAttrs {
		key: NixString,
		out: Vec<Value>,
	},
	/// `foldl'`. `applied` once the operator has the accumulator.
	Fold {
		operator: Value,
		accumulator: Value,
		applied: bool,
	},
	/// `entry` is the element whose name is being forced.
	ListToAttrs {
		bindings: Vec<(NixString, Value, Option<Span>)>,
		entry: Option<NixAttrs>,
	},
	RemoveAttrs {
		attrs: NixAttrs,
		names: FxHashSet<NixString>,
	},
	Elem {
		needle: Value,
	},
	Join {
		separator: NixString,
		context: NixContext,
		out: BString,
	},
	Zip {
		function: Value,
		merged: FxHashMap<NixString, Vec<Value>>,
		/// The position of the call, for functions without one.
		span: Span,
	},
}

const REMOVE_ATTRS_HINT: &str =
	"while evaluating the values of the second argument passed to builtins.removeAttrs";

impl Loop {
	pub(crate) fn new(list: NixList, body: Body) -> Self {
		Self {
			list,
			next: 0,
			body,
		}
	}

	/// Continue with the value last asked for, or start.
	pub(crate) fn step(&mut self, value: Option<Value>) -> Action {
		self.run(value)
			.unwrap_or_else(|error| Action::Done(Err(error)))
	}

	fn run(&mut self, mut value: Option<Value>) -> Result<Action, ErrorKind> {
		loop {
			if let Some(value) = value.take() {
				let value = match ready(value) {
					// Forcing it anew would set the context of the names.
					Ok(value)
						if value.is_catchable()
							&& matches!(self.body, Body::RemoveAttrs { .. }) =>
					{
						return Ok(Action::Fail(value, REMOVE_ATTRS_HINT));
					}
					Ok(value) => value,
					Err(thunk) => {
						let hint = matches!(self.body, Body::RemoveAttrs { .. })
							.then_some(REMOVE_ATTRS_HINT);
						return Ok(Action::Force(thunk, hint));
					}
				};
				if let Some(action) = self.accept(value)? {
					return Ok(action);
				}
			}
			let Some(element) = self.list.get(self.next) else {
				return Ok(Action::Done(Ok(self.finish())));
			};
			match &mut self.body {
				Body::Test {
					predicate: function,
					..
				}
				| Body::Filter {
					predicate: function,
					..
				}
				| Body::ConcatMap { function, .. } => {
					return Ok(Action::Call(function.clone(), element.clone()));
				}
				Body::Fold {
					operator,
					accumulator,
					applied,
				} => {
					*applied = false;
					let accumulator = std::mem::replace(accumulator, Value::Null);
					return Ok(Action::Call(operator.clone(), accumulator));
				}
				Body::Elem { needle } => {
					match native::equal(needle, element, PointerEquality::AllowAll) {
						Some(true) => return Ok(Action::Done(Ok(true.into()))),
						Some(false) => self.next += 1,
						None => return Ok(Action::Equal(needle.clone(), element.clone())),
					}
				}
				Body::Join { separator, out, .. } => {
					if self.next != 0 {
						out.push_str(&*separator);
					}
					if matches!(element, Value::String(_)) {
						value = Some(element.clone());
						continue;
					}
					return Ok(Action::Coerce(
						element.clone(),
						CoercionKind {
							strong: false,
							import_paths: true,
						},
						"while evaluating one element of the list of strings to concat passed to builtins.concatStringsSep",
					));
				}
				Body::ConcatLists { .. }
				| Body::CatAttrs { .. }
				| Body::ListToAttrs { .. }
				| Body::RemoveAttrs { .. }
				| Body::Zip { .. } => value = Some(element.clone()),
			}
		}
	}

	/// Take the evaluated `value` of the current element. An action is
	/// returned if the builtin is done, or needs more for this element.
	fn accept(&mut self, value: Value) -> Result<Option<Action>, ErrorKind> {
		// These two report a catchable element as one of the wrong type.
		if value.is_catchable()
			&& !matches!(self.body, Body::CatAttrs { .. } | Body::Zip { .. })
			&& !matches!(self.body, Body::Fold { applied: false, .. })
		{
			return Ok(Some(Action::Done(Ok(value))));
		}
		match &mut self.body {
			Body::Test { any, .. } => {
				let context = if *any {
					"while evaluating the return value of the function passed to builtins.any"
				} else {
					"while evaluating the return value of the function passed to builtins.all"
				};
				if value.as_bool().trace(None, context)? == *any {
					return Ok(Some(Action::Done(Ok(Value::Bool(*any)))));
				}
			}
			Body::Filter { out, .. } => {
				if value.as_bool().trace(
					None,
					"while evaluating the return value of the filtering function passed to builtins.filter",
				)? {
					out.push(self.list[self.next].clone());
				}
			}
			Body::ConcatMap { function, out } => match value {
				Value::List(list) => out.extend(list),
				value => {
					value.to_list().trace(
						match function {
							Value::Closure(closure) => closure.lambda().span,
							_ => None,
						},
						"while evaluating the return value of the function passed to builtins.concatMap",
					)?;
				}
			},
			Body::ConcatLists { out } => match value {
				Value::List(list) => out.extend(list),
				value => {
					value.to_list().trace(
						None,
						"while evaluating a value of the list passed to builtins.concatLists",
					)?;
				}
			},
			Body::CatAttrs { key, out } => {
				let set = value.to_attrs().trace(
					None,
					"while evaluating an element in the list passed as second argument to builtins.catAttrs",
				)?;
				if let Some(value) = set.select(&*key) {
					out.push(value.clone());
				}
			}
			Body::Fold {
				accumulator,
				applied,
				..
			} => {
				if !*applied {
					*applied = true;
					return Ok(Some(Action::Call(value, self.list[self.next].clone())));
				}
				*accumulator = value;
			}
			Body::ListToAttrs { bindings, entry } => match entry.take() {
				None => {
					let attrs = value.to_attrs().trace(
						None,
						"while evaluating an element of the list passed to builtins.listToAttrs",
					)?;
					let name = attrs
						.select_required("name")
						.trace(None, "in a {name=...; value=...;} pair")?
						.clone();
					*entry = Some(attrs);
					return match ready(name) {
						Ok(name) => self.accept(name),
						Err(thunk) => Ok(Some(Action::Force(thunk, None))),
					};
				}
				Some(attrs) => {
					let name = list_entry_name(&value, &attrs)?;
					let value = attrs
						.select_required("value")
						.trace(None, "in a {name=...; value=...;} pair")?
						.clone();
					// CppNix gives the attribute the position of `value`.
					bindings.push((name, value, attrs.get_attr_pos("value")));
				}
			},
			Body::RemoveAttrs { names, .. } => {
				check_argument(&value, ArgumentType::StringNoCtx, REMOVE_ATTRS_HINT)?;
				names.insert(value.to_str()?);
			}
			Body::Elem { .. } => {
				if value.as_bool()? {
					return Ok(Some(Action::Done(Ok(true.into()))));
				}
			}
			Body::Join { context, out, .. } => {
				let string = value.to_contextful_str()?;
				out.push_str(&string);
				context.mimic(&string);
			}
			Body::Zip { merged, .. } => {
				let set = value.to_attrs().trace(
					None,
					"while evaluating a value of the list passed as second argument to builtins.zipAttrsWith",
				)?;
				drop(value);
				for (key, value) in set {
					match merged.entry(key) {
						Entry::Occupied(mut occupied) => occupied.get_mut().push(value),
						Entry::Vacant(vacant) => {
							vacant.insert(vec![value]);
						}
					}
				}
			}
		}
		self.next += 1;
		Ok(None)
	}

	/// The result once every element is handled.
	fn finish(&mut self) -> Value {
		match &mut self.body {
			Body::Test { any, .. } => Value::Bool(!*any),
			Body::Elem { .. } => Value::Bool(false),
			Body::Filter { out, .. }
			| Body::ConcatMap { out, .. }
			| Body::ConcatLists { out }
			| Body::CatAttrs { out, .. } => Value::List(std::mem::take(out).into()),
			Body::Fold { accumulator, .. } => std::mem::replace(accumulator, Value::Null),
			// Entries earlier in the list take precedence over later entries.
			Body::ListToAttrs { bindings, .. } => {
				Value::attrs(NixAttrs::from_first_bindings(std::mem::take(bindings)))
			}
			Body::RemoveAttrs { attrs, names } => {
				Value::attrs(attrs.clone().filter_names(|key| !names.contains(key)))
			}
			Body::Join { context, out, .. } => {
				NixString::from_bytes_with_context(std::mem::take(context), out.as_ref()).into()
			}
			Body::Zip {
				function,
				merged,
				span,
			} => crate::builtins::zipped_attrs(
				std::mem::replace(function, Value::Null),
				std::mem::take(merged),
				*span,
			),
		}
	}
}

/// A string coercion that follows `outPath` attributes. Anything else a
/// coercion can do is left to `Value::coerce_to_string`, from the start:
/// what was forced until then stays evaluated.
pub(crate) struct Coercion {
	original: Value,
	kind: CoercionKind,
	/// Whether this is a segment of an interpolation in bytecode, which
	/// adds a context to errors of the coercion itself.
	segment: bool,
	/// The thunk whose code is running.
	entered: Option<Thunk>,
	depth: usize,
	budget: Option<usize>,
}

impl Coercion {
	pub(crate) fn new(original: Value, kind: CoercionKind, segment: bool) -> Self {
		Self {
			original,
			kind,
			segment,
			entered: None,
			depth: 0,
			budget: None,
		}
	}

	pub(crate) fn step(
		&mut self,
		value: Option<Value>,
		span: Span,
		budget: &dyn Fn() -> usize,
	) -> Action {
		let mut current = match value {
			None => self.original.clone(),
			Some(value) => {
				let entered = self.entered.take().expect("a value was asked for");
				match entered.finish_direct_force(value) {
					Some(value) => value,
					// The code returned another thunk.
					None => return self.generator(span),
				}
			}
		};
		loop {
			current = match ready(current) {
				Ok(value) => value,
				Err(thunk) => {
					self.entered = Some(thunk.clone());
					return Action::Enter(thunk);
				}
			};
			if current.is_catchable() {
				return Action::Done(Ok(current));
			}
			if let Some(value) = native::coerce(&current, self.kind) {
				return Action::Done(Ok(value));
			}
			let next = match &current {
				Value::Attrs(attrs) if attrs.select("__toString").is_none() => {
					attrs.select("outPath").cloned()
				}
				_ => None,
			};
			let Some(next) = next else {
				return self.generator(span);
			};
			self.depth += 1;
			// Strong coercions run inside a builtin call, which takes a level
			// of its own; interpolation does not.
			let strong = self.kind.strong;
			if self.depth
				> *self
					.budget
					.get_or_insert_with(|| budget() + usize::from(!strong))
			{
				return self.generator(span);
			}
			current = next;
		}
	}

	pub(crate) fn generator(&mut self, span: Span) -> Action {
		let value = std::mem::replace(&mut self.original, Value::Null);
		let (kind, segment) = (self.kind, self.segment);
		Action::Generator(coercion_generator(value, kind, segment, span))
	}
}

fn coercion_generator(value: Value, kind: CoercionKind, segment: bool, span: Span) -> Generator {
	generators::Gen::new(|co| {
		generators::pin_generator(async move {
			let result = value.coerce_to_string(co, kind, span).await;
			if segment {
				result.trace(Some(span), "while evaluating a path segment")
			} else {
				result
			}
		})
	})
}

impl<IO> VM<'_, IO>
where
	IO: AsRef<dyn EvalIO> + 'static,
{
	/// Whether builtins may run without their generators, which observers and
	/// recorded explanations describe.
	#[inline]
	pub(super) fn runs_natively(&self) -> bool {
		self.observer.0.is_none() && !crate::explain::recording()
	}

	/// How many more levels a recursion the running frame does itself may
	/// nest before CppNix's `max-call-depth` ends it.
	pub(super) fn recursion_budget(&self) -> usize {
		// Without a live deep force, no frame adds to the depth.
		let outer_depth: usize = if self.deep_forces.get() == 0 {
			0
		} else {
			self.frames
				.iter()
				.filter_map(|frame| match frame {
					Frame::Generator {
						name: "deep_force",
						trace: FrameTrace::Dynamic(path),
						..
					} => Some(path.borrow().len() + 1),
					_ => None,
				})
				.sum()
		};
		self.max_call_depth
			.saturating_sub(self.call_depth + outer_depth + 1)
	}

	/// Compare values without running any code, if they allow it.
	pub(super) fn equal_if_evaluated(
		&self,
		a: &Value,
		b: &Value,
		ptr_eq: PointerEquality,
	) -> Option<bool> {
		native::equal(a, b, ptr_eq).or_else(|| {
			// Observers follow the comparison of containers.
			self.runs_natively()
				.then(|| native::equal_evaluated(a, b, ptr_eq, self.recursion_budget()))
				.flatten()
		})
	}

	/// Set the only context frame of the running builtin.
	fn set_static_context(&mut self, hint: &'static str) {
		if let FrameTrace::Builtin { contexts, .. } = &mut self.current.1 {
			*contexts = Some(Box::new(BuiltinContexts::Static(None, hint)));
		}
	}

	/// Coerce a value to a string in a frame of its own.
	pub(super) fn enqueue_coercion(
		&mut self,
		span: Span,
		value: Value,
		kind: CoercionKind,
		segment: bool,
		trace: FrameTrace,
	) -> EvalResult<()> {
		if !self.runs_natively() {
			self.frames.push(Frame::Generator {
				name: "coerce_to_string",
				span,
				state: GeneratorState::Running,
				generator: coercion_generator(value, kind, segment, span),
				depth: self.call_depth as u32,
				trace,
			});
			return Ok(());
		}
		self.current = (self.frames.len(), trace);
		let mut pending = PendingBuiltin::coercion(Coercion::new(value, kind, segment));
		let action = pending.advance(None, &|| span, &|| self.recursion_budget());
		self.run_builtin("coerce_to_string", pending, span, self.call_depth, action)?;
		Ok(())
	}

	/// Do what a pending builtin asks for, until it suspends or completes.
	/// The builtin is the running frame, and not on the frame stack. Returns
	/// whether it completed, leaving its value on the stack.
	pub(super) fn run_builtin(
		&mut self,
		name: &'static str,
		mut pending: PendingBuiltin,
		span: Span,
		depth: usize,
		mut action: Action,
	) -> EvalResult<bool> {
		macro_rules! suspend {
			() => {
				self.frames.push(Frame::Builtin {
					pending,
					span,
					depth: depth as u32,
					trace: std::mem::take(&mut self.current.1),
				})
			};
		}
		loop {
			match action {
				Action::Force(thunk, hint) => {
					if let Some(hint) = hint {
						self.set_static_context(hint);
					}
					suspend!();
					self.enqueue_force(span, thunk);
					return Ok(false);
				}
				Action::Enter(thunk) => match thunk.begin_direct_force(span) {
					Some((lambda, upvalues, _)) => {
						#[cfg(feature = "eval-diagnostics")]
						Thunk::count_mapped_entry(&lambda, "builtin");
						suspend!();
						let frame = self.deferred_frame(lambda, upvalues);
						self.push_bytecode_frame(frame);
						return Ok(false);
					}
					// An alias, a native thunk or a cycle.
					None => action = pending.fallback(span),
				},
				Action::Call(callable, argument) => {
					self.stack.push(argument);
					suspend!();
					self.call_value(span, None, callable)?;
					return Ok(false);
				}
				Action::Equal(a, b) => {
					let ptr_eq = PointerEquality::AllowAll;
					if let Some(equal) = self.equal_if_evaluated(&a, &b, ptr_eq) {
						action = pending.advance(Some(Value::Bool(equal)), &|| span, &|| {
							self.recursion_budget()
						});
						continue;
					}
					suspend!();
					self.enqueue_generator("nix_eq", span, |co| {
						a.nix_eq_owned_genco(b, co, ptr_eq, span)
					});
					return Ok(false);
				}
				Action::Coerce(value, kind, context) => {
					if let Some(value) = native::coerce(&value, kind) {
						action =
							pending.advance(Some(value), &|| span, &|| self.recursion_budget());
						continue;
					}
					suspend!();
					self.enqueue_coercion(span, value, kind, false, FrameTrace::Context(context))?;
					return Ok(false);
				}
				Action::Context(context, value) => {
					self.current.1 = FrameTrace::None;
					suspend!();
					self.frames.push(Frame::ErrorContext {
						context,
						span,
						depth,
						stack_base: self.stack.len(),
					});
					self.enqueue_force_value(span, value);
					return Ok(false);
				}
				Action::Fail(error, hint) => {
					self.set_static_context(hint);
					action = Action::Done(Ok(error));
				}
				Action::Done(result) => {
					let value = result.with_span(span, self)?;
					let value = self.trace_catchable(value, None, None);
					self.stack.push(value);
					return Ok(true);
				}
				Action::Generator(generator) => {
					self.frames.push(Frame::Generator {
						name,
						generator,
						span,
						depth: depth as u32,
						state: GeneratorState::Running,
						trace: std::mem::take(&mut self.current.1),
					});
					return Ok(false);
				}
			}
		}
	}
}
