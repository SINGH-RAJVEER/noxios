//! This module implements the runtime representation of functions.
use std::rc::Rc;

use codemap::Span;

use crate::{chunk::Chunk, upvalues::Upvalues};

use super::NixString;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Formal {
	pub(crate) name: NixString,
	pub(crate) has_default: bool,
	pub(crate) span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Formals {
	/// Kept in lexical order for validation, functionArgs and XML.
	pub(crate) arguments: Box<[Formal]>,

	/// Do the formals of this function accept extra arguments
	pub(crate) ellipsis: bool,

	/// The span of the formals themselves, to use to emit errors
	pub(crate) span: Span,

	/// Optionally tracks a name for all function arguments (args@ style).
	/// Used by toXML.
	pub(crate) name: Option<String>,
}

/// The opcodes for a thunk or closure, plus the number of
/// non-executable opcodes which are allowed after an OpThunkClosure or
/// OpThunkSuspended referencing it.  At runtime `Lambda` is usually wrapped
/// in `Rc` to avoid copying the `Chunk` it holds (which can be
/// quite large).
///
/// In order to correctly reproduce cppnix's "pointer equality"
/// semantics it is important that we never clone a Lambda --
/// use `Rc<Lambda>::clone()` instead.  This struct deliberately
/// does not `derive(Clone)` in order to prevent this from being
/// done accidentally.
///
#[derive(/* do not add Clone here */ Debug, Default)]
pub struct Lambda {
	pub(crate) chunk: Chunk,

	/// Name of the function (equivalent to the name of the
	/// identifier (e.g. a value in a let-expression or an attribute
	/// set entry) it is located in).
	pub(crate) name: Option<LambdaName>,

	/// Number of upvalues which the code in this Lambda closes
	/// over, and which need to be initialised at
	/// runtime.
	pub(crate) upvalue_count: u32,
	pub(crate) formals: Option<Box<Formals>>,

	/// Parameter name for simple functions (e.g., `name: ...`); `None` for
	/// attribute-pattern functions and thunks. Used by builtins.toXML.
	pub(crate) param_name: Option<LambdaName>,

	/// Where the function starts, CppNix's `ExprLambda::pos`; `None` for
	/// thunks.
	pub(crate) span: Option<codemap::Span>,

	/// Diagnostic data that few lambdas have, allocated only when present.
	extra: Option<Box<LambdaExtra>>,

	/// For the blueprint of a suspended thunk, the span its creating
	/// instruction records, fixed when it is compiled. Every thunk of a lambda
	/// is suspended at this span: see [`Lambda::thunk_span`].
	pub(crate) suspended_span: Option<Span>,
	/// Generated applications that use the function definition as their call site.
	pub(crate) generated_call_position: bool,
	pub(crate) omit_call_position: bool,
	pub(crate) synthetic_call: bool,
	/// Whether the VM can try to finish this body without a frame.
	pub(crate) leaf: Leaf,
	/// Whether a call of this function counts towards `max-call-depth`: it has
	/// a position, and not one in a file the caller generated.
	pub(crate) counts_as_call: bool,
}

/// Bodies the VM can often finish where they are demanded, without copying
/// captures or entering a frame. They run no code of their own and cannot
/// fail, so nothing can observe that the frame is missing. A body is only
/// *recognised* here: the VM falls back to an ordinary frame whenever finishing
/// it would need a thunk to be forced or an error to be raised.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Leaf {
	/// Any other body.
	#[default]
	None,
	/// A constant, or attributes selected from or looked up in a capture.
	Selection,
	/// A function in a lazy position: the body only constructs the closure.
	Closure,
	/// The outer function of `a: b: ...`, which only returns the inner one.
	Curried,
}

// A compiled lambda lives as long as any thunk or closure made from it, and
// evaluations keep about a million alive. With its two reference counts it
// takes 184 bytes, which mimalloc places in a 192-byte block; at 192 bytes or
// more it would take a 224-byte block.
const _: () = assert!(std::mem::size_of::<Lambda>() <= 168);

/// A function or parameter name. Names are identifiers, short enough to be
/// interned, so lambdas share their storage instead of each holding a copy.
#[derive(Clone, PartialEq)]
pub(crate) struct LambdaName(NixString);

impl LambdaName {
	pub(crate) fn new(name: &str) -> Self {
		Self(NixString::from(name))
	}

	pub(crate) fn as_str(&self) -> &str {
		std::str::from_utf8(self.0.as_bytes()).expect("lambda names are constructed from strings")
	}
}

impl std::ops::Deref for LambdaName {
	type Target = str;

	fn deref(&self) -> &str {
		self.as_str()
	}
}

impl std::fmt::Display for LambdaName {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		std::fmt::Display::fmt(self.as_str(), f)
	}
}

impl std::fmt::Debug for LambdaName {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		std::fmt::Debug::fmt(self.as_str(), f)
	}
}

#[derive(Debug)]
struct Selection {
	path: Rc<str>,
	span: Option<Span>,
}

/// Code whose errors CppNix reports with a context, such as `in the right
/// operand of the update (//) operator`. The running code does nothing for it:
/// an error looks up the contexts around the instruction it came from.
#[derive(Debug)]
pub(crate) struct CodeContext {
	/// A thin reference, which keeps an entry at 32 bytes.
	pub(crate) hint: &'static &'static str,
	pub(crate) span: Option<Span>,
	/// Offset of the first instruction of this code.
	pub(crate) start: u32,
	/// Offset of the first instruction after it.
	end: u32,
}

impl CodeContext {
	/// Whether a frame whose instruction pointer has moved past the current
	/// instruction, to `ip`, is running this code.
	pub(crate) fn encloses(&self, ip: usize) -> bool {
		(self.start as usize) < ip && ip <= self.end as usize
	}

	/// Whether a frame at `ip` has left this code. Jumps only go forward.
	pub(crate) fn ended(&self, ip: usize) -> bool {
		(self.end as usize) < ip
	}
}

#[derive(Debug, Default)]
struct LambdaExtra {
	/// For the thunk of an attribute selection, the selected path as CppNix
	/// shows it in `while evaluating the attribute 'PATH'`.
	selection: Option<Selection>,
	/// The left operand of additions that can fall back to path coercion.
	addition_left_spans: Option<Vec<(usize, Span)>>,
	/// Outer contexts before the ones they enclose. Boxed to keep the common
	/// case, a selection, small.
	#[allow(
		clippy::box_collection,
		reason = "a boxed vector keeps the field one word"
	)]
	contexts: Option<Box<Vec<CodeContext>>>,
}

impl Lambda {
	/// The span at which thunks of this lambda are suspended. Thunks do not
	/// store it themselves, which keeps their state to 32 bytes. Lambdas built
	/// without one, such as in tests, use the span of their first instruction.
	#[inline]
	pub(crate) fn thunk_span(&self) -> Span {
		self.suspended_span
			.unwrap_or_else(|| self.chunk.first_span())
	}

	/// The bytes of this lambda's allocations besides its chunk's.
	#[cfg(feature = "eval-diagnostics")]
	pub(crate) fn storage(&self) -> [(&'static str, usize); 3] {
		let extra = self.extra.as_ref().map_or(0, |extra| {
			let spans = extra.addition_left_spans.as_ref().map_or(0, Vec::capacity);
			let contexts = extra.contexts.as_ref().map_or(0, |contexts| {
				std::mem::size_of_val(&**contexts)
					+ contexts.capacity() * std::mem::size_of::<CodeContext>()
			});
			std::mem::size_of::<LambdaExtra>()
				+ spans * std::mem::size_of::<(usize, Span)>()
				+ contexts
		});
		let formals = self.formals.as_ref().map_or(0, |formals| {
			std::mem::size_of::<Formals>() + std::mem::size_of_val::<[Formal]>(&formals.arguments)
		});
		let kind = if self.synthetic_call {
			"lambda_generated"
		} else {
			"lambda_compiled"
		};
		[
			(kind, 16 + std::mem::size_of::<Self>()),
			("lambda_extra", extra),
			("lambda_formals", formals),
		]
	}

	fn extra_mut(&mut self) -> &mut LambdaExtra {
		self.extra.get_or_insert_with(Default::default)
	}

	fn selection(&self) -> Option<&Selection> {
		self.extra
			.as_ref()
			.and_then(|extra| extra.selection.as_ref())
	}

	pub(crate) fn set_selection(&mut self, path: Rc<str>, span: Option<Span>) {
		self.extra_mut().selection = Some(Selection { path, span });
	}

	pub(crate) fn selection_path(&self) -> Option<&Rc<str>> {
		self.selection().map(|selection| &selection.path)
	}

	pub(crate) fn selection_span(&self) -> Option<Span> {
		self.selection().and_then(|selection| selection.span)
	}

	/// Code positions of additions that can fall back to path coercion,
	/// with the span of each one's left operand.
	pub(crate) fn addition_left_spans(&self) -> Option<&Vec<(usize, Span)>> {
		self.extra
			.as_ref()
			.and_then(|extra| extra.addition_left_spans.as_ref())
	}

	pub(crate) fn push_addition_left_span(&mut self, code: usize, span: Span) {
		self.extra_mut()
			.addition_left_spans
			.get_or_insert_with(Default::default)
			.push((code, span));
	}

	/// The error contexts of this code, in the order they start.
	pub(crate) fn contexts(&self) -> &[CodeContext] {
		self.extra
			.as_ref()
			.and_then(|extra| extra.contexts.as_deref())
			.map_or(&[], Vec::as_slice)
	}

	/// Give the instructions emitted until [`Lambda::end_context`] an error
	/// context.
	pub(crate) fn begin_context(&mut self, hint: &'static &'static str, span: Option<Span>) {
		let start = u32::try_from(self.chunk.code.len()).expect("chunk code exceeds 4 GiB");
		self.extra_mut()
			.contexts
			.get_or_insert_with(|| Box::new(Vec::with_capacity(1)))
			.push(CodeContext {
				hint,
				span,
				start,
				end: u32::MAX,
			});
	}

	/// End the innermost open context.
	pub(crate) fn end_context(&mut self) {
		let end = u32::try_from(self.chunk.code.len()).expect("chunk code exceeds 4 GiB");
		self.extra_mut()
			.contexts
			.iter_mut()
			.flat_map(|contexts| contexts.iter_mut())
			.rfind(|context| context.end == u32::MAX)
			.expect("compiler bug: no open context")
			.end = end;
	}

	/// The parameter of a plain lambda; attribute-pattern lambdas return `None`.
	pub fn parameter_name(&self) -> Option<&str> {
		self.formals
			.is_none()
			.then_some(self.param_name.as_deref().unwrap_or_default())
	}
	pub fn chunk(&mut self) -> &mut Chunk {
		&mut self.chunk
	}

	/// Where the function starts, CppNix's `ExprLambda::pos`; `None` for
	/// thunks.
	pub fn span(&self) -> Option<Span> {
		self.span
	}

	/// The name CppNix's `ExprLambda::setName` gives the function, if any.
	pub fn name(&self) -> Option<&str> {
		self.name.as_deref()
	}

	/// For a function taking an attribute set pattern, whether the pattern
	/// accepts extra attributes (`...`); `None` for a plain `name: ...`.
	pub fn formals_ellipsis(&self) -> Option<bool> {
		self.formals.as_ref().map(|formals| formals.ellipsis)
	}
}

///
/// In order to correctly reproduce cppnix's "pointer equality"
/// semantics it is important that we never clone a Lambda --
/// use `Rc<Lambda>::clone()` instead.  This struct deliberately
/// does not `derive(Clone)` in order to prevent this from being
/// done accidentally.
///
#[derive(/* do not add Clone here */ Debug)]
pub struct Closure {
	pub lambda: Rc<Lambda>,
	/// Stored here rather than behind a pointer of their own: a frame that
	/// runs the function shares the whole closure.
	pub upvalues: Upvalues,
}

impl Closure {
	pub fn new(lambda: Rc<Lambda>) -> Self {
		Self::new_with_upvalues(
			Upvalues::with_capacity(lambda.upvalue_count as usize),
			lambda,
		)
	}

	pub fn new_with_upvalues(upvalues: Upvalues, lambda: Rc<Lambda>) -> Self {
		Closure { upvalues, lambda }
	}

	pub fn chunk(&self) -> &Chunk {
		&self.lambda.chunk
	}

	pub fn lambda(&self) -> Rc<Lambda> {
		self.lambda.clone()
	}

	pub fn upvalues(&self) -> &Upvalues {
		&self.upvalues
	}
}
