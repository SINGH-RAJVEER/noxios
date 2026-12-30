//! This module implements the runtime representation of a Nix
//! builtin.
//!
//! Builtins are directly backed by Rust code operating on Nix values.

use crate::errors::ErrorKind;
use crate::vm::generators::Generator;
use crate::vm::tasks::{Action, ArgumentStep, Begin, Coercion, Loop, Native, Need, settle};
use codemap::Span;

use super::Value;

use std::{
	fmt::{Debug, Display},
	rc::Rc,
};

/// Trait for closure types of builtins.
///
/// Builtins are expected to yield a generator which can be run by the VM to
/// produce the final value.
///
/// Implementors should use the builtins-macros to create these functions
/// instead of handling the argument-passing logic manually.
pub trait BuiltinGen: Fn(Vec<Value>) -> Generator {}
impl<F: Fn(Vec<Value>) -> Generator> BuiltinGen for F {}

#[derive(Clone)]
pub struct BuiltinRepr {
	/// What every application of this builtin shares.
	shared: Rc<Shared>,

	/// Partially applied function arguments.
	partials: Vec<Value>,
}

#[derive(Clone)]
struct Shared {
	name: &'static str,
	/// Optional documentation for the builtin.
	documentation: Option<&'static str>,
	arg_count: usize,

	func: Rc<dyn BuiltinGen>,
	synchronous: Option<SynchronousBuiltin>,
	/// How a builtin that can suspend starts without its generator.
	native: Option<Native>,
	/// The strict arguments, in the order they are forced and checked.
	steps: &'static [ArgumentStep],
	ordered_argument_checks: bool,
}

#[derive(Clone)]
struct SynchronousBuiltin {
	strict: &'static [bool],
	func: SynchronousBody,
}

#[derive(Clone)]
enum SynchronousBody {
	Plain(Rc<dyn Fn(Vec<Value>) -> Result<Value, ErrorKind>>),
	Spanned(Rc<dyn Fn(Span, Vec<Value>) -> Result<Value, ErrorKind>>),
}

impl SynchronousBody {
	fn call(&self, args: Vec<Value>, span: &dyn Fn() -> Span) -> Result<Value, ErrorKind> {
		match self {
			Self::Plain(func) => func(args),
			Self::Spanned(func) => func(span(), args),
		}
	}
}

pub enum BuiltinResult {
	/// Builtin was not ready to be called (arguments missing) and remains
	/// partially applied.
	Partial(Builtin),

	/// Builtin was called and constructed a generator that the VM must run.
	Called(&'static str, Generator),

	/// A builtin whose body and arguments do not need to suspend.
	Synchronous(Result<Value, ErrorKind>),

	/// A builtin that runs in a VM frame without a generator, and what it
	/// needs first. Without an action, the frame has yet to start.
	Pending(&'static str, PendingBuiltin, Option<Action>),
}

/// A builtin resumed by the VM frame loop, without a generator.
pub struct PendingBuiltin(Work);

enum Work {
	/// Forcing the arguments.
	Arguments {
		builtin: Builtin,
		args: Vec<Value>,
		/// The next argument step.
		next: u8,
		waiting: Waiting,
	},
	Loop(Box<Loop>),
	Coercion(Box<Coercion>),
	/// The value awaited is the result.
	Result,
}

/// Which argument a pending builtin awaits.
#[derive(Clone, Copy)]
enum Waiting {
	None,
	Forced(u8),
	/// The argument is a thunk whose code the VM entered directly.
	Entered(u8),
}

// Every frame of the VM has room for this.
const _: () = assert!(std::mem::size_of::<PendingBuiltin>() <= 40);

impl PendingBuiltin {
	pub(crate) fn coercion(coercion: Coercion) -> Self {
		Self(Work::Coercion(Box::new(coercion)))
	}

	fn arguments(builtin: Builtin, args: Vec<Value>) -> Self {
		Self(Work::Arguments {
			builtin,
			args,
			next: 0,
			waiting: Waiting::None,
		})
	}

	/// The name of a builtin whose frame has no trace of its own to give it.
	pub(crate) fn name(&self) -> &'static str {
		match &self.0 {
			Work::Arguments { builtin, .. } => builtin.name(),
			Work::Coercion(_) => "coerce_to_string",
			Work::Result => "addErrorContext",
			Work::Loop(_) => "builtin",
		}
	}

	pub(crate) fn awaiting_value(&self) -> bool {
		!matches!(
			self.0,
			Work::Arguments {
				waiting: Waiting::None,
				..
			}
		)
	}

	/// Go on with the value asked for, if any. Catchable arguments go back
	/// through the generated wrapper, which implements `#[catch]` and stops
	/// before forcing later arguments when the error must propagate. So do
	/// arguments that fail their check, for its error.
	pub(crate) fn advance(
		&mut self,
		value: Option<Value>,
		span: &dyn Fn() -> Span,
		budget: &dyn Fn() -> usize,
	) -> Action {
		let (builtin, args, next, waiting) = match &mut self.0 {
			Work::Loop(work) => return work.step(value),
			Work::Coercion(work) => return work.step(value, span(), budget),
			Work::Result => return Action::Done(Ok(value.expect("a value was asked for"))),
			Work::Arguments {
				builtin,
				args,
				next,
				waiting,
			} => (builtin, args, next, waiting),
		};
		if let Some(value) = value {
			match std::mem::replace(waiting, Waiting::None) {
				Waiting::None => unreachable!("no argument was awaited"),
				Waiting::Forced(index) => args[index as usize] = value,
				Waiting::Entered(index) => {
					let slot = &mut args[index as usize];
					let Value::Thunk(thunk) = &*slot else {
						unreachable!("an entered argument stays a thunk")
					};
					match thunk.finish_direct_force(value) {
						Some(value) => *slot = value,
						// The code returned another thunk.
						None => return self.fallback(span()),
					}
				}
			}
		}

		let shared = builtin.0.shared.clone();
		// The step whose argument was just forced checks it now.
		while let Some(step) = shared.steps.get(*next as usize) {
			if !step.skipped(args) {
				let argument = &mut args[step.index];
				if !settle(argument) {
					*waiting = Waiting::Forced(step.index as u8);
					let Value::Thunk(thunk) = std::mem::replace(argument, Value::Null) else {
						unreachable!("an unevaluated argument is a thunk")
					};
					return Action::Force(thunk, step.hint);
				}
				if argument.is_catchable() || !step.accepts(argument) {
					return self.fallback(span());
				}
			}
			*next += 1;
		}

		if let Some(synchronous) = &shared.synchronous {
			return Action::Done(synchronous.func.call(std::mem::take(args), span));
		}
		let native = shared
			.native
			.as_ref()
			.expect("a pending builtin has a native body");
		// A lazy argument that turned out to be an error.
		if args.iter().any(|arg| matches!(arg, Value::Catchable(_))) {
			return self.fallback(span());
		}
		match native(args, span) {
			Begin::Done(result) => Action::Done(result),
			Begin::Loop(mut work) => {
				let action = work.step(None);
				self.0 = Work::Loop(Box::new(work));
				action
			}
			Begin::Context(context, value) => {
				self.0 = Work::Result;
				Action::Context(context, value)
			}
			Begin::Need(index, Need::Enter) => {
				*waiting = Waiting::Entered(index as u8);
				let Value::Thunk(thunk) = &args[index] else {
					unreachable!("an unevaluated argument is a thunk")
				};
				Action::Enter(thunk.clone())
			}
			Begin::Need(index, Need::Force(hint)) => {
				*waiting = Waiting::Forced(index as u8);
				let Value::Thunk(thunk) = std::mem::replace(&mut args[index], Value::Null) else {
					unreachable!("an unevaluated argument is a thunk")
				};
				Action::Force(thunk, hint)
			}
			Begin::Generator => self.fallback(span()),
		}
	}

	/// Hand over to the generator, which finds what was forced so far
	/// evaluated.
	pub(crate) fn fallback(&mut self, span: Span) -> Action {
		match &mut self.0 {
			Work::Arguments { builtin, args, .. } => {
				Action::Generator((builtin.0.shared.func)(std::mem::take(args)))
			}
			Work::Coercion(work) => work.generator(span),
			Work::Loop(_) | Work::Result => {
				unreachable!("a builtin that has started its work completes it")
			}
		}
	}
}

/// Represents a single built-in function which directly executes Rust
/// code that operates on a Nix value.
///
/// Builtins are the only functions in Nix that have varying arities
/// (for example, `hasAttr` has an arity of 2, but `isAttrs` an arity
/// of 1). To facilitate this generically, builtins expect to be
/// called with a vector of Nix values corresponding to their
/// arguments in order.
///
/// Partially applied builtins act similar to closures in that they
/// "capture" the partially applied arguments, and are treated
/// specially when printing their representation etc.
#[derive(Clone)]
pub struct Builtin(Rc<BuiltinRepr>);

impl From<BuiltinRepr> for Builtin {
	fn from(value: BuiltinRepr) -> Self {
		Builtin(Rc::new(value))
	}
}

impl Builtin {
	pub fn new<F: BuiltinGen + 'static>(
		name: &'static str,
		documentation: Option<&'static str>,
		arg_count: usize,
		func: F,
	) -> Self {
		BuiltinRepr {
			shared: Rc::new(Shared {
				name,
				documentation,
				arg_count,
				func: Rc::new(func),
				synchronous: None,
				native: None,
				steps: &[],
				ordered_argument_checks: false,
			}),
			partials: vec![],
		}
		.into()
	}

	/// Register a synchronous body alongside its ordinary forcing generator.
	/// The macro supplies the same argument order and catchable propagation to
	/// both bodies. The VM forces strict arguments before calling the body.
	pub fn new_with_sync<F, S>(
		name: &'static str,
		documentation: Option<&'static str>,
		arg_count: usize,
		func: F,
		strict: &'static [bool],
		synchronous: S,
	) -> Self
	where
		F: BuiltinGen + 'static,
		S: Fn(Vec<Value>) -> Result<Value, ErrorKind> + 'static,
	{
		assert_eq!(strict.len(), arg_count);
		let mut builtin = Self::new(name, documentation, arg_count, func);
		builtin.shared_mut().synchronous = Some(SynchronousBuiltin {
			strict,
			func: SynchronousBody::Plain(Rc::new(synchronous)),
		});
		builtin
	}

	/// Register a synchronous body that needs the call's source position.
	/// Builtins without a position parameter avoid looking it up.
	pub fn new_with_sync_span<F, S>(
		name: &'static str,
		documentation: Option<&'static str>,
		arg_count: usize,
		func: F,
		strict: &'static [bool],
		synchronous: S,
	) -> Self
	where
		F: BuiltinGen + 'static,
		S: Fn(Span, Vec<Value>) -> Result<Value, ErrorKind> + 'static,
	{
		assert_eq!(strict.len(), arg_count);
		let mut builtin = Self::new(name, documentation, arg_count, func);
		builtin.shared_mut().synchronous = Some(SynchronousBuiltin {
			strict,
			func: SynchronousBody::Spanned(Rc::new(synchronous)),
		});
		builtin
	}

	fn shared_mut(&mut self) -> &mut Shared {
		Rc::make_mut(&mut Rc::make_mut(&mut self.0).shared)
	}

	/// How the builtin's strict arguments are forced and checked, in order.
	pub fn with_argument_steps(mut self, steps: &'static [ArgumentStep]) -> Self {
		self.shared_mut().steps = steps;
		self
	}

	/// Start the builtin with `native` instead of its generator, once the
	/// arguments of its steps are evaluated and checked.
	pub(crate) fn with_native(mut self, native: Native) -> Self {
		self.shared_mut().native = Some(native);
		self
	}

	pub fn name(&self) -> &'static str {
		self.0.shared.name
	}

	/// Count aliases of a partial application before following its arguments.
	#[cfg(feature = "eval-diagnostics")]
	pub(super) fn allocation(&self) -> &Rc<BuiltinRepr> {
		&self.0
	}

	/// The arguments the builtin was applied to so far.
	pub(crate) fn partials(&self) -> &[Value] {
		&self.0.partials
	}

	/// Whether one more argument completes the call.
	pub(crate) fn is_last_argument(&self) -> bool {
		self.0.partials.len() + 1 == self.0.shared.arg_count
	}

	/// Whether the builtin has been applied to some of its arguments.
	pub fn has_partials(&self) -> bool {
		!self.0.partials.is_empty()
	}

	pub fn documentation(&self) -> Option<&'static str> {
		self.0.shared.documentation
	}

	/// Checked builtins must validate each argument before forcing the next.
	/// Ready values can still use their synchronous body without suspension.
	pub fn with_ordered_argument_checks(mut self) -> Self {
		self.shared_mut().ordered_argument_checks = true;
		self
	}

	/// Apply an additional argument to the builtin.
	/// After this, [`Builtin::call`] *must* be called, otherwise it may leave
	/// the builtin in an incorrect state.
	pub fn apply_arg(&mut self, arg: Value) {
		if let Some(repr) = Rc::get_mut(&mut self.0) {
			repr.partials.push(arg);
		} else {
			// Room for every argument, which the call adds the last of.
			let mut partials = Vec::with_capacity(self.0.shared.arg_count);
			partials.extend_from_slice(&self.0.partials);
			partials.push(arg);
			let shared = self.0.shared.clone();
			self.0 = Rc::new(BuiltinRepr { shared, partials });
		}

		debug_assert!(
			self.0.partials.len() <= self.0.shared.arg_count,
			"noxi bug: pushed too many arguments to builtin"
		);
	}

	/// Attempt to call a builtin, which will produce a generator if it is fully
	/// applied or return the builtin if it is partially applied.
	pub fn call(self) -> BuiltinResult {
		if self.0.partials.len() == self.0.shared.arg_count {
			let repr = Rc::unwrap_or_clone(self.0);
			BuiltinResult::Called(repr.shared.name, (repr.shared.func)(repr.partials))
		} else {
			BuiltinResult::Partial(self)
		}
	}

	/// Apply and call without copying shared metadata on the final argument.
	/// Cloned partial applications retain independent argument vectors.
	#[cfg(test)]
	pub(crate) fn apply(self, arg: Value) -> BuiltinResult {
		self.apply_at(
			arg,
			&|| panic!("builtin did not request a span"),
			Some(&|| 0),
			true,
		)
	}

	/// Apply to one more argument, and call with the last. `budget` is the
	/// recursion budget if builtins may run natively from here; otherwise
	/// they keep to their generators where those are described. Without
	/// `start`, a builtin that may suspend is left for the frame loop to run.
	pub(crate) fn apply_at(
		mut self,
		arg: Value,
		span: &dyn Fn() -> Span,
		budget: Option<&dyn Fn() -> usize>,
		start: bool,
	) -> BuiltinResult {
		if self.0.partials.len() + 1 != self.0.shared.arg_count {
			self.apply_arg(arg);
			return BuiltinResult::Partial(self);
		}
		let mut args = match Rc::get_mut(&mut self.0) {
			Some(repr) => std::mem::take(&mut repr.partials),
			None => {
				let mut args = Vec::with_capacity(self.0.shared.arg_count);
				args.extend_from_slice(&self.0.partials);
				args
			}
		};
		args.push(arg);
		let shared = &self.0.shared;
		if let Some(sync) = &shared.synchronous
			&& args.iter().zip(sync.strict).all(|(arg, strict)| {
				!strict || !matches!(arg, Value::Thunk(thunk) if !thunk.is_forced())
			}) {
			for (arg, strict) in args.iter_mut().zip(sync.strict) {
				if *strict {
					settle(arg);
				}
			}
			return if shared.ordered_argument_checks
				&& args
					.iter()
					.zip(sync.strict)
					.any(|(arg, strict)| *strict && arg.is_catchable())
			{
				// A cached throw still needs the scalar force helper's trace.
				BuiltinResult::Called(shared.name, (shared.func)(args))
			} else {
				BuiltinResult::Synchronous(sync.func.call(args, span))
			};
		}
		let name = shared.name;
		let planned = !shared.steps.is_empty() && shared.synchronous.is_some();
		let Some(budget) = budget else {
			return if planned && !shared.ordered_argument_checks {
				BuiltinResult::Pending(name, PendingBuiltin::arguments(self, args), None)
			} else {
				BuiltinResult::Called(name, (shared.func)(args))
			};
		};
		if !planned && shared.native.is_none() {
			return BuiltinResult::Called(name, (shared.func)(args));
		}
		let mut pending = PendingBuiltin::arguments(self, args);
		if !start {
			return BuiltinResult::Pending(name, pending, None);
		}
		match pending.advance(None, span, budget) {
			Action::Done(result) => BuiltinResult::Synchronous(result),
			Action::Generator(generator) => BuiltinResult::Called(name, generator),
			action => BuiltinResult::Pending(name, pending, Some(action)),
		}
	}
}

impl Debug for Builtin {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "builtin[{}]", self.0.shared.name)
	}
}

impl Display for Builtin {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		if !self.0.partials.is_empty() {
			f.write_str("<PRIMOP-APP>")
		} else {
			f.write_str("<PRIMOP>")
		}
	}
}

/// Builtins are uniquely identified by their name
impl PartialEq for Builtin {
	fn eq(&self, other: &Self) -> bool {
		self.0.shared.name == other.0.shared.name
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn ready_arguments_skip_generator_construction() {
		let builtin = Builtin::new_with_sync(
			"identity",
			None,
			1,
			|_| panic!("ready argument constructed a generator"),
			&[true],
			|mut values| Ok(values.pop().unwrap()),
		);
		let BuiltinResult::Synchronous(Ok(Value::Integer(value))) = builtin.apply(42.into()) else {
			panic!("ready argument did not use synchronous builtin");
		};
		assert_eq!(value, 42);
	}
}
