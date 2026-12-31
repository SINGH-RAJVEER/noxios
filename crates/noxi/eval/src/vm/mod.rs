//! This module implements the abstract/virtual machine that runs noxi
//! bytecode.
//!
//! The operation of the VM is facilitated by the [`Frame`] type,
//! which controls the current execution state of the VM and is
//! processed within the VM's operating loop.
//!
//! A [`VM`] is used by instantiating it with an initial [`Frame`],
//! then triggering its execution and waiting for the VM to return or
//! yield an error.

mod assertions;
mod capture;
pub mod generators;
mod macros;
pub(crate) mod native;
pub(crate) mod tasks;

use bstr::{BString, ByteSlice, ByteVec};
use codemap::Span;
use rustc_hash::FxHashMap;
use serde_json::json;
use std::{
	cmp::Ordering,
	ffi::OsStr,
	mem::MaybeUninit,
	path::{Path, PathBuf},
	rc::Rc,
};

use crate::{
	NixString, SourceCode, arithmetic_op,
	chunk::Chunk,
	cmp_op,
	compiler::GlobalsMap,
	errors::{AddContext, CatchableErrorKind, CatchableTrace, Error, ErrorKind, EvalResult, Trace},
	io::EvalIO,
	lifted_pop,
	nix_search_path::NixSearchPath,
	observer::{OptionalRuntimeObserver, RuntimeObserver},
	opcode::{CodeIdx, Op, Position, UpvalueIdx},
	upvalues::{CaptureHeader, CapturePool, FrameUpvalues, Upvalues},
	value::{
		Aliases, Builtin, BuiltinResult, Closure, CodeContext, CoercionKind, Followed, Lambda,
		Leaf, NixAttrs, NixContext, NixList, PointerEquality, PrintOptions, Thunk, Value,
		ValuePrinter, canon_path,
	},
	vm::generators::GenCo,
	warnings::{EvalWarning, WarningKind},
};

use generators::{Generator, GeneratorState, call_functor};

use self::generators::{VMRequest, VMResponse};

/// Internal helper trait for taking a span from a variety of types, to make use
/// of `WithSpan` (defined below) more ergonomic at call sites.
trait GetSpan: Copy {
	fn get_span(self) -> Span;

	/// The running frame, if this is it.
	fn frame(&self) -> Option<&BytecodeFrame> {
		None
	}
}

impl<IO> GetSpan for &VM<'_, IO> {
	fn get_span(self) -> Span {
		self.reasonable_span
	}
}

impl GetSpan for &BytecodeFrame {
	fn get_span(self) -> Span {
		self.current_span()
	}

	fn frame(&self) -> Option<&BytecodeFrame> {
		Some(self)
	}
}

/// A span in the running frame, which supplies its trace.
impl GetSpan for (Span, &BytecodeFrame) {
	fn get_span(self) -> Span {
		self.0
	}

	fn frame(&self) -> Option<&BytecodeFrame> {
		Some(self.1)
	}
}

impl GetSpan for &Span {
	fn get_span(self) -> Span {
		*self
	}
}

impl GetSpan for Span {
	fn get_span(self) -> Span {
		self
	}
}

/// Internal helper trait for ergonomically converting from a `Result<T,
/// ErrorKind>` to a `Result<T, Error>` using the current span of a bytecode frame,
/// and chaining the VM's frame stack around it for printing a cause chain.
trait WithSpan<T, S: GetSpan, IO> {
	fn with_span(self, top_span: S, vm: &VM<IO>) -> Result<T, Error>;
}

/// CppNix's context for an argument that a function's formals reject.
pub(crate) const LAMBDA_ARGUMENT_CONTEXT: &str =
	"while evaluating the value passed for the lambda argument";

/// The most frames of the frame stack an error records.
const MAX_TRACE_FRAMES: usize = 1000;

impl<T, S: GetSpan, IO> WithSpan<T, S, IO> for Result<T, ErrorKind> {
	fn with_span(self, top_span: S, vm: &VM<IO>) -> Result<T, Error> {
		match self {
			Ok(something) => Ok(something),
			Err(kind) => {
				let running = top_span.frame();
				vm.capture_fatal(running);
				let mut error = Error::new(kind, top_span.get_span(), vm.source.clone());
				let traces = vm.traces(Some(&error), running);

				// Wrap the top-level error in chaining errors for each element
				// of the frame stack. Recursion can leave many thousands of
				// frames, and so many nested errors would overflow the stack
				// when dropped or printed, so only the innermost are kept.
				for (index, frame) in vm.frames.iter().enumerate().rev().take(MAX_TRACE_FRAMES) {
					match frame {
						Frame::Bytecode(frame) => {
							error = Error::new(
								ErrorKind::BytecodeError(Box::new(error)),
								vm.entry_span(frame, index),
								vm.source.clone(),
							);
						}
						Frame::Generator { name, span, .. } => {
							error = Error::new(
								ErrorKind::NativeError {
									err: Box::new(error),
									gen_type: name,
								},
								*span,
								vm.source.clone(),
							);
						}
						Frame::Builtin {
							pending,
							trace,
							span,
							..
						} => {
							error = Error::new(
								ErrorKind::NativeError {
									err: Box::new(error),
									gen_type: trace
										.builtin_name()
										.unwrap_or_else(|| pending.name()),
								},
								*span,
								vm.source.clone(),
							);
						}
						Frame::ErrorContext { .. } | Frame::ContextMessage { .. } => {}
						Frame::Force { span, .. } => {
							error = Error::new(
								ErrorKind::NativeError {
									err: Box::new(error),
									gen_type: "force",
								},
								*span,
								vm.source.clone(),
							);
						}
					}
				}

				error.traces = traces;
				Err(error)
			}
		}
	}
}

/// An instruction pointer into the code of a frame's lambda.
///
/// It always points at a byte of that code: each instruction and operand is
/// followed by another one until [`Op::Return`], which ends the frame, and
/// jumps lead to instructions. The frame keeps the lambda, and with it the
/// code, alive, and finished code never changes.
#[derive(Clone, Copy)]
struct CodePointer(*const u8);

impl std::ops::AddAssign<usize> for CodePointer {
	#[inline(always)]
	fn add_assign(&mut self, bytes: usize) {
		self.0 = self.0.wrapping_add(bytes);
	}
}

/// Where a frame's part of the value stack starts.
#[derive(Clone, Copy)]
struct StackOffset(u32);

impl StackOffset {
	#[inline(always)]
	fn new(offset: usize) -> Self {
		// Four billion values would take 64 GiB.
		debug_assert!(u32::try_from(offset).is_ok());
		Self(offset as u32)
	}

	#[inline(always)]
	fn get(self) -> usize {
		self.0 as usize
	}
}

impl std::ops::Add<usize> for StackOffset {
	type Output = usize;

	#[inline(always)]
	fn add(self, index: usize) -> usize {
		self.get() + index
	}
}

/// What entered a frame. It tells the span the frame was entered at and the
/// call it runs, both of which only errors need.
#[derive(Clone, Copy)]
enum Entry {
	/// A force of a suspended thunk, at the thunk's own span.
	Thunk,

	/// The `Op::Call` that the bytecode frame directly below is suspended at.
	Call {
		/// Whether the argument is still being checked against the formals.
		formals: bool,
	},

	/// Anything else, which gives the span.
	At { span: Span, call: Option<CallEntry> },
}

/// The call of a function that [`Entry::At`] runs.
#[derive(Clone, Copy)]
struct CallEntry {
	/// Whether the function was called at the span of the entry, or by a
	/// builtin, which has no position.
	positioned: bool,
	/// Whether the argument is still being checked against the formals.
	formals: bool,
}

/// The state of running bytecode. Frames are copied on every call, force and
/// return, so this only holds what running the code needs. The trace of a frame
/// is worked out from it when an error is reported: see
/// [`BytecodeFrame::own_trace`].
struct BytecodeFrame {
	/// The lambda currently being executed.
	lambda: Rc<Lambda>,

	/// Optional captured upvalues of this frame (if a thunk or
	/// closure if being evaluated).
	upvalues: FrameUpvalues,

	/// The attribute an attribute selection found last, for its trace frame.
	selected: Option<(NixAttrs, NixString)>,

	/// The next instruction or operand to read.
	ip: CodePointer,

	/// How the frame was entered.
	entry: Entry,

	/// The code offset after the instruction that replaced the frame's trace:
	/// a selection, or `findFile` if nothing is `selected`. Zero if none did.
	replaced_at: u32,

	/// Stack offset, i.e. the frames "view" into the VM's full stack.
	stack_offset: StackOffset,

	/// The function calls active when this frame runs, itself included if
	/// it is one; see [`VM::call_depth`].
	depth: u32,
}

const _: () = assert!(std::mem::size_of::<BytecodeFrame>() == 80);

impl BytecodeFrame {
	/// A frame at the start of `lambda`.
	#[inline(always)]
	fn new(
		lambda: Rc<Lambda>,
		upvalues: FrameUpvalues,
		entry: Entry,
		stack_offset: usize,
		depth: usize,
	) -> Self {
		debug_assert!(!lambda.chunk.code.is_empty());
		Self {
			ip: CodePointer(lambda.chunk.code.as_ptr()),
			lambda,
			upvalues,
			selected: None,
			entry,
			replaced_at: 0,
			stack_offset: StackOffset::new(stack_offset),
			depth: depth as u32,
		}
	}

	/// Retrieve an upvalue from this frame at the given index.
	#[inline(always)]
	fn upvalue(&self, idx: UpvalueIdx) -> &Value {
		&self.upvalues.static_upvalues()[idx.0]
	}

	/// Borrow the chunk of this frame's lambda.
	#[inline(always)]
	fn chunk(&self) -> &Chunk {
		&self.lambda.chunk
	}

	/// The offset of the instruction pointer in the frame's code.
	#[inline]
	fn offset(&self) -> usize {
		self.ip.0 as usize - self.chunk().code.as_ptr() as usize
	}

	/// The byte the instruction pointer is at.
	#[inline(always)]
	fn code_byte(&self) -> u8 {
		debug_assert!(
			self.offset() < self.chunk().code.len(),
			"out of bounds code at IP {} in {:p}",
			self.offset(),
			self.lambda
		);
		// SAFETY: the pointer is inside the code, as `CodePointer` requires.
		unsafe { *self.ip.0 }
	}

	/// Increment this frame's instruction pointer and return the operation that
	/// the pointer moved past.
	#[inline(always)]
	fn inc_ip(&mut self) -> Op {
		let op = self.code_byte();
		self.ip += 1;
		debug_assert!(op < Op::Invalid as u8);
		// SAFETY: instructions are only ever written as an `Op`, and the
		// pointer is at one. Checking for invalid values, as `Op::from` does,
		// would cost two machine instructions for each one executed.
		unsafe { std::mem::transmute::<u8, Op>(op) }
	}

	/// Read a one-byte operand and return it.
	#[inline(always)]
	fn read_u8(&mut self) -> u8 {
		let arg = self.code_byte();
		self.ip += 1;
		arg
	}

	/// Read a varint-encoded operand and return it. The frame pointer is
	/// incremented internally.
	#[inline(always)]
	fn read_uvarint(&mut self) -> u64 {
		// Most operands fit in vu128's single-byte representation.
		let first = self.code_byte();
		if first < 0x80 {
			self.ip += 1;
			return first.into();
		}
		self.read_long_uvarint()
	}

	#[inline(never)]
	fn read_long_uvarint(&mut self) -> u64 {
		let (arg, size) = self.chunk().read_uvarint(self.offset());
		self.ip += size;
		arg
	}

	/// Read a fixed-size u32 and increment the frame pointer.
	#[inline(always)]
	fn read_u32(&mut self) -> u32 {
		u32::from_le_bytes([
			self.read_u8(),
			self.read_u8(),
			self.read_u8(),
			self.read_u8(),
		])
	}

	/// Whether the next instruction is `op`. Not for use after
	/// [`Op::Return`], which nothing follows.
	#[inline(always)]
	fn next_is(&self, op: Op) -> bool {
		self.code_byte() == op as u8
	}

	/// Whether the next instructions call the value on top of the stack, once
	/// it is forced. Not for use after [`Op::Return`].
	#[inline(always)]
	fn calls_result(&self) -> bool {
		// SAFETY: `Op::Force` is not the last instruction of any code, so if
		// the pointer is at one, the next byte is inside the code too.
		self.next_is(Op::Force) && unsafe { *self.ip.0.wrapping_add(1) } == Op::Call as u8
	}

	/// Move past the next instruction, whose effect the running one has
	/// already had. Only for frames no observer watches.
	#[inline(always)]
	fn skip_fused(&mut self) {
		#[cfg(feature = "eval-diagnostics")]
		crate::perf_counters::opcode(self.code_byte());
		self.ip += 1;
	}

	/// Take the conditional jump that follows a [`Op::JumpIfCatchable`] which
	/// found the boolean `condition`, if there is one. Returns whether the
	/// [`Op::Pop`] of the condition at its destination was passed as well,
	/// which leaves the pop to the caller.
	#[inline(always)]
	fn branch_on(&mut self, condition: bool) -> bool {
		let jumps_on = if self.next_is(Op::JumpIfFalse) {
			false
		} else if self.next_is(Op::JumpIfTrue) {
			true
		} else {
			return false;
		};
		self.skip_fused();
		let offset = self.read_u32() as usize;
		debug_assert!(offset != 0);
		if condition == jumps_on {
			self.ip += offset;
		}
		let pops = self.next_is(Op::Pop);
		if pops {
			self.skip_fused();
		}
		pops
	}

	/// Construct an error result from the given ErrorKind and the source span
	/// of the current instruction.
	pub fn error<T, IO>(&self, vm: &VM<IO>, kind: ErrorKind) -> Result<T, Error> {
		Err(kind).with_span(self, vm)
	}

	/// Record the attribute a selection found, for CppNix's trace frame of
	/// the selection.
	#[inline(always)]
	fn record_selection(&mut self, attrs: NixAttrs, key: NixString) {
		if self.lambda.selection_path().is_some() {
			self.selected = Some((attrs, key));
			self.replaced_at = self.offset() as u32;
		}
	}

	/// Whether the argument of the function this frame runs is still being
	/// checked against its formals.
	fn checks_formals(&self) -> bool {
		self.replaced_at == 0
			&& match self.entry {
				Entry::Thunk => false,
				Entry::Call { formals } => formals,
				Entry::At { call, .. } => call.is_some_and(|call| call.formals),
			}
	}

	/// The argument passed the check, so the function's body begins.
	#[inline(always)]
	fn finish_formals(&mut self) {
		match &mut self.entry {
			Entry::Call { formals }
			| Entry::At {
				call: Some(CallEntry { formals, .. }),
				..
			} => *formals = false,
			Entry::Thunk | Entry::At { call: None, .. } => {}
		}
	}

	/// The trace frame of this frame itself, before those of the contexts
	/// around its current instruction. `below` is the frame under this one.
	fn own_trace<'f>(&'f self, below: Option<&'f Frame>) -> TraceEntry<'f> {
		if self.replaced_at != 0 {
			// The replacement also took the place of the contexts around it, and
			// the end of the innermost one removed it.
			let (at, ip) = (self.replaced_at as usize, self.offset());
			let contexts = self.lambda.contexts();
			if contexts
				.iter()
				.any(|context| context.encloses(at) && context.ended(ip))
			{
				return TraceEntry::Empty;
			}
			return match (&self.selected, self.lambda.selection_path()) {
				(Some((attrs, key)), Some(path)) => TraceEntry::Select { path, attrs, key },
				_ => TraceEntry::FindFile(self.chunk().get_span(CodeIdx(at - 1))),
			};
		}
		let (call_site, formals) = match self.entry {
			Entry::Thunk | Entry::At { call: None, .. } => return TraceEntry::Empty,
			Entry::Call { formals } => {
				let caller = caller_frame(below);
				let positioned = !caller.lambda.omit_call_position;
				(positioned.then(|| caller.current_span()), formals)
			}
			Entry::At {
				span,
				call: Some(call),
			} => (call.positioned.then_some(span), call.formals),
		};
		TraceEntry::Call {
			lambda: &self.lambda,
			call_site,
			formals,
		}
	}

	/// The contexts around the current instruction, outermost first.
	fn contexts(&self) -> impl Iterator<Item = &CodeContext> {
		let ip = self.offset();
		// A selection replaces the contexts around it: see `own_trace`.
		let since = self.replaced_at;
		self.lambda
			.contexts()
			.iter()
			.filter(move |context| context.start >= since && context.encloses(ip))
	}

	/// Returns the current span. This is potentially expensive and should only
	/// be used when actually constructing an error or warning.
	pub fn current_span(&self) -> Span {
		self.chunk().get_span(CodeIdx(self.offset() - 1))
	}
}

/// The bytecode frame whose `Op::Call` entered the frame above it.
fn caller_frame(below: Option<&Frame>) -> &BytecodeFrame {
	match below {
		Some(Frame::Bytecode(frame)) => frame,
		_ => unreachable!("a called frame lies above its caller"),
	}
}

/// A frame represents an execution state of the VM. The VM has a stack of
/// frames representing the nesting of execution inside of the VM, and operates
/// on the frame at the top.
///
/// When a frame has been fully executed, it is removed from the VM's frame
/// stack and expected to leave a result [`Value`] on the top of the stack.
enum Frame {
	/// A lazy addErrorContext boundary. Errors resume at this frame, so
	/// nested contexts use the VM stack rather than the Rust call stack.
	///
	/// The traces of the frames below it are counted only when a context
	/// message is needed: those frames stay suspended, and so unchanged,
	/// while this boundary is on the stack.
	ErrorContext {
		context: Value,
		span: Span,
		depth: usize,
		stack_base: usize,
	},
	ContextMessage {
		// Errors are cold. Keeping the full Error here enlarges every hot
		// bytecode/generator frame stored in the same enum.
		result: Result<Value, Box<Error>>,
		span: Span,
		depth: usize,
		outer_traces: usize,
	},
	/// A synchronous builtin awaiting its next strict argument.
	Builtin {
		pending: crate::value::PendingBuiltin,
		span: Span,
		depth: u32,
		/// Usually [`FrameTrace::Builtin`], which holds the name. Without it,
		/// `pending` knows the name.
		trace: FrameTrace,
	},
	/// The execution of noxi bytecode within a thunk, function or closure.
	Bytecode(BytecodeFrame),

	/// Generator represents a frame that can yield further
	/// instructions to the VM while its execution is being driven.
	///
	/// A generator is essentially an asynchronous function that can
	/// be suspended while waiting for the VM to do something (e.g.
	/// thunk forcing), and resume at the same point.
	Generator {
		/// human-readable description of the generator,
		name: &'static str,

		/// Span from which the generator was launched.
		span: Span,

		state: GeneratorState,

		/// Generator itself, which can be resumed with `.resume()`.
		generator: Generator,

		/// The function calls active when this frame runs.
		depth: u32,

		/// The CppNix trace frames this frame contributes to errors.
		trace: FrameTrace,
	},

	/// The `force` generator of a suspended thunk, whose code the VM entered
	/// directly instead. It runs once that code returns, storing the result
	/// and leaving it on the stack as the generator would.
	Force {
		/// The thunk being forced, a blackhole until it is updated.
		// None for a freshly constructed, immediately forced expression:
		// its result has no other owner and needs no memoization cell.
		thunk: Option<Thunk>,

		/// Where the thunk was suspended, the span its generator would have.
		span: Span,

		/// Where the thunk was forced. `None` for an immediately forced
		/// expression: the `Force` operation of the bytecode frame directly
		/// below, which stays suspended there, and whose span is looked up
		/// only when needed.
		forced_at: Option<Span>,

		/// The function calls active when this frame runs.
		depth: u32,

		/// Whether the force went through a thunk whose value was another
		/// thunk. The frame then stands for the generator that follows those,
		/// which does not mark a failure as memoized.
		followed: bool,

		/// The thunks it went through that also get the value.
		aliases: Aliases,
	},
}

const _: () = assert!(std::mem::size_of::<Frame>() <= 104);

/// What a native frame contributes to a CppNix-style error trace. Bytecode
/// frames work theirs out when needed: see [`BytecodeFrame::own_trace`].
#[derive(Clone, Debug, Default)]
pub(crate) enum FrameTrace {
	/// Thunks, internal generators and the top level add nothing.
	#[default]
	None,

	/// A builtin applied to all its arguments: `while calling the 'NAME'
	/// builtin`, at the call unless another builtin made it.
	Builtin {
		name: &'static str,
		call_site: Option<Span>,
		// Boxed: usually absent, and it would make every frame larger.
		contexts: Option<Box<BuiltinContexts>>,
		path: Option<Rc<std::cell::RefCell<Vec<Trace>>>>,
	},

	/// Frames a generator maintains as it runs, such as the path of the
	/// element a deep force is forcing.
	Dynamic(Rc<std::cell::RefCell<Vec<Trace>>>),

	/// A fixed frame without a position, such as the context of a string
	/// coercion a builtin requested.
	Context(&'static str),

	/// A fixed frame, such as the condition of an assertion being compared.
	Frame(Trace),
}

/// The runtime contexts a running builtin sets for the values it forces.
#[derive(Clone, Debug)]
pub(crate) enum BuiltinContexts {
	/// Frames given in full.
	Traces(Vec<Trace>),

	/// One frame, its hint built only when a trace needs it.
	Static(Option<Span>, &'static str),

	/// Frames without a position, each a prefix followed by a value as
	/// CppNix's `ValuePrinter` prints it with the error options. Like
	/// CppNix, which adds such frames as an error passes, the value is
	/// printed only when a trace needs the frame.
	Printed(Vec<(&'static str, Value)>),

	/// One frame without a position, repeated, as CppNix adds the same
	/// frame at each level of a recursion an error passes.
	Repeated(&'static str, usize),
}

impl FrameTrace {
	/// The name of the builtin whose frame has this trace.
	fn builtin_name(&self) -> Option<&'static str> {
		match self {
			FrameTrace::Builtin { name, .. } => Some(name),
			_ => None,
		}
	}
}

/// The frame that is running, which is not on the frame stack.
enum Running<'f> {
	Bytecode(&'f BytecodeFrame),
	Native(&'f FrameTrace),
}

/// One entry of the trace of a frame, before it is turned into the [`Trace`]
/// frames an error shows.
enum TraceEntry<'f> {
	/// Thunks and the top level add nothing.
	Empty,

	/// What a native frame adds.
	Native(&'f FrameTrace),

	/// The body of a function: `from call site` for a call in Nix code,
	/// then `while calling 'NAME'`, both only with `--show-trace`.
	Call {
		lambda: &'f Lambda,
		call_site: Option<Span>,
		/// Whether the argument is still being checked against the
		/// formals, where CppNix shows only `from call site`.
		formals: bool,
	},

	/// The thunk of an attribute selection that found an attribute: `while
	/// evaluating the attribute 'PATH'` at that attribute's definition.
	Select {
		path: &'f str,
		attrs: &'f NixAttrs,
		key: &'f NixString,
	},

	/// A failed lookup of `<...>`, which CppNix makes with `findFile`.
	FindFile(Span),

	/// The context of the code that is running.
	Context(&'f CodeContext),
}

impl Frame {
	/// The span a native frame was launched from. That of a bytecode frame can
	/// depend on the frame below it: see [`VM::entry_span`].
	#[inline(always)]
	fn native_span(&self) -> Option<Span> {
		match self {
			Frame::Bytecode(_) => None,
			Frame::Generator { span, .. }
			| Frame::Builtin { span, .. }
			| Frame::Force { span, .. }
			| Frame::ErrorContext { span, .. }
			| Frame::ContextMessage { span, .. } => Some(*span),
		}
	}
}

/// Values indexed by the expression path resolved through `EvalIO`.
/// Only final symlinks are resolved: ancestor aliases can have distinct
/// relative path semantics, and must not share an evaluation result.
#[derive(Default)]
struct ImportCache(FxHashMap<PathBuf, Value>);

impl ImportCache {
	fn get(&self, path: impl AsRef<Path>) -> Option<&Value> {
		self.0.get(path.as_ref())
	}

	fn insert(&mut self, path: PathBuf, value: Value) -> Option<Value> {
		self.0.insert(path, value)
	}
}

/// Path import cache, mapping absolute file paths to paths in the store.
#[derive(Default)]
struct PathImportCache(FxHashMap<PathBuf, PathBuf>);
impl PathImportCache {
	fn get(&self, path: impl AsRef<Path>) -> Option<PathBuf> {
		self.0.get(path.as_ref()).cloned()
	}

	fn insert(&mut self, path: PathBuf, imported_path: PathBuf) -> Option<PathBuf> {
		self.0.insert(path, imported_path)
	}
}

struct VM<'o, IO> {
	/// VM's frame stack, representing the execution contexts the VM is working
	/// through. Elements are usually pushed when functions are called, or
	/// thunks are being forced.
	frames: Vec<Frame>,

	/// The VM's top-level value stack. Within this stack, each code-executing
	/// frame holds a "view" of the stack representing the slice of the
	/// top-level stack that is relevant to its operation. This is done to avoid
	/// allocating a new `Vec` for each frame's stack.
	pub(crate) stack: Vec<Value>,

	/// Stack indices (absolute indexes into `stack`) of attribute
	/// sets from which variables should be dynamically resolved
	/// (`with`).
	with_stack: Vec<usize>,

	/// Runtime warnings collected during evaluation.
	warnings: Vec<EvalWarning>,

	/// Import cache, mapping absolute file paths to the value that
	/// they compile to. Note that this reuses thunks, too!
	// TODO: should probably be based on a file hash
	pub import_cache: ImportCache,

	/// Ordinary imports keep their resolved path even if a symlink changes.
	import_resolution_cache: FxHashMap<PathBuf, PathBuf>,

	/// Path import cache, mapping absolute file paths to paths in the store.
	// TODO: should probably be based on a file hash
	path_import_cache: PathImportCache,

	/// Data structure holding all source code evaluated in this VM,
	/// used for pretty error reporting.
	source: SourceCode,

	/// Parsed Nix search path, which is used to resolve `<...>`
	/// references.
	nix_search_path: NixSearchPath,

	/// Implementation of I/O operations used for impure builtins and
	/// features like `import`.
	io_handle: IO,

	/// Runtime observer which can print traces of runtime operations.
	observer: OptionalRuntimeObserver<'o>,

	/// Strong reference to the globals, guaranteeing that they are
	/// kept alive for the duration of evaluation.
	///
	/// This is important because recursive builtins (specifically
	/// `import`) hold a weak reference to the builtins, while the
	/// original strong reference is held by the compiler which does
	/// not exist anymore at runtime.
	#[allow(dead_code)]
	globals: Rc<GlobalsMap>,

	/// A reasonably applicable span that can be used for errors in each
	/// execution situation.
	///
	/// The VM should update this whenever control flow changes take place (i.e.
	/// entering or exiting a frame to yield control somewhere). Only a
	/// recording for [`explain`](crate::explain) reads it while bytecode runs,
	/// so bytecode frames set it only then.
	reasonable_span: Span,

	/// Whether the evaluation is recorded for [`explain`](crate::explain).
	recording: bool,

	/// This field is responsible for handling `builtins.tryEval`. When that
	/// builtin is encountered, it sends a special message to the VM which
	/// pushes the frame index that requested to be informed of catchable
	/// errors in this field.
	///
	/// The frame stack is then laid out like this:
	///
	/// ```notrust
	/// ┌──┬──────────────────────────┐
	/// │ 0│ `Result`-producing frame │
	/// ├──┼──────────────────────────┤
	/// │-1│ `builtins.tryEval` frame │
	/// ├──┼──────────────────────────┤
	/// │..│ ... other frames ...     │
	/// └──┴──────────────────────────┘
	/// ```
	///
	/// Control is yielded to the outer VM loop, which evaluates the next frame
	/// and returns the result itself to the `builtins.tryEval` frame.
	try_eval_frames: Vec<usize>,

	/// The function calls active in the running frame, CppNix's
	/// `callDepth`. Each frame records it, so that a frame resumed after
	/// others ran restores its own.
	call_depth: usize,

	/// CppNix's `max-call-depth`: a call made with more calls than this
	/// already active fails.
	max_call_depth: usize,

	/// The number of `deep_force` generators in existence. Recursion budget
	/// requests scan the frame stack for their paths only while it is not zero.
	deep_forces: Rc<std::cell::Cell<usize>>,

	/// Static capture buffers of returned frames, reused for new captures.
	capture_pool: CapturePool,

	/// The native frame the outer loop is running: its index in the frame stack
	/// and its trace, for errors raised before it is pushed back. Errors in
	/// bytecode borrow the running frame instead.
	current: (usize, FrameTrace),

	/// The position a generator gives the next call it requests, as CppNix
	/// positions a functor's call at its `__functor` attribute.
	pending_call_site: Option<Span>,

	/// Whether the bytecode loop enters the next bytecode frame itself, with
	/// the outer loop's bookkeeping, instead of returning to the outer loop
	/// for calls, forces and returns. Off while an observer is attached, so
	/// that it sees every transition.
	direct_frames: bool,

	/// Scheduler boundaries left before the next bounded cycle trial.
	#[cfg(feature = "eval-cycle-collection")]
	frames_until_collection: u32,
}

impl<'o, IO> VM<'o, IO>
where
	IO: AsRef<dyn EvalIO> + 'static,
{
	pub fn new(
		nix_search_path: NixSearchPath,
		io_handle: IO,
		observer: OptionalRuntimeObserver<'o>,
		source: SourceCode,
		globals: Rc<GlobalsMap>,
		reasonable_span: Span,
	) -> Self {
		#[cfg(feature = "eval-diagnostics")]
		{
			crate::perf_counters::layout("Frame", std::mem::size_of::<Frame>());
			crate::perf_counters::layout("BytecodeFrame", std::mem::size_of::<BytecodeFrame>());
			crate::perf_counters::layout("FrameTrace", std::mem::size_of::<FrameTrace>());
			crate::perf_counters::layout("Value", std::mem::size_of::<Value>());
			crate::perf_counters::layout("Error", std::mem::size_of::<Error>());
			crate::perf_counters::layout(
				"PendingBuiltin",
				std::mem::size_of::<crate::value::PendingBuiltin>(),
			);
			crate::perf_counters::frame_transition("vm_created");
		}
		// Observers see every outer-loop transition.
		let direct_frames = observer.0.is_none();
		Self {
			direct_frames,
			#[cfg(feature = "eval-cycle-collection")]
			frames_until_collection: 1024,
			nix_search_path,
			io_handle,
			observer,
			globals,
			reasonable_span,
			recording: crate::explain::recording(),
			source,
			frames: vec![],
			stack: vec![],
			with_stack: vec![],
			warnings: vec![],
			import_cache: Default::default(),
			import_resolution_cache: Default::default(),
			path_import_cache: Default::default(),
			try_eval_frames: vec![],
			call_depth: 0,
			max_call_depth: crate::max_call_depth(),
			deep_forces: Default::default(),
			capture_pool: Default::default(),
			current: (0, FrameTrace::None),
			pending_call_site: None,
		}
	}

	/// Push a bytecode frame onto the frame stack.
	#[inline(always)]
	fn push_bytecode_frame(&mut self, bytecode_frame: BytecodeFrame) {
		#[cfg(feature = "eval-diagnostics")]
		crate::perf_counters::frame_transition("bytecode_schedule");
		self.frames.push(Frame::Bytecode(bytecode_frame))
	}

	/// Pop the bytecode frame on top of the frame stack. It is moved straight
	/// to its destination: `Vec::pop` returns it inside a larger `Option` that
	/// is copied once more.
	#[inline(always)]
	fn pop_bytecode_frame(&mut self) -> BytecodeFrame {
		let Some(Frame::Bytecode(frame)) = self.frames.last() else {
			unreachable!("a bytecode frame is on top of the stack")
		};
		let frame: *const BytecodeFrame = frame;
		// SAFETY: the shorter length makes the vector forget the frame, which is
		// all that its variant holds, and it is read out once before the vector
		// is used again. Reading it last lets it go straight to its destination.
		unsafe {
			self.frames.set_len(self.frames.len() - 1);
			std::ptr::read(frame)
		}
	}

	/// Force a thunk as a `force` generator at `span` would. The code of a
	/// suspended thunk is entered directly, under a [`Frame::Force`] that
	/// stands in for the generator: the same frames, spans and blackhole.
	fn enqueue_force(&mut self, span: Span, thunk: Thunk) {
		if self.direct_frames
			&& let Some(value) = self.force_leaf(&thunk)
		{
			self.stack.push(value);
			return;
		}
		if let Some((lambda, upvalues)) = self.begin_force(span, thunk) {
			let frame = self.deferred_frame(lambda, upvalues);
			self.push_bytecode_frame(frame);
		}
	}

	/// Begin forcing a thunk as [`VM::enqueue_force`] does, but return the
	/// code and captures of a suspended thunk instead of pushing its
	/// [`deferred_frame`](Self::deferred_frame), for a caller that enters it
	/// at once. Otherwise the value is on the stack, or the `force` generator
	/// that will produce it was pushed.
	///
	/// The frame itself is left to the caller to build: returned from here in
	/// an `Option`, it would be copied once more on its way.
	#[inline]
	fn begin_force(&mut self, span: Span, thunk: Thunk) -> Option<(Rc<Lambda>, Upvalues)> {
		#[cfg(feature = "eval-diagnostics")]
		crate::perf_counters::frame_transition("force_schedule");
		match thunk.begin_direct_force(span) {
			Some((lambda, upvalues, suspended_at)) => {
				#[cfg(feature = "eval-diagnostics")]
				Thunk::count_mapped_entry(
					&lambda,
					if self.follows_aliases() {
						"direct"
					} else {
						"observed"
					},
				);
				self.frames.push(Frame::Force {
					thunk: Some(thunk),
					span: suspended_at,
					forced_at: Some(span),
					depth: self.call_depth as u32,
					followed: false,
					aliases: Aliases::default(),
				});
				Some((lambda, upvalues))
			}
			None if self.follows_aliases() => {
				self.follow_force(span, thunk, Aliases::default(), span)
			}
			None => {
				self.enqueue_generator("force", span, |co| Thunk::force(thunk, co, span));
				None
			}
		}
	}

	/// Whether forces follow thunks that evaluated to other thunks without the
	/// `force` generator. Observers see that generator, and a recording for
	/// [`explain`](crate::explain) names the thunks it passes.
	#[inline(always)]
	fn follows_aliases(&self) -> bool {
		self.direct_frames && !self.recording
	}

	/// Do what a `force` generator at `span` would for a thunk that is not
	/// simply suspended. The frame for its code is returned as from
	/// [`begin_force`](Self::begin_force), or its value is pushed, or the
	/// generator is pushed for the states only it handles.
	#[inline(never)]
	fn follow_force(
		&mut self,
		span: Span,
		mut thunk: Thunk,
		mut aliases: Aliases,
		forced_at: Span,
	) -> Option<(Rc<Lambda>, Upvalues)> {
		match thunk.follow_aliases(&mut aliases, forced_at) {
			Followed::Enter(lambda, upvalues) => {
				self.frames.push(Frame::Force {
					thunk: Some(thunk),
					// The generator goes on at the span of the code it entered
					// last, where an infinite recursion is reported.
					span: lambda.thunk_span(),
					forced_at: Some(forced_at),
					depth: self.call_depth as u32,
					followed: true,
					aliases,
				});
				Some((lambda, upvalues))
			}
			Followed::Value(value) => {
				self.set_current_untraced(self.frames.len());
				let value = self.trace_catchable(value, None, None);
				self.stack.push(value);
				None
			}
			Followed::Generator => {
				self.enqueue_generator("force", span, |co| {
					Thunk::force_followed(thunk, aliases, co, forced_at)
				});
				None
			}
		}
	}

	/// The frame that evaluates the code of a suspended thunk.
	#[inline(always)]
	fn deferred_frame(&self, lambda: Rc<Lambda>, upvalues: Upvalues) -> BytecodeFrame {
		BytecodeFrame::new(
			lambda,
			upvalues.into(),
			Entry::Thunk,
			self.stack.len(),
			self.call_depth,
		)
	}

	/// Mark frame `id` as running, with no trace of its own at hand. The
	/// previous trace is usually already empty, so the check spares the
	/// out-of-line drop of every assignment.
	#[inline(always)]
	fn set_current_untraced(&mut self, id: usize) {
		self.current.0 = id;
		if !matches!(self.current.1, FrameTrace::None) {
			self.current.1 = FrameTrace::None;
		}
	}

	/// Enter a bytecode frame the running bytecode loop just built, with the
	/// bookkeeping the outer loop performs when it pops a pushed frame: the
	/// frame would have been pushed and popped straight back.
	#[inline(always)]
	fn enter_built_frame(&mut self, frame: &BytecodeFrame) {
		#[cfg(feature = "eval-diagnostics")]
		{
			crate::perf_counters::frame_transition("bytecode_schedule");
			crate::perf_counters::boundary();
			crate::perf_counters::frame_transition("bytecode_enter_direct");
		}
		self.scheduler_tick();
		self.enter_bytecode(frame);
	}

	/// Set the state of the VM that belongs to the running frame. `frame` is
	/// not on the frame stack.
	#[inline(always)]
	fn enter_bytecode(&mut self, frame: &BytecodeFrame) {
		if self.recording {
			self.reasonable_span = self.entry_span(frame, self.frames.len());
		}
		self.call_depth = frame.depth as usize;
	}

	/// Force a value as a `force` generator at `span` would.
	fn enqueue_force_value(&mut self, span: Span, value: Value) {
		match value {
			Value::Thunk(thunk) => self.enqueue_force(span, thunk),
			value => self.enqueue_generator("force", span, |co| value.force_owned_genco(co, span)),
		}
	}

	/// Run the VM's primary (outer) execution loop, continuing execution based
	/// on the current frame at the top of the frame stack.
	fn execute(mut self) -> EvalResult<RuntimeResult> {
		self.execute_frames()?;
		let value = self.stack.pop().expect("runtime result");
		Ok(RuntimeResult {
			value,
			warnings: self.warnings,
		})
	}

	/// Count a scheduler boundary, before the next frame is popped.
	#[inline(always)]
	fn scheduler_tick(&mut self) {
		#[cfg(feature = "eval-cycle-collection")]
		{
			self.frames_until_collection -= 1;
			if self.frames_until_collection == 0 {
				Thunk::collect_cycles();
				self.frames_until_collection = 1024;
			}
		}
	}

	/// Prepare to continue with the next frame as the outer loop would, when
	/// it is bytecode the running bytecode loop can enter. `Frame::Force`
	/// frames on the way are finished as the outer loop would finish them.
	///
	/// If this returns true, the top of the frame stack is that bytecode
	/// frame, and the caller pops it and passes it to
	/// [`enter_bytecode`](Self::enter_bytecode). It stays there until then
	/// because each function a frame is returned through copies it again.
	///
	/// The caller has already pushed back or dropped its own frame, so the
	/// frame stack and `call_depth` match what the outer loop leaves for the
	/// entered frame.
	#[inline]
	fn prepare_direct_frame(&mut self) -> bool {
		loop {
			match self.frames.last_mut() {
				Some(Frame::Bytecode(_)) => {
					self.scheduler_tick();
					#[cfg(feature = "eval-diagnostics")]
					{
						crate::perf_counters::boundary();
						crate::perf_counters::frame_transition("bytecode_enter_direct");
					}
					return true;
				}
				// The forced code produced an ordinary value, which needs no
				// trace and no further forcing: memoize it if a thunk waits for
				// it. The next frame taken sets `current` and `call_depth` anew.
				Some(Frame::Force { thunk, aliases, .. })
					if aliases.is_empty()
						&& !matches!(
							self.stack.last(),
							Some(Value::Thunk(_) | Value::Catchable(_)) | None
						) =>
				{
					let thunk = thunk.take();
					self.scheduler_tick();
					#[cfg(feature = "eval-diagnostics")]
					{
						crate::perf_counters::boundary();
						crate::perf_counters::frame_transition("force_finish_direct");
					}
					// SAFETY: the frame's thunk was taken and it has no aliases,
					// so nothing in it needs dropping.
					unsafe { self.frames.set_len(self.frames.len() - 1) };
					if let Some(thunk) = thunk {
						let value = self.stack_pop();
						let value = thunk
							.finish_direct_force(value)
							.expect("an ordinary value finishes its thunk");
						self.stack.push(value);
					}
				}
				Some(Frame::Force { .. }) => {
					self.scheduler_tick();
					let Some(Frame::Force {
						thunk,
						span,
						forced_at,
						depth,
						followed,
						aliases,
					}) = self.frames.pop()
					else {
						unreachable!()
					};
					#[cfg(feature = "eval-diagnostics")]
					{
						crate::perf_counters::boundary();
						crate::perf_counters::frame_transition("force_finish_direct");
					}
					self.reasonable_span = span;
					let frame_id = self.frames.len();
					self.finish_force(frame_id, thunk, span, forced_at, depth, followed, aliases);
				}
				_ => return false,
			}
		}
	}

	/// Finish a `Frame::Force`: the directly entered thunk code has left its
	/// value on the stack. Kept out of line so the bytecode loop's direct
	/// transitions stay small.
	#[inline(never)]
	#[allow(
		clippy::too_many_arguments,
		reason = "these are the fields of the finished frame"
	)]
	fn finish_force(
		&mut self,
		frame_id: usize,
		thunk: Option<Thunk>,
		span: Span,
		forced_at: Option<Span>,
		depth: u32,
		followed: bool,
		mut aliases: Aliases,
	) {
		self.set_current_untraced(frame_id);
		self.call_depth = depth as usize;
		self.observer
			.observe_enter_generator(frame_id, "force", &self.stack);

		let value = self.stack_pop();
		if !followed
			&& let Value::Catchable(kind) = &value
			&& let Some(info) = kind.trace()
		{
			if info.memoized_prefix.get().is_none() {
				info.memoized_prefix
					.set(Some(self.traces(None, None).len()));
			}
		}
		let (finished, pending) = match (thunk, value) {
			(Some(thunk), value) => (thunk.finish_followed(&mut aliases, value), Some(thunk)),
			// The unnamed thunk of an immediate force would only pass on the
			// value of this one.
			(None, Value::Thunk(inner)) if self.follows_aliases() => (None, Some(inner)),
			(None, value) if matches!(value, Value::Thunk(_)) => {
				(None, Some(Thunk::new_evaluated(value)))
			}
			(None, value) => (Some(value), None),
		};
		match finished {
			Some(value) => {
				let value = self.trace_catchable(value, None, None);
				self.stack.push(value);
				self.observer
					.observe_exit_generator(frame_id, "force", &self.stack);
			}

			// The value is another thunk, which the generator forces.
			None => {
				let thunk = pending.expect("a pending force retains its thunk");
				if crate::explain::recording() {
					crate::explain::named(thunk.as_ptr() as usize, span);
				}
				let forced_at = forced_at.unwrap_or_else(|| match self.frames.last() {
					Some(Frame::Bytecode(frame)) => frame.current_span(),
					_ => unreachable!("an immediate force lies above its bytecode frame"),
				});
				if self.follows_aliases() {
					if let Some((lambda, upvalues)) =
						self.follow_force(span, thunk, aliases, forced_at)
					{
						let frame = self.deferred_frame(lambda, upvalues);
						self.push_bytecode_frame(frame);
					}
					return;
				}
				debug_assert!(aliases.is_empty());
				self.enqueue_generator("force", span, |co| Thunk::force(thunk, co, forced_at));
				self.observer
					.observe_suspend_generator(frame_id, "force", &self.stack);
			}
		}
	}

	/// Drive evaluation and resume lazy context handlers on failure.
	fn execute_frames(&mut self) -> EvalResult<()> {
		while !self.frames.is_empty() {
			self.scheduler_tick();
			// Bytecode is taken from the stack by its own loop, which spares a
			// copy of the frame.
			let native = match self.frames.last() {
				Some(Frame::Bytecode(_)) => None,
				_ => self.frames.pop(),
			};
			#[cfg(feature = "eval-diagnostics")]
			{
				crate::perf_counters::boundary();
				crate::perf_counters::frame_transition(match &native {
					None | Some(Frame::Bytecode(_)) => "bytecode_enter",
					Some(Frame::ErrorContext { .. }) => "context_enter",
					Some(Frame::ContextMessage { .. }) => "context_message_enter",
					Some(Frame::Builtin { .. }) => "builtin_enter",
					Some(Frame::Generator { .. }) => "generator_enter",
					Some(Frame::Force { .. }) => "force_finish",
				});
			}
			if let Some(span) = native.as_ref().and_then(Frame::native_span) {
				self.reasonable_span = span;
			}
			let step = (|| -> EvalResult<()> {
				let Some(frame) = native else {
					return self.run_bytecode_frame();
				};
				let frame_id = self.frames.len();
				match frame {
					Frame::Bytecode(_) => unreachable!("bytecode is left on the stack"),
					Frame::ErrorContext {
						context,
						span,
						depth,
						..
					} => {
						self.call_depth = depth;
						let value = self.stack_pop();
						if value.is_catchable() {
							self.enqueue_context_message(context, Ok(value), span, depth);
						} else {
							self.stack.push(value);
						}
					}
					Frame::ContextMessage {
						result,
						span,
						depth,
						outer_traces,
					} => {
						self.call_depth = depth;
						let context = self.stack_pop();
						if context.is_catchable() {
							self.stack.push(context);
							return Ok(());
						}
						let context = context.to_contextful_str().with_span(span, self)?;
						let mut trace = Trace::new(None, context.to_str_lossy());
						trace.always = true;
						crate::explain::context_message(
							result.as_ref().map(Value::captured_failure).ok(),
							frame_id,
							&trace.hint,
						);
						match result {
							Err(mut error) => {
								error
									.traces
									.insert(outer_traces.min(error.traces.len()), trace);
								return Err(*error);
							}
							Ok(Value::Catchable(kind)) => {
								let info = match &*kind {
									CatchableErrorKind::Traced { info, .. } if !info.relative => {
										info.clone()
									}
									_ => {
										let mut traces = self.traces(None, None);
										if let Some(info) = kind.trace() {
											traces.extend(info.traces.borrow().iter().cloned());
										}
										Rc::new(CatchableTrace {
											traces: traces.into(),
											memoized_prefix: Default::default(),
											span: kind.trace().and_then(|info| info.span),
											message: kind
												.trace()
												.and_then(|info| info.message.clone()),
											relative: false,
											capture: kind
												.trace()
												.map(|info| info.capture)
												.unwrap_or_default(),
										})
									}
								};
								let index = outer_traces.min(info.traces.borrow().len());
								info.traces.borrow_mut().insert(index, trace);
								self.stack.push(Value::Catchable(Box::new(
									CatchableErrorKind::Traced {
										kind: Box::new(kind.untraced().clone()),
										info,
									},
								)));
							}
							_ => unreachable!("successful context boundary"),
						}
					}
					Frame::Builtin {
						mut pending,
						span,
						depth,
						trace,
					} => {
						let name = trace.builtin_name().unwrap_or_else(|| pending.name());
						self.current = (frame_id, trace);
						self.call_depth = depth as usize;
						self.observer
							.observe_enter_generator(frame_id, name, &self.stack);
						let value = pending.awaiting_value().then(|| self.stack_pop());
						// The context of a forced value ends with it.
						if !matches!(value, None | Some(Value::Catchable(_)))
							&& let FrameTrace::Builtin {
								contexts: contexts @ Some(_),
								..
							} = &mut self.current.1
						{
							*contexts = None;
						}
						let action = pending.advance(value, &|| span, &|| self.recursion_budget());
						if self.run_builtin(name, pending, span, depth as usize, action)? {
							self.observer
								.observe_exit_generator(frame_id, name, &self.stack);
						} else {
							self.observer
								.observe_suspend_generator(frame_id, name, &self.stack);
						}
					}
					// Handle generator frames, which can request thunk forcing
					// during their execution.
					Frame::Generator {
						name,
						span,
						state,
						generator,
						depth,
						trace,
					} => {
						// A generator records its trace only while suspended, so the
						// running trace takes it and re-enqueuing moves it back.
						self.current = (frame_id, trace);
						self.call_depth = depth as usize;
						self.observer
							.observe_enter_generator(frame_id, name, &self.stack);

						match self.run_generator(name, span, frame_id, state, generator, None) {
							Ok(true) => {
								self.observer
									.observe_exit_generator(frame_id, name, &self.stack)
							}
							Ok(false) => {
								self.observer
									.observe_suspend_generator(frame_id, name, &self.stack)
							}

							Err(err) => return Err(err),
						};
					}

					// The code of a directly forced thunk has returned its value.
					Frame::Force {
						thunk,
						span,
						forced_at,
						depth,
						followed,
						aliases,
					} => {
						self.finish_force(
							frame_id, thunk, span, forced_at, depth, followed, aliases,
						);
					}
				}
				Ok(())
			})();
			if let Err(error) = step {
				let Some(index) = self
					.frames
					.iter()
					.rposition(|frame| matches!(frame, Frame::ErrorContext { .. }))
				else {
					return Err(error);
				};
				self.frames.truncate(index + 1);
				self.try_eval_frames.retain(|frame| *frame < index);
				let Some(Frame::ErrorContext {
					context,
					span,
					depth,
					stack_base,
				}) = self.frames.pop()
				else {
					unreachable!()
				};
				self.stack.truncate(stack_base);
				self.enqueue_context_message(context, Err(error), span, depth);
			}
		}
		Ok(())
	}

	/// Run the bytecode frame on top of the frame stack.
	fn run_bytecode_frame(&mut self) -> EvalResult<()> {
		let frame_id = self.frames.len() - 1;
		if let Some(observer) = &mut self.observer.0
			&& let Some(Frame::Bytecode(frame)) = self.frames.last()
		{
			observer.observe_enter_bytecode_frame(0, &frame.lambda, frame_id);
		}
		let completed = if self.observer.0.is_some() {
			self.execute_bytecode::<true>()?
		} else {
			self.execute_bytecode::<false>()?
		};
		if completed {
			self.observer
				.observe_exit_bytecode_frame(frame_id, &self.stack);
		} else {
			self.observer
				.observe_suspend_bytecode_frame(frame_id, &self.stack);
		}
		Ok(())
	}

	fn enqueue_context_message(
		&mut self,
		context: Value,
		result: Result<Value, Error>,
		span: Span,
		depth: usize,
	) {
		// The frames below the popped boundary are those it was pushed on.
		let outer_traces = self
			.frame_traces(None, result.as_ref().err().map(|error| error.innermost()))
			.len();
		self.call_depth = depth;
		self.frames.push(Frame::ContextMessage {
			result: result.map_err(Box::new),
			span,
			depth,
			outer_traces,
		});
		self.enqueue_generator("error_context_message", span, |co| async move {
			let context = generators::request_force(&co, context).await;
			context
				.coerce_to_string(
					co,
					CoercionKind {
						strong: false,
						import_paths: false,
					},
					span,
				)
				.await
				.trace(
					None,
					"while evaluating the error message passed to builtins.addErrorContext",
				)
		});
	}

	/// Run the VM's inner execution loop, processing noxi bytecode from a
	/// chunk. This function returns if:
	///
	/// 1. The code has run to the end, and has left a value on the top of the
	///    stack. In this case, the frame is not returned to the frame stack.
	///
	/// 2. The code encounters a generator, in which case the frame in its
	///    current state is pushed back on the stack, and the generator is left
	///    on top of it for the outer loop to execute.
	///
	/// 3. An error is encountered.
	///
	/// This function *must* ensure that it leaves the frame stack in the
	/// correct order, especially when re-enqueuing a frame to execute.
	///
	/// The return value indicates whether the bytecode has been executed to
	/// completion, or whether it has been suspended in favour of a generator.
	///
	/// The frame to run is the one on top of the frame stack.
	///
	/// The loop is compiled once for runs with an observer, which sees every
	/// instruction and frame transition, and once for all others, which then
	/// need not check for one at each instruction. The second fuses
	/// instructions and enters the next bytecode frame itself.
	fn execute_bytecode<const OBSERVED: bool>(&mut self) -> EvalResult<bool> {
		debug_assert_eq!(OBSERVED, self.observer.0.is_some());
		let mut frame = self.pop_bytecode_frame();
		self.enter_bytecode(&frame);
		loop {
			#[cfg(feature = "eval-diagnostics")]
			crate::perf_counters::opcode(frame.code_byte());
			let op = frame.inc_ip();
			if OBSERVED {
				self.observer
					.observe_execute_op(CodeIdx(frame.offset()), &op, &self.stack);
			}

			match op {
				Op::ThunkSuspended | Op::ThunkClosure => {
					let idx = frame.read_uvarint() as usize;

					let blueprint = match &frame.chunk().constants[idx] {
						Value::Blueprint(lambda) => lambda,
						_ => panic!("compiler bug: non-blueprint in blueprint slot"),
					};
					if blueprint.leaf == Leaf::Selection
						&& self.direct_frames
						&& let Some((value, size)) = self.select_in_place(&frame, blueprint)
					{
						frame.ip += size;
						self.stack.push(value);
						continue;
					}
					let blueprint = blueprint.clone();

					let mut deferred = false;
					let upvalues = self.populate_upvalues(&mut frame, &mut deferred)?;
					debug_assert!(
						upvalues.len() == blueprint.upvalue_count as usize,
						"TODO: new upvalue count not correct",
					);

					// A new thunk immediately consumed by Force cannot escape.
					// Enter its unchanged bytecode and captures directly, retaining
					// the force continuation for identical error/context handling.
					// Deferred recursive captures and observers retain the old path,
					// and so do closed expressions while recording: they can be the
					// value of a file, which an explanation names by its thunk.
					if op == Op::ThunkSuspended
						&& !OBSERVED
						&& frame.next_is(Op::Force)
						&& !deferred
						&& !(self.recording
							&& upvalues.len() == 0
							&& upvalues.with_stack_len() == 0)
					{
						debug_assert!(blueprint.suspended_span.is_some());
						let suspended_at = blueprint.thunk_span();
						frame.skip_fused();
						#[cfg(feature = "eval-diagnostics")]
						crate::perf_counters::frame_transition("immediate_force_fused");
						self.push_bytecode_frame(frame);
						// The span of the Force operation is looked up from the frame
						// below only if the forced value is itself a thunk.
						self.frames.push(Frame::Force {
							thunk: None,
							span: suspended_at,
							forced_at: None,
							depth: self.call_depth as u32,
							followed: false,
							aliases: Aliases::default(),
						});
						// There is no observer, so the frame is entered directly.
						frame = self.deferred_frame(blueprint, upvalues);
						self.enter_built_frame(&frame);
						continue;
					}

					let thunk = if op == Op::ThunkClosure {
						debug_assert!(
							((upvalues.len() > 0) || (upvalues.with_stack_len() > 0)),
							"OpThunkClosure should not be called for plain lambdas",
						);
						Thunk::new_closure_with_upvalues(blueprint, upvalues)
					} else {
						// The compiler records the span of every blueprint it emits an
						// instruction for, and the thunk takes it from there.
						debug_assert!(blueprint.suspended_span.is_some());
						Thunk::new_suspended_with_upvalues(blueprint, upvalues)
					};

					// Recursive captures remain deferred until Op::Finalise.
					self.push_thunk(thunk);
				}

				Op::Force => {
					if let Some(Value::Thunk(_)) = self.stack.last() {
						let thunk = match self.stack_pop() {
							Value::Thunk(t) => t,
							_ => unreachable!(),
						};
						let thunk = match thunk.force_if_evaluated() {
							Ok(value) => {
								self.stack.push(value);
								continue;
							}
							Err(thunk) => thunk,
						};
						if self.direct_frames
							&& let Some(value) = self.force_leaf(&thunk)
						{
							self.stack.push(value);
							continue;
						}

						let gen_span = frame.current_span();

						self.push_bytecode_frame(frame);
						if let Some((lambda, upvalues)) = self.begin_force(gen_span, thunk) {
							if !OBSERVED {
								frame = self.deferred_frame(lambda, upvalues);
								self.enter_built_frame(&frame);
								continue;
							}
							let child = self.deferred_frame(lambda, upvalues);
							self.push_bytecode_frame(child);
						} else if !OBSERVED && self.prepare_direct_frame() {
							// The value was at hand, so this frame goes on.
							frame = self.pop_bytecode_frame();
							self.enter_bytecode(&frame);
							continue;
						}
						return Ok(false);
					}
				}

				// Discard the current frame.
				Op::Return => {
					// TODO(amjoseph): I think this should assert `==` rather
					// than `<=` but it fails with the stricter condition.
					debug_assert!(self.stack.len() - 1 <= frame.stack_offset.get());
					if !OBSERVED {
						// The outer loop drops the frame before it takes the next one.
						// It goes one field at a time, as moving it whole would
						// copy it.
						drop(frame.lambda);
						drop(frame.selected);
						if let FrameUpvalues::Owned(upvalues) = frame.upvalues {
							self.capture_pool.give(upvalues);
						}
						if self.prepare_direct_frame() {
							frame = self.pop_bytecode_frame();
							self.enter_bytecode(&frame);
							continue;
						}
					}
					return Ok(true);
				}

				Op::Constant => {
					let idx = frame.read_uvarint() as usize;

					debug_assert!(
						idx < frame.chunk().constants.len(),
						"out of bounds constant at IP {} in {:p}",
						frame.offset(),
						frame.lambda
					);

					if self.direct_frames && self.select_constant(&mut frame, idx) {
						continue;
					}
					let c = &frame.lambda.chunk.constants[idx];
					push_shared(&mut self.stack, c);
					// Forcing a constant that is not a thunk changes nothing.
					if !OBSERVED && frame.next_is(Op::Force) && !matches!(c, Value::Thunk(_)) {
						frame.skip_fused();
					}
				}

				Op::GetUpvalue | Op::Call => {
					let callable = if op == Op::GetUpvalue {
						let idx = UpvalueIdx(frame.read_uvarint() as usize);
						let capture = frame.upvalue(idx);
						// Read a memoized capture as the following Force would.
						// An immediate Call can take it without a stack round trip.
						if !OBSERVED
							&& frame.next_is(Op::Force)
							&& let Some(value) = value_if_forced(capture)
						{
							frame.skip_fused();
							if !frame.next_is(Op::Call) || self.recording {
								self.stack.push(value);
								continue;
							}
							frame.skip_fused();
							value
						} else {
							push_shared(&mut self.stack, capture);
							continue;
						}
					} else {
						self.stack_pop()
					};
					if let Value::Builtin(builtin) = callable {
						let builtin_name = builtin.name();
						match self.apply_builtin(builtin, &|| frame.current_span(), true) {
							BuiltinResult::Partial(partial) => {
								self.stack.push(Value::Builtin(partial))
							}
							BuiltinResult::Synchronous(Ok(value))
								if !matches!(value, Value::Catchable(_)) =>
							{
								self.stack.push(value)
							}
							result => {
								let call_span = frame.current_span();
								let call_site = (!frame.lambda.synthetic_call).then_some(call_span);
								// Suspensions and errors retain the caller frame, including
								// its original span for the ordinary trace construction.
								self.push_bytecode_frame(frame);
								self.finish_builtin(call_span, call_site, builtin_name, result)?;
								return Ok(true);
							}
						}
						continue;
					}
					// The function a curried one returns is often called at once.
					// Nothing else can then own it, so its frame takes the captures
					// and the closure is never built.
					if !OBSERVED
						&& let Value::Closure(closure) = &callable
						&& closure.lambda.leaf == Leaf::Curried
						&& frame.calls_result()
						&& let Some((lambda, upvalues)) = self.call_curried(closure, &mut frame)
					{
						// The instruction pointer is after the last call made. If
						// that only returns yet another function, no frame is needed.
						let argument = self.stack.len() - 1;
						if lambda.leaf == Leaf::Curried
							&& let Some(value) = self.leaf_closure(&lambda, &upvalues, argument)
						{
							#[cfg(feature = "eval-diagnostics")]
							if let Value::Closure(inner) = &value {
								crate::perf_counters::frame_transition("leaf_call");
								Self::count_curried_call(&frame, &inner.lambda, &inner.upvalues);
							}
							self.stack[argument] = value;
							self.capture_pool.give(upvalues);
							continue;
						}
						self.push_bytecode_frame(frame);
						let depth = self.call_depth + usize::from(lambda.counts_as_call);
						let formals = lambda.formals.is_some();
						frame = BytecodeFrame::new(
							lambda,
							upvalues.into(),
							Entry::Call { formals },
							argument,
							depth,
						);
						self.enter_built_frame(&frame);
						continue;
					}
					if self.direct_frames
						&& let Value::Closure(closure) = &callable
						&& self.call_leaf(closure)
					{
						#[cfg(feature = "eval-diagnostics")]
						if let Some(Value::Closure(inner)) = self.stack.last() {
							Self::count_curried_call(&frame, &inner.lambda, &inner.upvalues);
						}
						continue;
					}
					// Only a generator gives a call a position, and `call_value`
					// takes it at once.
					debug_assert!(self.pending_call_site.is_none());
					let callable = match callable {
						// Enter the closure's frame at once, as the outer loop would
						// after `call_value` pushed it. Its span is looked up from
						// the calling frame only when needed.
						Value::Closure(closure) if !OBSERVED => {
							let lambda = closure.lambda();
							self.begin_call(|| frame.current_span(), Some(&frame), &lambda)?;
							// The parent frame resumes after the call. Keeping it
							// also leads to more useful error traces.
							self.push_bytecode_frame(frame);
							let formals = lambda.formals.is_some();
							frame = self.closure_frame(closure, lambda, Entry::Call { formals });
							self.enter_built_frame(&frame);
							continue;
						}
						callable => callable,
					};
					let call_span = frame.current_span();
					self.call_value(call_span, Some(frame), callable)?;

					// Enter the new call, or resume this frame, as the outer loop would.
					if !OBSERVED && self.prepare_direct_frame() {
						frame = self.pop_bytecode_frame();
						self.enter_bytecode(&frame);
						continue;
					}
					return Ok(true);
				}

				// Remove the given number of elements from the stack,
				// but retain the top value.
				Op::CloseScope => {
					let count = frame.read_uvarint() as usize;
					// Move the top value into the right position, then drop
					// the remaining values where they are.
					let target_idx = self.stack.len() - 1 - count;
					drop(self.stack.swap_remove(target_idx));
					self.stack.truncate(target_idx + 1);
				}

				Op::Closure => {
					let idx = frame.read_uvarint() as usize;
					let blueprint = match &frame.chunk().constants[idx] {
						Value::Blueprint(lambda) => lambda.clone(),
						_ => panic!("compiler bug: non-blueprint in blueprint slot"),
					};

					let upvalues = self.populate_upvalues(&mut frame, &mut false)?;
					let upvalue_count = upvalues.len();
					debug_assert!(
						upvalue_count == blueprint.upvalue_count as usize,
						"TODO: new upvalue count not correct in closure",
					);

					self.stack
						.push(Value::Closure(Rc::new(Closure::new_with_upvalues(
							upvalues, blueprint,
						))));
				}

				Op::AttrsSelect => lifted_pop! {
					self(key, attrs) => {
						let key = attribute_name(key, || frame.current_span()).with_span(&frame, self)?;
						let attrs = match attrs {
							Value::Attrs(attrs) => attrs,
							// The span takes a search, so only an error looks it up.
							other => other.to_attrs()
								.map_err(|kind| {
									let selection = frame.lambda.selection_span().unwrap_or_else(|| frame.current_span());
									kind.trace(Some(selection), "while selecting an attribute")
								})
								.with_span(&frame, self)?,
						};

						match attrs.select_name(&key) {
							Some(value) => {
								// A selection forced right away reads a memoized
								// value directly, as `Op::GetUpvalue` does.
								let forced = if !OBSERVED && frame.next_is(Op::Force) {
									value_if_forced(value)
								} else {
									None
								};
								if forced.is_some() {
									frame.skip_fused();
								}
								self.stack.push(forced.unwrap_or_else(|| value.share()));
								frame.record_selection(attrs, key);
							}

							None => {
								let name = key.to_str_lossy().into_owned();
								let suggestions = crate::diagnostics::best_matches(
									attrs.keys().map(|key| key.to_str().unwrap_or_default()),
									&name,
								);
								// CppNix reports the start of the selection.
								let span = frame.lambda.selection_span().unwrap_or_else(|| frame.current_span());
								return Err(ErrorKind::Positioned(Box::new(ErrorKind::AttributeNotFound {
									name,
									suggestions,
								})))
								.with_span((span, &frame), self);
							}
						}
					}
				},

				Op::JumpIfFalse => {
					let offset = frame.read_u32() as usize;
					debug_assert!(offset != 0);
					if !self
						.stack_peek(0)
						.as_bool()
						.map_err(|e| ErrorKind::Positioned(Box::new(e)))
						.with_span(&frame, self)?
					{
						frame.ip += offset;
					}
				}

				Op::JumpIfCatchable => {
					let offset = frame.read_u32() as usize;
					debug_assert!(offset != 0);
					match *self.stack_peek(0) {
						Value::Catchable(_) => frame.ip += offset,
						// Nearly every condition is checked here first, so decide
						// the branch on it at once. Any other value is left for
						// the following instruction to reject.
						Value::Bool(condition) if !OBSERVED => {
							if frame.branch_on(condition) {
								self.stack.pop();
							}
						}
						_ => {}
					}
				}

				Op::JumpIfNoFinaliseRequest => {
					let offset = frame.read_u32() as usize;
					debug_assert!(offset != 0);
					match self.stack_peek(0) {
						Value::FinaliseRequest(finalise) => {
							if !finalise {
								frame.ip += offset;
							}
						}
						val => panic!(
							"noxi bug: OpJumIfNoFinaliseRequest: expected FinaliseRequest, but got {}",
							val.type_of()
						),
					}
				}

				Op::Dup => {
					let value = self.stack_peek(0).clone();
					self.stack.push(value);
				}

				Op::Pop => {
					self.stack.pop();
				}

				// A failed evaluation is not a missing binding. Propagate it
				// through nested selections instead of taking the default.
				Op::AttrsTrySelect => lifted_pop! {
					self(key, attrs) => {
						let key = attribute_name(key, || frame.current_span()).with_span(&frame, self)?;
						let value = match attrs {
							Value::Attrs(attrs) => match attrs.select_name(&key) {
								Some(value) => {
									let value = value.clone();
									frame.record_selection(attrs, key);
									value
								}
								None => Value::AttrNotFound,
							},
							_ => Value::AttrNotFound,
						};
						self.stack.push(value);
					}
				},

				Op::GetLocal => {
					let local_idx = frame.read_uvarint() as usize;
					let idx = frame.stack_offset + local_idx;
					if !OBSERVED
						&& frame.next_is(Op::Force)
						&& let Some(value) = value_if_forced(&self.stack[idx])
					{
						frame.skip_fused();
						self.stack.push(value);
						continue;
					}
					self.stack.reserve(1);
					let end = self.stack.len();
					assert!(idx < end);
					let values = self.stack.as_mut_ptr();
					// SAFETY: there is room for one more value. `idx` is below
					// `end`, so the value read and the slot written are apart,
					// and the slot is initialised before it is counted.
					unsafe {
						(*values.add(idx)).share_into(&mut *values.add(end).cast());
						self.stack.set_len(end + 1);
					}
				}

				Op::JumpIfNotFound => {
					let offset = frame.read_u32() as usize;
					debug_assert!(offset != 0);
					if matches!(self.stack_peek(0), Value::AttrNotFound) {
						self.stack_pop();
						frame.ip += offset;
					}
				}

				Op::Jump => {
					let offset = frame.read_u32() as usize;
					debug_assert!(offset != 0);
					frame.ip += offset;
				}

				Op::Equal => lifted_pop! {
					self(b, a) => {
						if let Some(equal) = self.equal_if_evaluated(&a, &b, PointerEquality::ForbidAll) {
							self.stack.push(Value::Bool(equal));
							continue;
						}
						let gen_span = frame.current_span();
						self.push_bytecode_frame(frame);
						self.enqueue_generator("nix_eq", gen_span, |co| {
							a.nix_eq_owned_genco(b, co, PointerEquality::ForbidAll, gen_span)
						});
						return Ok(false);
					}
				},

				// These assertion operations error out if the stack
				// top is not of the expected type. This is necessary
				// to implement some specific behaviours of Nix
				// exactly.
				Op::AssertBool => {
					let val = self.stack_peek(0);
					// TODO(edef): propagate this into is_bool, since bottom values *are* values of any type
					if !val.is_catchable() && !val.is_bool() {
						return frame.error(
							self,
							ErrorKind::TypeError {
								expected: "bool",
								actual: val.type_of(),
								value: Some(Box::new(val.clone())),
							},
						);
					}
				}

				Op::AssertAttrs => {
					let val = self.stack_peek(0);
					// TODO(edef): propagate this into is_attrs, since bottom values *are* values of any type
					if !val.is_catchable() && !val.is_attrs() {
						let underlying = ErrorKind::TypeError {
							expected: "set",
							actual: val.type_of(),
							value: Some(Box::new(val.clone())),
						};
						let kind = if frame.checks_formals() {
							ErrorKind::WithContext {
								context: LAMBDA_ARGUMENT_CONTEXT.into(),
								span: frame.lambda.span,
								underlying: Box::new(underlying),
							}
						} else {
							underlying
						};
						return frame.error(self, kind);
					}
					// The argument is a set: the body's evaluation begins.
					frame.finish_formals();
				}

				Op::Attrs => self.run_attrset(frame.read_uvarint() as usize, &frame)?,

				Op::AttrsUpdate => lifted_pop! {
					self(rhs, lhs) => {
						let rhs = rhs.to_attrs().with_span(&frame, self)?;
						let lhs = lhs.to_attrs().with_span(&frame, self)?;
						self.stack.push(Value::attrs(lhs.update(rhs)))
					}
				},

				Op::Invert => lifted_pop! {
					self(v) => {
						let v = v.as_bool().with_span(&frame, self)?;
						self.stack.push(Value::Bool(!v));
					}
				},

				Op::List => {
					let count = frame.read_uvarint() as usize;
					let list =
						NixList::construct(count, self.stack.split_off(self.stack.len() - count));

					self.stack.push(Value::List(list));
				}

				Op::JumpIfTrue => {
					let offset = frame.read_u32() as usize;
					debug_assert!(offset != 0);
					if self
						.stack_peek(0)
						.as_bool()
						.map_err(|e| ErrorKind::Positioned(Box::new(e)))
						.with_span(&frame, self)?
					{
						frame.ip += offset;
					}
				}

				Op::HasAttr => lifted_pop! {
					self(key, attrs) => {
						let key = key.to_str().with_span(&frame, self)?;
						let result = match attrs {
							Value::Attrs(attrs) => attrs.select_name(&key).is_some(),

							// Nix allows use of `?` on non-set types, but
							// always returns false in those cases.
							_ => false,
						};

						self.stack.push(Value::Bool(result));
					}
				},

				Op::Concat => lifted_pop! {
					self(rhs, lhs) => {
						let context = "while evaluating one of the elements to concatenate";
						let list = |value: Value| {
							value.to_list().map_err(|kind| kind.trace(Some(frame.current_span()), context))
						};
						let lhs = list(lhs).with_span(&frame, self)?;
						let rhs = list(rhs).with_span(&frame, self)?;
						self.stack.push(Value::List(lhs.concat(rhs)))
					}
				},

				Op::ResolveWith => {
					let ident = self.stack_pop().to_str().with_span(&frame, self)?;

					// Re-enqueue this frame.
					let op_span = frame.current_span();
					self.push_bytecode_frame(frame);

					// Construct a generator frame doing the lookup in constant
					// stack space.
					let with_stack_len = self.with_stack.len();
					let closed_with_stack_len = self
						.last_bytecode_frame()
						.map(|frame| frame.upvalues.with_stack_len())
						.unwrap_or(0);

					self.enqueue_generator("resolve_with", op_span, |co| {
						resolve_with(co, ident.into(), with_stack_len, closed_with_stack_len)
					});

					return Ok(false);
				}

				Op::Finalise => {
					let idx = frame.read_uvarint() as usize;
					match &self.stack[frame.stack_offset + idx] {
						Value::Closure(_) => panic!("attempted to finalise a closure"),
						Value::Thunk(thunk) => {
							thunk.finalise(&self.stack[frame.stack_offset.get()..])
						}
						_ => panic!("attempted to finalise a non-thunk"),
					}
				}

				Op::CoerceToString => {
					let kind: CoercionKind = frame.read_u8().into();

					let value = self.stack_pop();
					if let Some(value) = native::coerce(&value, kind) {
						self.stack.push(value);
						continue;
					}
					let gen_span = frame.current_span();
					self.push_bytecode_frame(frame);

					self.enqueue_coercion(gen_span, value, kind, true, FrameTrace::None)?;
					return Ok(false);
				}

				Op::Interpolate => self.run_interpolate(frame.read_uvarint(), &frame)?,

				Op::ValidateClosedFormals => {
					let formals = frame.lambda.formals.as_ref().expect(
						"OpValidateClosedFormals called within the frame of a lambda without formals",
					);

					let peeked = self.stack_peek(0);
					if peeked.is_catchable() {
						continue;
					}

					let Value::Attrs(args) = peeked else {
						unreachable!("AssertAttrs validated the argument set")
					};
					for arg in &formals.arguments {
						if !arg.has_default && args.select_name(&arg.name).is_none() {
							return frame.error(
								self,
								ErrorKind::MissingArgument {
									arg: arg.name.clone(),
									lambda: frame.lambda.clone(),
								},
							);
						}
					}
					if !formals.ellipsis {
						for arg in args.keys() {
							if formals
								.arguments
								.binary_search_by(|f| f.name.cmp(arg))
								.is_err()
							{
								return frame.error(
									self,
									ErrorKind::UnexpectedArgumentFormals {
										arg: arg.clone(),
										formals_span: formals.span,
										lambda: Some(frame.lambda.clone()),
									},
								);
							}
						}
					}
				}

				Op::GetFormal => {
					let index = frame.read_uvarint() as usize;
					let formal = &frame.lambda.formals.as_ref().unwrap().arguments[index];
					let Value::Attrs(args) = &self.stack[frame.stack_offset.get()] else {
						unreachable!("formal selection follows argument validation")
					};
					// Borrow the argument set and key. Only the selected lazy value
					// has to be copied into its local slot.
					let value = args
						.select_name(&formal.name)
						.map_or(Value::AttrNotFound, Value::share);
					self.stack.push(value);
				}

				Op::Add => lifted_pop! {
					self(b, a) => {
						if let Some(value) = native::add(&a, &b) {
							self.stack.push(value);
							continue;
						}
						let gen_span = if !matches!(&a, Value::String(_) | Value::Path(_) | Value::Integer(_) | Value::Float(_)) {
							frame.lambda.addition_left_spans().and_then(|positions| positions.iter().find(|(code, _)| *code == frame.offset() - 1).map(|(_, span)| *span)).unwrap_or_else(|| frame.current_span())
						} else { frame.current_span() };
						self.push_bytecode_frame(frame);

						// OpAdd can add not just numbers, but also string-like
						// things, which requires more VM logic. This operation is
						// evaluated in a generator frame.
						self.enqueue_generator("add_values", gen_span, |co| async move {
							if !matches!(&a, Value::Integer(_) | Value::Float(_)) {
								generators::request_builtin_context(&co, vec![Trace::new(Some(gen_span), "while evaluating a path segment")]).await;
							}
							add_values(co, a, b).await.map_err(|error| {
								if matches!(error, ErrorKind::NotCoercibleToString { .. }) {
									Err::<Value, _>(error).trace(Some(gen_span), "while evaluating a path segment").unwrap_err()
								} else { error }
							})
						});
						return Ok(false);
					}
				},

				Op::Sub => lifted_pop! {
					self(b, a) => {
						let result = arithmetic_op!(&a, &b, -).with_span(&frame, self)?;
						self.stack.push(result);
					}
				},

				Op::Mul => lifted_pop! {
					self(b, a) => {
						let result = arithmetic_op!(&a, &b, *).with_span(&frame, self)?;
						self.stack.push(result);
					}
				},

				Op::Div => lifted_pop! {
					self(b, a) => {
						let result = arithmetic_op!(&a, &b, /).with_span(&frame, self)?;
						self.stack.push(result);
					}
				},

				Op::Negate => match self.stack_pop() {
					Value::Integer(i) => {
						let result = arithmetic_op!(&Value::Integer(0), &Value::Integer(i), -)
							.with_span(&frame, self)?;
						self.stack.push(result);
					}
					Value::Float(f) => self.stack.push(Value::Float(-f)),
					Value::Catchable(cex) => self.stack.push(Value::Catchable(cex)),
					v => {
						return frame.error(
							self,
							ErrorKind::TypeError {
								expected: "number (either int or float)",
								actual: v.type_of(),
								value: Some(Box::new(v.clone())),
							},
						);
					}
				},

				Op::Less => cmp_op!(self, frame, <),
				Op::LessOrEq => cmp_op!(self, frame, <=),
				Op::More => cmp_op!(self, frame, >),
				Op::MoreOrEq => cmp_op!(self, frame, >=),

				Op::FindFile => match self.stack_pop() {
					Value::UnresolvedPath(path) => {
						let resolved = self
							.nix_search_path
							.resolve(&self.io_handle, &path.to_string_lossy());
						// CppNix calls `findFile` for `<...>`, so failures show its frame.
						if resolved.is_err() {
							frame.selected = None;
							frame.replaced_at = frame.offset() as u32;
						}
						let value = match crate::nix_search_path::lookup_value(resolved) {
							Ok(value) => value,
							Err(kind) => return frame.error(self, kind),
						};
						let value = self.trace_catchable_in(value, Some(&frame), None, None);
						self.stack.push(value);
					}

					_ => panic!("noxi bug: OpFindFile called on non-UnresolvedPath"),
				},

				Op::ResolveHomePath => match self.stack_pop() {
					Value::UnresolvedPath(path) => {
						// FUTUREWORK: this only works on Linux and Darwin. Other platforms?
						let home_dir = self
							.io_handle
							.as_ref()
							.get_env(OsStr::new("HOME"))
							.filter(|h| !h.is_empty())
							.map(PathBuf::from);

						match home_dir {
							None => {
								return frame.error(
									self,
									ErrorKind::RelativePathResolution(
										"failed to determine home directory".into(),
									),
								);
							}
							Some(mut buf) => {
								buf.push(*path);
								self.stack.push(buf.into());
							}
						};
					}

					_ => {
						panic!("noxi bug: OpResolveHomePath called on non-UnresolvedPath")
					}
				},

				Op::InterpolatePath => self.run_interpolate_path(frame.read_uvarint(), &frame)?,

				Op::PushWith => self
					.with_stack
					.push(frame.stack_offset + frame.read_uvarint() as usize),

				Op::PopWith => {
					self.with_stack.pop();
				}

				Op::AssertFail => {
					let text = self
						.stack_pop()
						.to_contextful_str()
						.map(|s| bstr::ByteSlice::to_str_lossy(s.as_bytes()).into_owned())
						.unwrap_or_default();
					let failed = Value::from(CatchableErrorKind::AssertionFailed);
					let failed = self.trace_catchable_in(
						failed,
						Some(&frame),
						Some(frame.current_span()),
						Some(format!("assertion '{text}' failed")),
					);
					self.stack.push(failed);
				}

				Op::AssertEqFail => {
					let text = self
						.stack_pop()
						.to_contextful_str()
						.map(|s| bstr::ByteSlice::to_str_lossy(s.as_bytes()).into_owned())
						.unwrap_or_default();
					let rhs = self.stack_pop();
					let lhs = self.stack_pop();
					let gen_span = frame.current_span();
					self.push_bytecode_frame(frame);
					let hint = format!("while evaluating the condition of the assertion '{text}'");
					self.enqueue_generator("assert_eq", gen_span, |co| {
						assertions::assert_eq_failed(co, lhs, rhs, text)
					});
					if let Some(Frame::Generator { trace, .. }) = self.frames.last_mut() {
						*trace = FrameTrace::Frame(Trace::new(Some(gen_span), hint));
					}
					return Ok(false);
				}

				// Encountering an invalid opcode is a critical error in the
				// VM/compiler.
				Op::Invalid => {
					panic!("noxi bug: attempted to execute invalid opcode")
				}
			}
		}
	}
}

/// Implementation of helper functions for the runtime logic above.
impl<IO> VM<'_, IO>
where
	IO: AsRef<dyn EvalIO> + 'static,
{
	#[inline(always)]
	pub(crate) fn stack_pop(&mut self) -> Value {
		self.stack.pop().expect("runtime stack empty")
	}

	/// Push a thunk. The value is built in its stack slot, once there is room
	/// for it: `Vec::push` takes a finished value, whose tag and pointer would
	/// be stored apart and then loaded together, which stalls the load.
	#[inline(always)]
	fn push_thunk(&mut self, thunk: Thunk) {
		self.stack
			.extend(std::iter::once_with(move || Value::Thunk(thunk)));
	}

	#[inline(always)]
	fn stack_peek(&self, offset: usize) -> &Value {
		&self.stack[self.stack.len() - 1 - offset]
	}

	fn run_attrset(&mut self, count: usize, frame: &BytecodeFrame) -> EvalResult<()> {
		let attrs = NixAttrs::construct_from_stack(
			count,
			&mut self.stack,
			frame.chunk().attrsets_pos_spans(),
			&frame.chunk().attrset_positions,
		)
		.with_span(frame, self)?
		.map(Value::attrs)
		.into();

		self.stack.push(attrs);
		Ok(())
	}
}

impl<IO> VM<'_, IO> {
	/// The CppNix trace of the running evaluation, outermost first: the
	/// frames on the stack, then the running frame unless it was already
	/// pushed back. `error` is the error being raised, if any.
	/// `running` is the running frame if that is bytecode, which is then not
	/// on the frame stack.
	fn traces(&self, error: Option<&Error>, running: Option<&BytecodeFrame>) -> Vec<Trace> {
		self.frame_traces(self.running(running), error)
	}

	/// The running frame, unless it was already pushed back. `bytecode` is that
	/// frame if it is bytecode; otherwise the VM knows the native frame.
	fn running<'f>(&'f self, bytecode: Option<&'f BytecodeFrame>) -> Option<Running<'f>> {
		match bytecode {
			Some(frame) => Some(Running::Bytecode(frame)),
			None => (self.frames.len() <= self.current.0).then(|| Running::Native(&self.current.1)),
		}
	}

	/// The span at which `frame` was entered. It is, or would be, at `index`
	/// in the frame stack.
	#[cold]
	#[inline(never)]
	fn entry_span(&self, frame: &BytecodeFrame, index: usize) -> Span {
		match frame.entry {
			Entry::Thunk => frame.lambda.thunk_span(),
			Entry::Call { .. } => caller_frame(self.frame_below(index)).current_span(),
			Entry::At { span, .. } => span,
		}
	}

	/// The frame below `index` in the frame stack.
	fn frame_below(&self, index: usize) -> Option<&Frame> {
		index.checked_sub(1).map(|below| &self.frames[below])
	}

	/// A context frame of [`BuiltinContexts::Printed`], printed now.
	fn printed_context(&self, prefix: &str, value: &Value) -> Trace {
		let printed = ValuePrinter::print(&self.source, PrintOptions::ERROR, value);
		Trace::new(
			None,
			format!("{prefix}{}", String::from_utf8_lossy(&printed)),
		)
	}

	/// The trace entries the frame stack and the `running` frame contribute,
	/// oldest first.
	fn frame_traces(&self, running: Option<Running<'_>>, error: Option<&Error>) -> Vec<Trace> {
		let frame_count = self.frames.len() + usize::from(running.is_some());
		let mut entries: Vec<TraceEntry<'_>> = Vec::with_capacity(frame_count);
		for (index, frame) in self.frames.iter().enumerate() {
			match frame {
				Frame::Bytecode(frame) => {
					entries.push(frame.own_trace(self.frame_below(index)));
					entries.extend(frame.contexts().map(TraceEntry::Context));
				}
				Frame::Generator { trace, .. } | Frame::Builtin { trace, .. } => {
					entries.push(TraceEntry::Native(trace))
				}
				Frame::Force { .. } | Frame::ErrorContext { .. } | Frame::ContextMessage { .. } => {
					entries.push(TraceEntry::Empty)
				}
			}
		}
		match running {
			Some(Running::Bytecode(frame)) => {
				entries.push(frame.own_trace(self.frames.last()));
				entries.extend(frame.contexts().map(TraceEntry::Context));
			}
			Some(Running::Native(trace)) => entries.push(TraceEntry::Native(trace)),
			None => {}
		}
		// CppNix checks a call's arguments against the function's formals
		// before it evaluates the body, so only `from call site` applies.
		let formals_error = error.is_some_and(|error| {
			matches!(
				error.kind,
				ErrorKind::UnexpectedArgumentFormals { .. } | ErrorKind::MissingArgument { .. }
			) || error
				.contexts
				.first()
				.is_some_and(|context| context.hint == LAMBDA_ARGUMENT_CONTEXT)
		});
		let hidden = |span: &Span| self.source.is_hidden(*span);
		let mut traces = vec![];
		for (i, entry) in entries.iter().enumerate() {
			let native = match entry {
				TraceEntry::Empty => continue,
				TraceEntry::Native(trace) => trace,
				TraceEntry::Context(context) => {
					if !context.span.as_ref().is_some_and(hidden) {
						traces.push(Trace::new(context.span, *context.hint));
					}
					continue;
				}
				TraceEntry::Select { path, attrs, key } => {
					if let Some(span) = attrs.get_attr_pos(*key)
						&& !hidden(&span)
						// The derivation helper's generated output attributes do not
						// add selection frames in the reference evaluator.
						&& !self.source.get_file(span).name().starts_with("«nix-internal»/")
					{
						traces.push(Trace::new(
							Some(span),
							format!("while evaluating the attribute '{path}'"),
						));
					}
					continue;
				}
				TraceEntry::FindFile(call_site) => {
					if !hidden(call_site) {
						traces.push(Trace::new(
							Some(*call_site),
							"while calling the 'findFile' builtin",
						));
					}
					continue;
				}
				TraceEntry::Call {
					lambda,
					call_site,
					formals,
				} => {
					if lambda.span.as_ref().is_none_or(hidden)
						|| lambda.span.is_some_and(|span| {
							self.source
								.get_file(span)
								.name()
								.starts_with("«nix-internal»/")
						}) {
						continue;
					}
					let checking_formals = *formals || (formals_error && i == frame_count - 1);
					if let Some(call_site) = call_site.filter(|span| !hidden(span)) {
						traces.push(Trace {
							show_trace_only: !checking_formals,
							..Trace::new(Some(call_site), "from call site")
						});
					}
					if !checking_formals {
						let name = match &lambda.name {
							Some(name) => format!("'{name}'"),
							None => "anonymous lambda".to_owned(),
						};
						traces.push(Trace {
							show_trace_only: true,
							..Trace::new(lambda.span, format!("while calling {name}"))
						});
					}
					continue;
				}
			};
			match native {
				FrameTrace::None => {}
				FrameTrace::Dynamic(frames) => traces.extend(frames.borrow().iter().cloned()),
				FrameTrace::Context(hint) => traces.push(Trace::new(None, *hint)),
				FrameTrace::Frame(trace) => {
					if !trace.span.as_ref().is_some_and(hidden) {
						traces.push(trace.clone());
					}
				}
				FrameTrace::Builtin {
					name,
					call_site,
					contexts,
					path,
				} => {
					// A catchable error evaluated under tryEval is consumed by
					// that boundary. Its memoized trace must not retain the catcher.
					if error.is_none() && *name == "tryEval" {
						continue;
					}
					if !call_site.as_ref().is_some_and(hidden) {
						traces.push(Trace::new(
							*call_site,
							format!("while calling the '{name}' builtin"),
						));
					}
					match contexts.as_deref() {
						None => {}
						Some(BuiltinContexts::Traces(contexts)) => {
							traces.extend(contexts.iter().cloned())
						}
						Some(BuiltinContexts::Static(position, hint)) => {
							traces.push(Trace::new(*position, *hint))
						}
						Some(BuiltinContexts::Printed(contexts)) => traces.extend(
							contexts
								.iter()
								.map(|(prefix, value)| self.printed_context(prefix, value)),
						),
						Some(BuiltinContexts::Repeated(hint, count)) => {
							traces.extend(std::iter::repeat_n(Trace::new(None, *hint), *count))
						}
					}
					if let Some(path) = path {
						traces.extend(path.borrow().iter().cloned());
					}
				}
			}
		}
		traces
	}
}

impl<IO> VM<'_, IO>
where
	IO: AsRef<dyn EvalIO> + 'static,
{
	/// Record where a catchable error produced by the running frame was
	/// raised, unless `builtins.tryEval` will discard it.
	#[inline]
	pub(crate) fn trace_catchable(
		&self,
		value: Value,
		span: Option<Span>,
		message: Option<String>,
	) -> Value {
		self.trace_catchable_in(value, None, span, message)
	}

	/// [`trace_catchable`](Self::trace_catchable) with the running frame, if
	/// that is bytecode. A catchable error that carries only the
	/// frames of the generator that raised it gets the others prepended.
	#[inline]
	fn trace_catchable_in(
		&self,
		value: Value,
		running: Option<&BytecodeFrame>,
		span: Option<Span>,
		message: Option<String>,
	) -> Value {
		// Nearly every value a frame produces is not an error.
		if !matches!(value, Value::Catchable(_)) {
			return value;
		}
		self.trace_catchable_error(value, running, span, message)
	}

	#[cold]
	fn trace_catchable_error(
		&self,
		value: Value,
		running: Option<&BytecodeFrame>,
		span: Option<Span>,
		message: Option<String>,
	) -> Value {
		match value {
			Value::Catchable(kind) => match *kind {
				CatchableErrorKind::Traced { kind, info } if info.relative => {
					let mut traces = self.traces(None, running);
					traces.extend(info.traces.borrow().iter().cloned());
					Value::Catchable(Box::new(CatchableErrorKind::Traced {
						kind,
						info: Rc::new(CatchableTrace {
							traces: traces.into(),
							memoized_prefix: Default::default(),
							span: info.span,
							message: info.message.clone(),
							relative: false,
							capture: self.capture(info.span, running, info.capture.get()).into(),
						}),
					}))
				}
				kind @ CatchableErrorKind::Traced { .. } => Value::Catchable(Box::new(kind)),
				kind => Value::Catchable(Box::new(CatchableErrorKind::Traced {
					kind: Box::new(kind),
					info: Rc::new(CatchableTrace {
						traces: self.traces(None, running).into(),
						memoized_prefix: Default::default(),
						span,
						message,
						relative: false,
						capture: self.capture(span, running, None).into(),
					}),
				})),
			},
			value => value,
		}
	}

	/// Access the last bytecode frame present in the frame stack.
	fn last_bytecode_frame(&self) -> Option<&BytecodeFrame> {
		for frame in self.frames.iter().rev() {
			if let Frame::Bytecode(frame) = frame {
				return Some(frame);
			}
		}

		None
	}

	/// Push an already constructed warning.
	pub fn push_warning(&mut self, warning: EvalWarning) {
		self.warnings.push(warning);
	}

	/// Emit a warning with the given WarningKind and the source span
	/// of the current instruction.
	pub fn emit_warning(&mut self, kind: WarningKind) {
		self.push_warning(EvalWarning {
			kind,
			span: self.get_span(),
		});
	}

	/// Interpolate string fragments by popping the specified number of
	/// fragments of the stack, evaluating them to strings, and pushing
	/// the concatenated result string back on the stack.
	fn run_interpolate(&mut self, count: u64, frame: &BytecodeFrame) -> EvalResult<()> {
		// Fragments are usually strings by now: join them without copies.
		let start = self.stack.len() - count as usize;
		let fragments = &self.stack[start..];
		if fragments
			.iter()
			.all(|value| matches!(value, Value::String(_)))
		{
			let strings = fragments.iter().rev().filter_map(|value| match value {
				Value::String(string) => Some(string),
				_ => None,
			});
			let joined = NixString::from_parts(
				strings.clone().map(NixString::as_bytes),
				strings.clone().map(|string| string.len()).sum(),
				NixString::union_context(strings),
			);
			self.stack.truncate(start);
			self.stack.push(Value::String(joined));
			return Ok(());
		}

		let mut out = BString::default();
		// Interpolation propagates the context and union them.
		let mut context: NixContext = NixContext::new();

		for i in 0..count {
			let val = self.stack_pop();
			if val.is_catchable() {
				for _ in (i + 1)..count {
					self.stack.pop();
				}
				self.stack.push(val);
				return Ok(());
			}
			let mut nix_string = val.to_contextful_str().with_span(frame, self)?;
			out.push_str(nix_string.as_bstr());
			if let Some(nix_string_ctx) = nix_string.take_context() {
				context.extend(*nix_string_ctx)
			}
		}

		self.stack
			.push(Value::String(NixString::from_bytes_with_context(
				context,
				out.as_ref(),
			)));
		Ok(())
	}

	/// Interpolate path fragments by popping the specified number of
	/// fragments off the stack, evaluating them into a single path,
	/// and pushing a Path value back on the stack.
	fn run_interpolate_path(&mut self, count: u64, frame: &BytecodeFrame) -> EvalResult<()> {
		// Similar pattern to run_interpolate for strings but simpler
		let mut path_str = String::new();

		for i in 0..count {
			let val = self.stack_pop();
			if val.is_catchable() {
				// If we encounter an error, discard remaining parts and propagate the error
				for _ in (i + 1)..count {
					self.stack.pop();
				}
				self.stack.push(val);
				return Ok(());
			}

			// For path interpolation, we only accept string and path values
			match val {
				Value::String(s) => {
					path_str.push_str(&s.as_bytes().to_str_lossy());
				}
				Value::Path(p) => {
					path_str.push_str(&p.to_string_lossy());
				}
				_ => {
					return frame.error(
						self,
						ErrorKind::TypeError {
							expected: "string or path",
							actual: val.type_of(),
							value: Some(Box::new(val.clone())),
						},
					);
				}
			}
		}

		// Create a canonical path from the concatenated string
		let path = canon_path(PathBuf::from(path_str));
		self.stack.push(Value::Path(Box::new(path)));

		Ok(())
	}

	/// Apply an argument from the stack to a builtin, and attempt to call it.
	///
	/// All calls are tail-calls in noxi, as every function application is a
	/// separate thunk and OpCall is thus the last result in the thunk.
	///
	/// Due to this, once control flow exits this function, the generator will
	/// automatically be run by the VM.
	fn call_builtin(
		&mut self,
		span: Span,
		call_site: Option<Span>,
		builtin: Builtin,
	) -> EvalResult<()> {
		let builtin_name = builtin.name();
		// Started from the frame loop: a builtin that calls builtins would
		// otherwise nest on the native stack.
		let result = self.apply_builtin(builtin, &|| span, false);
		self.finish_builtin(span, call_site, builtin_name, result)
	}

	/// Apply a builtin to the argument on the stack. If `start` is set, one
	/// that runs without a generator starts at once.
	fn apply_builtin(
		&mut self,
		builtin: Builtin,
		span: &dyn Fn() -> Span,
		start: bool,
	) -> BuiltinResult {
		if let Some(observer) = &mut self.observer.0 {
			observer.observe_enter_builtin(&builtin, &self.stack);
		}
		let argument = self.stack_pop();
		let budget = || self.recursion_budget();
		let budget: Option<&dyn Fn() -> usize> = match self.runs_natively() {
			true => Some(&budget),
			false => None,
		};
		builtin.apply_at(argument, span, budget, start)
	}

	fn finish_builtin(
		&mut self,
		span: Span,
		call_site: Option<Span>,
		builtin_name: &'static str,
		result: BuiltinResult,
	) -> EvalResult<()> {
		match result {
			BuiltinResult::Pending(name, pending, action) => {
				let trace = FrameTrace::Builtin {
					name,
					call_site,
					contexts: None,
					path: None,
				};
				let depth = self.call_depth;
				match action {
					Some(action) => {
						self.current = (self.frames.len(), trace);
						self.run_builtin(name, pending, span, depth, action)?;
					}
					None => self.frames.push(Frame::Builtin {
						pending,
						span,
						depth: depth as u32,
						trace,
					}),
				}
			}
			// Partially applied builtin is just pushed back on the stack.
			BuiltinResult::Partial(partial) => self.stack.push(Value::Builtin(partial)),
			BuiltinResult::Synchronous(result) => {
				// A ready builtin has no generator frame, but its failures
				// must carry the same trace as the asynchronous path.
				let previous = std::mem::replace(
					&mut self.current,
					(
						self.frames.len(),
						FrameTrace::Builtin {
							name: builtin_name,
							call_site,
							contexts: None,
							path: None,
						},
					),
				);
				let result = result
					.with_span(span, self)
					.map(|value| self.trace_catchable(value, None, None));
				self.current = previous;
				self.stack.push(result?);
			}

			// Builtin is fully applied and the generator needs to be run by the VM.
			BuiltinResult::Called(name, generator) => self.frames.push(Frame::Generator {
				generator,
				span,
				name,
				state: GeneratorState::Running,
				depth: self.call_depth as u32,
				trace: FrameTrace::Builtin {
					name: builtin_name,
					call_site,
					contexts: None,
					path: None,
				},
			}),
		}

		Ok(())
	}

	fn call_error<T>(
		&self,
		span: Span,
		parent: Option<&BytecodeFrame>,
		kind: ErrorKind,
	) -> EvalResult<T> {
		match parent {
			Some(frame) => Err(kind).with_span((span, frame), self),
			None => Err(kind).with_span(span, self),
		}
	}

	/// Begin the call of a closure at `span`: observe it and check that it may
	/// nest any deeper. `parent` is the calling frame, not yet pushed back.
	#[inline]
	fn begin_call(
		&mut self,
		span: impl FnOnce() -> Span,
		parent: Option<&BytecodeFrame>,
		lambda: &Rc<Lambda>,
	) -> EvalResult<()> {
		self.observer.observe_tail_call(self.frames.len(), lambda);

		// Like CppNix, count nested calls, tail calls included, so
		// unbounded recursion fails instead of running forever.
		if self.call_depth > self.max_call_depth {
			return self.call_error(
				span(),
				parent,
				ErrorKind::Positioned(Box::new(ErrorKind::EvalError(
					"stack overflow; max-call-depth exceeded".into(),
				))),
			);
		}
		Ok(())
	}

	/// The frame that runs a closure whose argument is on top of the stack,
	/// after [`VM::begin_call`] allowed the call. `lambda` is the closure's.
	#[inline(always)]
	fn closure_frame(
		&self,
		closure: Rc<Closure>,
		lambda: Rc<Lambda>,
		entry: Entry,
	) -> BytecodeFrame {
		let depth = self.call_depth + usize::from(lambda.counts_as_call);
		// The stack offset is always `stack.len() - arg_count`, and
		// since this handles native Nix functions (which always take
		// only a single argument and are curried), the offset is
		// `stack_len - 1`.
		BytecodeFrame::new(lambda, closure.into(), entry, self.stack.len() - 1, depth)
	}

	fn call_value(
		&mut self,
		span: Span,
		parent: Option<BytecodeFrame>,
		callable: Value,
	) -> EvalResult<()> {
		let pending_call_site = self.pending_call_site.take();
		match callable {
			// The parent frame resumes after the call: a call in tail
			// position of a conditional or `let` is followed by more code.
			Value::Builtin(builtin) => {
				let call_site = pending_call_site.or(parent.is_some().then_some(span));
				if let Some(parent) = parent {
					self.push_bytecode_frame(parent);
				}
				self.call_builtin(span, call_site, builtin)
			}
			Value::Thunk(thunk) => {
				self.pending_call_site = pending_call_site;
				self.call_value(span, parent, thunk.value().clone())
			}

			Value::Closure(closure) => {
				let lambda = closure.lambda();
				// A position a generator gives the call is also its `span`.
				debug_assert!(pending_call_site.is_none_or(|site| site == span));
				let positioned = pending_call_site.is_some()
					|| parent
						.as_ref()
						.is_some_and(|parent| !parent.lambda.omit_call_position);
				self.begin_call(|| span, parent.as_ref(), &lambda)?;
				if let Some(parent) = parent {
					self.push_bytecode_frame(parent);
				}
				if self.direct_frames && self.call_leaf(&closure) {
					return Ok(());
				}
				let call = Some(CallEntry {
					positioned,
					formals: lambda.formals.is_some(),
				});
				let frame = self.closure_frame(closure, lambda, Entry::At { span, call });
				self.push_bytecode_frame(frame);
				Ok(())
			}

			// Attribute sets with a __functor attribute are callable.
			Value::Attrs(ref attrs) if attrs.select("__functor").is_some() => {
				// CppNix's `callFunction` calls itself for the `__functor`, so
				// each functor counts as a call, and one that returns a new
				// functor each time stops at `max-call-depth`.
				if self.call_depth > self.max_call_depth {
					return self.call_error(
						span,
						parent.as_ref(),
						ErrorKind::Positioned(Box::new(ErrorKind::EvalError(
							"stack overflow; max-call-depth exceeded".into(),
						))),
					);
				}
				let functor_site = attrs.get_attr_pos("__functor");
				let val = callable;
				let call_site = pending_call_site.or(parent.is_some().then_some(span));
				if let Some(parent) = parent {
					self.push_bytecode_frame(parent);
				}

				self.enqueue_generator("__functor call", span, move |co| {
					call_functor(co, val, functor_site)
				});
				let call_depth = self.call_depth + 1;
				if let Some(Frame::Generator { trace, depth, .. }) = self.frames.last_mut() {
					*depth = call_depth as u32;
					*trace = FrameTrace::Frame(Trace::new(
						call_site,
						"while calling a functor (an attribute set with a '__functor' attribute)",
					));
				}
				Ok(())
			}

			val @ Value::Catchable(_) => {
				// the argument that we tried to apply a catchable to
				self.stack.pop();
				// applying a `throw` to anything is still a `throw`, so we just
				// push it back on the stack.
				self.stack.push(val);
				if let Some(parent) = parent {
					self.push_bytecode_frame(parent);
				}
				Ok(())
			}

			v => self.call_error(span, parent.as_ref(), {
				let kind = ErrorKind::NotCallable(v.type_of(), Some(Box::new(v)));
				if pending_call_site.is_some()
					|| parent.as_ref().is_some_and(|frame| {
						!frame.lambda.synthetic_call || frame.lambda.generated_call_position
					}) {
					ErrorKind::Positioned(Box::new(kind))
				} else {
					kind
				}
			}),
		}
	}

	/// Run the selection or lookup that follows if the constant at `index` is
	/// the name it takes and the value on top of the stack is a set, reading
	/// both where they are. Returns whether it did. Everything else, such as
	/// reporting a missing attribute, is left to that operation.
	#[inline(always)]
	fn select_constant(&mut self, frame: &mut BytecodeFrame, index: usize) -> bool {
		let op = frame.code_byte();
		let selects = op == Op::AttrsSelect as u8 || op == Op::AttrsTrySelect as u8;
		if !selects && op != Op::HasAttr as u8 {
			return false;
		}
		let Value::String(name) = &frame.lambda.chunk.constants[index] else {
			return false;
		};
		let Some(set) = self.stack.last_mut() else {
			return false;
		};
		let Value::Attrs(attrs) = &*set else {
			return false;
		};
		if name.has_context() {
			return false;
		}
		let Some(value) = attrs.select(name) else {
			if op == Op::AttrsSelect as u8 {
				return false;
			}
			*set = if selects {
				Value::AttrNotFound
			} else {
				Value::Bool(false)
			};
			frame.skip_fused();
			return true;
		};
		if !selects {
			*set = Value::Bool(true);
			frame.skip_fused();
			return true;
		}

		// As for `Op::GetUpvalue`, read a memoized value at once if it is
		// forced next.
		let code = &frame.lambda.chunk.code[frame.offset() + 1..];
		let forced = if code[0] == Op::Force as u8 {
			value_if_forced(value)
		} else {
			None
		};
		// The trace of the selection is for errors of later operations, and
		// returning a value cannot fail.
		let key = (forced.is_none() || code[1] != Op::Return as u8).then(|| name.clone());
		let forces = forced.is_some();
		let selected = forced.unwrap_or_else(|| value.share());
		let Value::Attrs(attrs) = std::mem::replace(set, selected) else {
			unreachable!("the value was just matched")
		};
		frame.skip_fused();
		// The recorded position is the one after the selection, where error
		// contexts around the code that follows are told apart.
		if let Some(key) = key {
			frame.record_selection(attrs, key);
		}
		if forces {
			frame.skip_fused();
		}
		true
	}

	/// Finish the expression under construction in `frame`, whose blueprint is a
	/// [`Leaf::Selection`], if the next operation forces it and every value it
	/// reads is evaluated. Returns its value and the size of the code up to the
	/// end of that operation. The captures are read where they are instead of being copied.
	#[inline]
	fn select_in_place(&self, frame: &BytecodeFrame, blueprint: &Lambda) -> Option<(Value, usize)> {
		let chunk = frame.chunk();
		let ip = frame.offset();
		let (header, start) = chunk.read_capture_header(ip);
		let end = start + header.size();
		if chunk.code[end] != Op::Force as u8 {
			return None;
		}
		let list = &chunk.code[start..end];
		let captured = frame.upvalues.static_upvalues();
		let value = leaf_selection(blueprint, |index| {
			let position = header.position(list, index);
			match position.runtime_upvalue_index() {
				Some(index) => captured.get(index.0),
				None => self
					.stack
					.get(frame.stack_offset + position.runtime_stack_index()?.0),
			}
		})?;
		#[cfg(feature = "eval-diagnostics")]
		crate::perf_counters::frame_transition("leaf_selection_fused");
		Some((value, end + 1 - ip))
	}

	/// Force a thunk suspended on a [`Leaf`] body without a frame, if that needs
	/// nothing else to be evaluated. The thunk memoizes the value as usual. No
	/// blackhole is needed meanwhile, because no other code runs.
	#[inline]
	fn force_leaf(&mut self, thunk: &Thunk) -> Option<Value> {
		let value = thunk.read_leaf(|lambda, upvalues| match lambda.leaf {
			Leaf::Selection => {
				let captured = upvalues.static_upvalues();
				leaf_selection(lambda, |index| captured.get(index))
			}
			Leaf::Closure => self.leaf_closure(lambda, upvalues, self.stack.len()),
			Leaf::Curried | Leaf::None => None,
		})?;
		#[cfg(feature = "eval-diagnostics")]
		crate::perf_counters::frame_transition("leaf_force");
		if let Some(upvalues) = thunk.finish_leaf(&value) {
			self.capture_pool.give(upvalues);
		}
		Some(value)
	}

	/// Call a function with a [`Leaf::Curried`] body: replace the argument on
	/// the stack with the function it returns. Returns whether it did. A call
	/// nested too deeply is left to fail in [`VM::begin_call`].
	#[inline]
	fn call_leaf(&mut self, closure: &Closure) -> bool {
		if closure.lambda.leaf != Leaf::Curried || self.call_depth > self.max_call_depth {
			return false;
		}
		let argument = self.stack.len() - 1;
		let Some(value) = self.leaf_closure(&closure.lambda, &closure.upvalues, argument) else {
			return false;
		};
		#[cfg(feature = "eval-diagnostics")]
		crate::perf_counters::frame_transition("leaf_call");
		self.pending_call_site = None;
		self.stack[argument] = value;
		true
	}

	/// Count a call by `frame`, whose instruction pointer is after it, of a
	/// function with a [`Leaf::Curried`] body. `lambda` and `upvalues` are those
	/// of the function it returned.
	#[cfg(feature = "eval-diagnostics")]
	fn count_curried_call(frame: &BytecodeFrame, lambda: &Lambda, upvalues: &Upvalues) {
		let use_of_result = if frame.calls_result() {
			"called"
		} else {
			"kept"
		};
		let caller = match frame.lambda.synthetic_call {
			true => "mapped",
			false => "code",
		};
		let body = match lambda.leaf {
			Leaf::Curried => "curried",
			_ if lambda.formals.is_some() => "formals",
			_ => "body",
		};
		let captures = match (upvalues.with_stack_len(), upvalues.len()) {
			(0, 0..=1) => "inline",
			(0, 2..=9) => "pooled",
			(0, _) => "large",
			_ => "with",
		};
		crate::perf_counters::grouped(
			crate::perf_counters::Group::CurriedCalls,
			format!("{use_of_result}/{caller}/{body}/{captures}"),
		);
	}

	/// Call a function with a [`Leaf::Curried`] body whose result `frame` calls
	/// next, and that result if it is such a function again. This takes their
	/// arguments from the stack and moves `frame` past the calls, up to the last
	/// one, whose function is returned as its code and captures. Its argument is
	/// on top of the stack.
	///
	/// `None`, with nothing changed, if the first result needs a closure: it
	/// captures `with` scopes or values that are not there yet, the call is
	/// nested too deeply, or the evaluation is recorded.
	#[inline(never)]
	fn call_curried(
		&mut self,
		closure: &Closure,
		frame: &mut BytecodeFrame,
	) -> Option<(Rc<Lambda>, Upvalues)> {
		if self.recording || self.call_depth > self.max_call_depth {
			return None;
		}
		let mut inner = self.returned_function(&closure.lambda, &closure.upvalues)?;
		loop {
			#[cfg(feature = "eval-diagnostics")]
			{
				Self::count_curried_call(frame, &inner.0, &inner.1);
				crate::perf_counters::frame_transition("curried_call_fused");
			}
			// The argument was captured if the returned function needs it. Move
			// past the force of that function and the call of it.
			drop(self.stack_pop());
			frame.skip_fused();
			frame.skip_fused();
			if inner.0.leaf != Leaf::Curried || !frame.calls_result() {
				return Some(inner);
			}
			let Some(next) = self.returned_function(&inner.0, &inner.1) else {
				return Some(inner);
			};
			let (_, upvalues) = std::mem::replace(&mut inner, next);
			self.capture_pool.give(upvalues);
		}
	}

	/// The code and captures of the function that `lambda`, with a
	/// [`Leaf::Curried`] body and captures `upvalues`, returns for the argument
	/// on top of the stack. `None` if [`VM::call_curried`] cannot enter it.
	#[inline]
	fn returned_function(
		&mut self,
		lambda: &Lambda,
		upvalues: &Upvalues,
	) -> Option<(Rc<Lambda>, Upvalues)> {
		let chunk = &lambda.chunk;
		let (index, size) = chunk.read_uvarint(1);
		let Value::Blueprint(blueprint) = &chunk.constants[index as usize] else {
			panic!("compiler bug: non-blueprint in blueprint slot")
		};
		let (header, start) = chunk.read_capture_header(1 + size);
		if header.captures_with() {
			return None;
		}
		let mut notes = CaptureNotes::default();
		let captures = self.read_captures(
			header,
			&chunk.code[start..],
			self.stack.len() - 1,
			upvalues,
			&mut notes,
		);
		if notes.deferred || notes.missing.is_some() {
			self.capture_pool.give(captures);
			return None;
		}
		Some((blueprint.clone(), captures))
	}

	/// The closure constructed by the first operation of `lambda`, whose values
	/// start at `stack_offset` and which captured `upvalues`.
	fn leaf_closure(
		&mut self,
		lambda: &Lambda,
		upvalues: &Upvalues,
		stack_offset: usize,
	) -> Option<Value> {
		let chunk = &lambda.chunk;
		let (index, size) = chunk.read_uvarint(1);
		let Value::Blueprint(blueprint) = &chunk.constants[index as usize] else {
			panic!("compiler bug: non-blueprint in blueprint slot")
		};
		let (header, start) = chunk.read_capture_header(1 + size);
		let mut notes = CaptureNotes::default();
		let captures = self.read_captures(
			header,
			&chunk.code[start..],
			stack_offset,
			upvalues,
			&mut notes,
		);
		// An ordinary frame reports the missing capture.
		if notes.missing.is_some() {
			return None;
		}
		Some(Value::Closure(Rc::new(Closure::new_with_upvalues(
			captures,
			blueprint.clone(),
		))))
	}

	/// Populate the upvalue fields of a thunk or closure under construction.
	///
	/// See the closely tied function `emit_upvalue_data` in the compiler
	/// implementation for details on the argument processing.
	/// Sets `deferred` if a capture is a recursive one that `Op::Finalise`
	/// resolves later.
	#[inline(always)]
	fn populate_upvalues(
		&mut self,
		frame: &mut BytecodeFrame,
		deferred: &mut bool,
	) -> EvalResult<Upvalues> {
		let mut notes = CaptureNotes::default();
		let header = CaptureHeader::from_raw(frame.read_uvarint());
		let start = frame.offset();
		frame.ip += header.size();
		let upvalues = self.read_captures(
			header,
			&frame.chunk().code[start..],
			frame.stack_offset.get(),
			&frame.upvalues,
			&mut notes,
		);
		if let Some(relative) = notes.missing {
			return self.missing_capture(frame, relative);
		}
		*deferred = notes.deferred;
		Ok(upvalues)
	}

	/// Read the capture list at the start of `code`, for a body whose values
	/// start at `stack_offset` and which captured `upvalues` itself. This runs
	/// for every thunk, so the places captures come from are looked up once and
	/// the values are written straight into the buffer that keeps them.
	#[inline(never)]
	fn read_captures(
		&mut self,
		header: CaptureHeader,
		code: &[u8],
		stack_offset: usize,
		upvalues: &Upvalues,
		notes: &mut CaptureNotes,
	) -> Upvalues {
		let list = &code[..header.size()];
		let locals = &self.stack[stack_offset..];
		let captured = upvalues.static_upvalues();
		let count = header.count();

		if header.captures_with() {
			return self.read_captures_with(header, list, stack_offset, upvalues, notes);
		}
		match count {
			0 => return Upvalues::with_capacity(0),
			1 => {
				let position = header.position(list, 0);
				let mut value = MaybeUninit::uninit();
				read_capture(&mut value, position, locals, captured, notes);
				// SAFETY: `read_capture` always writes a value.
				return Upvalues::from_single(unsafe { value.assume_init() });
			}
			_ => {}
		}
		let mut values = self.capture_pool.take(count);
		assert_eq!(values.len(), count);
		if list.len() == count {
			for (slot, position) in values.iter_mut().zip(list) {
				let position = Position((*position).into());
				read_capture(slot, position, locals, captured, notes);
			}
		} else {
			for (index, slot) in values.iter_mut().enumerate() {
				let position = header.position(list, index);
				read_capture(slot, position, locals, captured, notes);
			}
		}
		// SAFETY: the buffer has `count` slots, and either loop wrote each.
		Upvalues::from_static(unsafe { values.assume_init() })
	}

	/// [`VM::read_captures`] for a list that includes the `with` scopes.
	#[inline(never)]
	fn read_captures_with(
		&self,
		header: CaptureHeader,
		list: &[u8],
		stack_offset: usize,
		upvalues: &Upvalues,
		notes: &mut CaptureNotes,
	) -> Upvalues {
		let locals = &self.stack[stack_offset..];
		let captured = upvalues.static_upvalues();
		let mut values = Vec::with_capacity(header.count());
		for index in 0..header.count() {
			let position = header.position(list, index);
			let slot = &mut values.spare_capacity_mut()[0];
			read_capture(slot, position, locals, captured, notes);
			// SAFETY: `read_capture` wrote the slot after the last value.
			unsafe { values.set_len(index + 1) };
		}
		Upvalues::from_raw_parts(values, self.capture_with_stack(upvalues))
	}

	/// The `with` scopes captured by a thunk or closure created in a body that
	/// captured `upvalues`.
	fn capture_with_stack(&self, upvalues: &Upvalues) -> Option<Rc<[Value]>> {
		if self.with_stack.is_empty() {
			// No `with` was entered since the frame's own captures, so share them.
			return upvalues.shared_with_stack().cloned();
		}
		// Start with the scopes the current bytecode frame captured, and
		// extend them with the ones entered since.
		let captured = upvalues.with_stack();
		let mut with_stack = Vec::with_capacity(captured.len() + self.with_stack.len());
		with_stack.extend_from_slice(captured);
		with_stack.extend(
			self.with_stack
				.iter()
				.map(|index| self.stack[*index].clone()),
		);
		Some(with_stack.into())
	}

	#[cold]
	#[inline(never)]
	fn missing_capture<T>(&self, frame: &BytecodeFrame, relative: usize) -> EvalResult<T> {
		frame.error(
			self,
			ErrorKind::NoxiBug {
				msg: "upvalue to be captured was missing on stack",
				metadata: Some(Rc::new(json!({
					"ip": format!("{:#x}", frame.offset() - 1),
					"stack_idx(relative)": relative,
					"stack_idx(absolute)": frame.stack_offset + relative,
				}))),
			},
		)
	}
}

/// The forced value of a [`Leaf::Selection`] body with these captures. `None`
/// if finding it needs anything beyond reading evaluated values: a thunk to be
/// forced, an error to be raised or copied, or another kind of operation, such
/// as in a default. Nothing has changed then, so the body can run as usual.
fn leaf_selection<'v>(
	lambda: &'v Lambda,
	capture: impl Fn(usize) -> Option<&'v Value>,
) -> Option<Value> {
	/// The value forcing `value` yields without running any code.
	#[inline(always)]
	fn forced(value: &Value) -> Option<&Value> {
		match value {
			// SAFETY: this function and its caller only read values until the
			// result is copied. Nothing is forced or dropped before that.
			Value::Thunk(thunk) => unsafe { thunk.memoized() },
			Value::Catchable(_) => None,
			value => Some(value),
		}
	}

	let chunk = &lambda.chunk;
	let mut ip = 0;
	// The top of the frame's stack, which holds nothing else between these
	// operations. `None` stands for `Value::AttrNotFound`.
	let mut top = None;
	loop {
		let op: Op = chunk.code[ip].into();
		ip += 1;
		match op {
			Op::GetUpvalue => {
				let (index, size) = chunk.read_uvarint(ip);
				ip += size;
				top = Some(capture(index as usize)?);
			}
			Op::Constant => {
				let (index, size) = chunk.read_uvarint(ip);
				ip += size;
				let constant = &chunk.constants[index as usize];
				let op: Op = chunk.code[ip].into();
				if !matches!(op, Op::AttrsSelect | Op::AttrsTrySelect | Op::HasAttr) {
					top = Some(constant);
					continue;
				}
				ip += 1;
				let (Value::Attrs(attrs), Value::String(name)) = (top?, constant) else {
					return None;
				};
				if name.has_context() {
					return None;
				}
				top = attrs.select(name);
				match op {
					Op::AttrsSelect if top.is_none() => return None,
					Op::HasAttr => {
						return (chunk.code[ip] == Op::Return as u8)
							.then_some(Value::Bool(top.is_some()));
					}
					_ => {}
				}
			}
			Op::Force => top = Some(forced(top?)?),
			Op::JumpIfNotFound => {
				let offset = chunk.read_u32(ip) as usize;
				ip += 4;
				if top.is_none() {
					ip += offset;
				}
			}
			Op::Jump => ip += 4 + chunk.read_u32(ip) as usize,
			Op::Return => return Some(forced(top?)?.share()),
			_ => return None,
		}
	}
}

/// What [`VM::read_captures`] found besides the values.
#[derive(Default)]
struct CaptureNotes {
	/// A capture is a recursive one that `Op::Finalise` resolves later.
	deferred: bool,
	/// The frame-relative stack slot of a capture that does not exist.
	missing: Option<usize>,
}

/// Read one capture into `slot`, from the frame's `locals` or the values it
/// `captured`. Always writes the slot.
#[inline(always)]
fn read_capture(
	slot: &mut MaybeUninit<Value>,
	position: Position,
	locals: &[Value],
	captured: &[Value],
	notes: &mut CaptureNotes,
) {
	let value = if let Some(index) = position.runtime_upvalue_index() {
		&captured[index.0]
	} else if let Some(index) = position.runtime_stack_index() {
		let Some(value) = locals.get(index.0) else {
			notes.missing = Some(index.0);
			slot.write(Value::Null);
			return;
		};
		value
	} else if let Some(index) = position.runtime_deferred_local() {
		notes.deferred = true;
		slot.write(Value::DeferredUpvalue(index));
		return;
	} else {
		panic!("noxi bug: invalid capture position emitted")
	};
	value.share_into(slot);
}

/// Push a clone of `value`, made in its stack slot.
#[inline(always)]
fn push_shared(stack: &mut Vec<Value>, value: &Value) {
	stack.reserve(1);
	value.share_into(&mut stack.spare_capacity_mut()[0]);
	// SAFETY: the slot after the last value was just written.
	unsafe { stack.set_len(stack.len() + 1) };
}

/// The value forcing `value` yields without running any code, if it is
/// evaluated. A memoized thunk is read in place, without cloning the thunk.
#[inline(always)]
fn value_if_forced(value: &Value) -> Option<Value> {
	match value {
		Value::Thunk(thunk) => thunk.value_if_evaluated(),
		value => Some(value.share()),
	}
}

// TODO(amjoseph): de-asyncify this
/// Resolve a dynamically bound identifier (through `with`) by looking
/// for matching values in the with-stacks carried at runtime.
async fn resolve_with(
	co: GenCo,
	ident: BString,
	vm_with_len: usize,
	upvalue_with_len: usize,
) -> Result<Value, ErrorKind> {
	/// Fetch and force a value on the with-stack from the VM.
	async fn fetch_forced_with(co: &GenCo, idx: usize) -> Value {
		match co.yield_(VMRequest::WithValue(idx)).await {
			VMResponse::Value(value) => value,
			msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
		}
	}

	/// Fetch and force a value on the *captured* with-stack from the VM.
	async fn fetch_captured_with(co: &GenCo, idx: usize) -> Value {
		match co.yield_(VMRequest::CapturedWithValue(idx)).await {
			VMResponse::Value(value) => value,
			msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
		}
	}

	for with_stack_idx in (0..vm_with_len).rev() {
		// TODO(tazjin): is this branch still live with the current with-thunking?
		let with = fetch_forced_with(&co, with_stack_idx).await;

		if with.is_catchable() {
			return Ok(with);
		}

		match with.to_attrs()?.select(&ident) {
			None => continue,
			Some(val) => return Ok(val.clone()),
		}
	}

	for upvalue_with_idx in (0..upvalue_with_len).rev() {
		let with = fetch_captured_with(&co, upvalue_with_idx).await;

		if with.is_catchable() {
			return Ok(with);
		}

		match with.to_attrs()?.select(&ident) {
			None => continue,
			Some(val) => return Ok(val.clone()),
		}
	}

	Err(ErrorKind::UnknownDynamicVariable(ident.to_string()))
}

// TODO(amjoseph): de-asyncify this
async fn add_values(co: GenCo, a: Value, b: Value) -> Result<Value, ErrorKind> {
	// What we try to do is solely determined by the type of the first value!
	let result = match (a, b) {
		(Value::Path(p), v) => {
			let mut path = p.into_os_string();
			match generators::request_string_coerce(
				&co,
				v,
				CoercionKind {
					strong: false,

					// Concatenating a Path with something else results in a
					// Path, so we don't need to import any paths (paths
					// imported by Nix always exist as a string, unless
					// converted by the user). In C++ Nix they even may not
					// contain any string context, the resulting error of such a
					// case can not be replicated by us.
					import_paths: false,
					// FIXME(raitobezarius): per https://b.tvl.fyi/issues/364, this is a usecase
					// for having a `reject_context: true` option here. This didn't occur yet in
					// nixpkgs during my evaluations, therefore, I skipped it.
				},
			)
			.await
			{
				Ok(vs) => {
					path.push(vs.to_os_str()?);
					crate::value::canon_path(PathBuf::from(path)).into()
				}
				Err(c) => Value::Catchable(Box::new(c)),
			}
		}
		(Value::String(s1), Value::String(s2)) => Value::String(s1.concat(&s2)),
		(Value::String(s1), v) => generators::request_string_coerce(
			&co,
			v,
			CoercionKind {
				strong: false,
				// Behaves the same as string interpolation
				import_paths: true,
			},
		)
		.await
		.map(|s2| Value::String(s1.concat(&s2)))
		.into(),
		(a @ Value::Integer(_), b) | (a @ Value::Float(_), b) => {
			if !matches!(b, Value::Integer(_) | Value::Float(_)) {
				return Err(ErrorKind::Positioned(Box::new(ErrorKind::EvalError(
					format!(
						"cannot add {} to {}",
						crate::diagnostics::show_type(&b),
						crate::diagnostics::show_type(&a)
					),
				))));
			}
			arithmetic_op!(&a, &b, +).map_err(|e| ErrorKind::Positioned(Box::new(e)))?
		}
		(a, b) => {
			let r1 = generators::request_string_coerce(
				&co,
				a,
				CoercionKind {
					strong: false,
					import_paths: false,
				},
			)
			.await;
			let r2 = generators::request_string_coerce(
				&co,
				b,
				CoercionKind {
					strong: false,
					import_paths: false,
				},
			)
			.await;
			match (r1, r2) {
				(Ok(s1), Ok(s2)) => Value::String(s1.concat(&s2)),
				(Err(c), _) => return Ok(Value::from(c)),
				(_, Err(c)) => return Ok(Value::from(c)),
			}
		}
	};

	Ok(result)
}

/// The result of a VM's runtime evaluation.
pub struct RuntimeResult {
	pub value: Value,
	pub warnings: Vec<EvalWarning>,
}

// TODO(amjoseph): de-asyncify this
/// Generator that retrieves the final value from the stack, and deep-forces it
/// before returning. When the code is the caller's own (`hidden`), as a
/// command's list of results is, each element of a list result is forced on
/// its own, without a trace frame for its index.
async fn final_deep_force(co: GenCo, hidden: bool) -> Result<Value, ErrorKind> {
	let value = generators::request_stack_pop(&co).await;
	if hidden {
		let value = generators::request_force(&co, value).await;
		if let Value::List(list) = &value {
			for element in list.iter() {
				let element = generators::request_deep_force(&co, element.clone()).await;
				if element.is_catchable() {
					return Ok(element);
				}
			}
			return Ok(value);
		}
		return Ok(generators::request_deep_force(&co, value).await);
	}
	Ok(generators::request_deep_force(&co, value).await)
}

/// Specification for how to handle top-level values returned by evaluation
#[derive(Debug, Clone, Copy, Default)]
pub enum EvalMode {
	/// The default. Values are returned from evaluations as-is, without any extra forcing or
	/// special handling.
	#[default]
	Lazy,

	/// Strictly and deeply evaluate top-level values returned by evaluation.
	Strict,
}

pub fn run_lambda<IO>(
	nix_search_path: NixSearchPath,
	io_handle: IO,
	observer: Option<&mut dyn RuntimeObserver>,
	source: SourceCode,
	globals: Rc<GlobalsMap>,
	lambda: Rc<Lambda>,
	mode: EvalMode,
) -> EvalResult<RuntimeResult>
where
	IO: AsRef<dyn EvalIO> + 'static,
{
	// Retain the top-level span of the expression in this lambda, as
	// synthetic "calls" in deep_force will otherwise not have a span
	// to fall back to.
	//
	// We exploit the fact that the compiler emits a final instruction
	// with the span of the entire file for top-level expressions.
	let root_span = lambda.chunk.get_span(CodeIdx(lambda.chunk.code.len() - 1));

	let mut vm = VM::new(
		nix_search_path,
		io_handle,
		OptionalRuntimeObserver(observer),
		source,
		globals,
		root_span,
	);

	// When evaluating strictly, synthesise a frame that will instruct
	// the VM to deep-force the final value before returning it.
	match mode {
		EvalMode::Lazy => {}
		EvalMode::Strict => {
			let hidden = vm.source.is_hidden(root_span);
			vm.enqueue_generator("final_deep_force", root_span, move |co| {
				final_deep_force(co, hidden)
			})
		}
	}

	vm.frames.push(Frame::Bytecode(BytecodeFrame::new(
		lambda,
		Upvalues::with_capacity(0).into(),
		Entry::At {
			span: root_span,
			call: None,
		},
		0,
		0,
	)));

	vm.execute()
}

/// CppNix's `getName` for a computed attribute name: it must be a string,
/// and a failure is reported at the name.
fn attribute_name(key: Value, span: impl FnOnce() -> Span) -> Result<NixString, ErrorKind> {
	match key {
		Value::String(name) => match name.context_not_allowed() {
			Some(message) => Err(ErrorKind::EvalError(message)
				.trace(Some(span()), "while evaluating an attribute name")),
			None => Ok(name),
		},
		Value::Thunk(ref thunk) if thunk.is_evaluated() => {
			attribute_name(thunk.value().clone(), span)
		}
		key => Err(ErrorKind::Positioned(Box::new(
			ErrorKind::TypeError {
				expected: "string",
				actual: key.type_of(),
				value: Some(Box::new(key.clone())),
			}
			.trace(Some(span()), "while evaluating an attribute name"),
		))),
	}
}

#[cfg(test)]
mod tests {
	use crate::Evaluation;
	use crate::observer::NoOpObserver;

	/// An observer turns off every fused instruction and direct transition, so
	/// the two evaluations must agree on the value, the errors and the traces.
	#[rstest::rstest]
	// Values memoized behind captures, locals, constants and selections.
	#[case("let s = { a.b = 1 + 1; }; in s.a.b + s.a.b")]
	#[case("let s = { a = throw \"no\"; }; in [ (builtins.tryEval s.a) (builtins.tryEval s.a) ]")]
	#[case(
		"let s = { a = throw \"no\"; }; f = x: s.a; in builtins.seq (builtins.tryEval s.a) (f 1)"
	)]
	#[case("let f = { a, b ? a + 1 }: a + b + b; in f { a = 1; } + f { a = 1; b = 5; }")]
	#[case("let x = { y = x; z = 3; }; in x.y.y.z")]
	// A thunk that evaluates to another thunk, and one that forces itself.
	#[case("let a = b; b = c; c = 1 + 2; in a + b")]
	#[case("let s = { a = s.b; b = s.a; }; in s.a")]
	// Branches that jump, fall through, carry a failure or reject a value.
	#[case("map (x: if x then 1 else 2) [ true false ]")]
	#[case("map (x: x && !x || x) [ true false ]")]
	#[case("map (x: x -> false) [ true false ]")]
	#[case("let f = x: assert x; 1; in [ (f true) (builtins.tryEval (f false)) ]")]
	#[case("if 1 then 2 else 3")]
	#[case("(x: x && true) \"no\"")]
	#[case("(x: x || true) null")]
	#[case("if throw \"no\" then 2 else 3")]
	// Scopes with one and with several locals.
	#[case("(x: let a = x; in a) 1")]
	#[case("(x: let a = x + 1; b = a + 1; c = [ a b ]; in c) 1")]
	// Calls: nested, curried, through a functor, and failing in the callee.
	#[case("let f = n: if n == 0 then 0 else 1 + f (n - 1); in f 50")]
	#[case("(a: b: c: a + b * c) 1 2 3")]
	#[case("{ __functor = self: x: self.y + x; y = 2; } 3")]
	#[case("let f = { a }: a; g = x: f x; in g { b = 1; }")]
	#[case("let f = x: x.missing; g = x: 1 + f x; in g { }")]
	#[case("let x = 1; in x 2")]
	// Builtins that run without a generator unless they are observed.
	#[case("builtins.foldl' (a: b: a + b) (1 + 1) (map (x: x * 2) [ 1 2 3 ])")]
	#[case("builtins.filter (x: if x == 2 then throw \"no\" else true) [ 1 2 (abort \"late\") ]")]
	#[case("let f = x: x; in [ (builtins.elem f [ f ]) (builtins.elem 2 [ 1 (1 + 1) ]) ]")]
	#[case("builtins.concatStringsSep \",\" [ { outPath = { outPath = \"a\"; }; } (1 + 1) ]")]
	#[case(
		"builtins.listToAttrs [ { name = \"a\" + \"b\"; value = 1; } { name = 1; value = 2; } ]"
	)]
	#[case("let v = throw \"twice\"; in [ (builtins.tryEval \"${v}\") (builtins.stringLength v) ]")]
	#[case("let l = n: if n == 0 then [ ] else [ (l (n - 1)) ]; in l 200 == l 200")]
	#[case("let f = { g = x: x; }; in [ (f == f) ([ f ] == [ f ]) ({ g = x: x; } == f) ]")]
	#[case(
		"{ type = \"derivation\"; outPath = \"a\"; b = 1; } == { type = \"derivation\"; outPath = \"a\"; }"
	)]
	#[case("[ { a = 1; } ] == [ { a = 1; b = abort \"length first\"; } ]")]
	#[case(
		"let v = throw \"key\"; in builtins.seq (builtins.tryEval v) (builtins.removeAttrs { } [ v ])"
	)]
	#[case("builtins.genList (throw \"function\") (1 + 1)")]
	#[case("builtins.removeAttrs { a = 1; b = 2; } [ (\"a\" + \"\") (1 + 1) ]")]
	// Bodies finished without a frame, and the same ones when they cannot be:
	// selections, defaults and lookups on evaluated, suspended, missing,
	// failing and mistyped operands.
	#[case(
		"let s = { a.b = 1; }; in builtins.seq s.a.b [ s.a.b (s.a ? b) (s.a.c or 2) (s ? a.c) ]"
	)]
	#[case("let s = { a = 1; }; in builtins.seq s (toString s.a + toString (s.b or s.a))")]
	#[case("let s = { a = 1; }; in builtins.seq s [ (1 + s.a) s.b ]")]
	#[case("let s = 1; in builtins.seq s [ (s.a or 2) (s ? a) s.a ]")]
	#[case("let s.a = throw \"no\"; t = builtins.tryEval s.a; in builtins.seq t [ t (s.a or 1) ]")]
	#[case("let s = throw \"no\"; in builtins.seq (builtins.tryEval s) [ (s.a or 1) ]")]
	#[case("let s = { a = s.a; }; in builtins.seq s (1 + s.a)")]
	#[case("let s = { a = { b }: b; }; in builtins.seq s.a ((s.a) { c = 1; })")]
	// Functions that only return another one, called directly and by builtins.
	#[case("let f = a: b: [ a b ]; g = f 1; in [ (g 2) (g 3) (f 4 5) (g == g) ]")]
	#[case(
		"let f = a: b: a - b; in builtins.foldl' f 10 [ 1 2 3 ] + builtins.head (map f [ 1 ]) 2"
	)]
	#[case("let f = a: b: a.x + b; in f { } 1")]
	#[case("let f = a: b: f a; in f 1 2 3 4")]
	#[case("let s = { f = x: y: x + y; }; in map (s.f 1) [ 1 2 ]")]
	// Thunks that evaluate to other thunks: a value, a remembered failure, a
	// loop, and a chain that must not use the native stack.
	#[case(r#"let a = b; b = c; c = 1 + 2; in [ a b c ]"#)]
	#[case(r#"let a = b; b = c; c = throw "no"; in [ (builtins.tryEval a) (builtins.tryEval a) (builtins.tryEval b) ]"#)]
	#[case(r#"let a = b; b = c; c = throw "no"; in builtins.seq (builtins.tryEval a) b"#)]
	#[case(r#"let a = b; b = c; c = 1 + a; in a"#)]
	#[case(
		r#"(builtins.foldl' (a: _: { v = a.v; }) { v = 7; } (builtins.genList (x: x) 100000)).v"#
	)]
	// Mapped attributes: forced twice, unused, failing, calling themselves, and
	// applying every kind of function or something that is not one.
	#[case("let s = builtins.mapAttrs (n: v: [ n v ]) { a = 1; b = 2; }; in [ s.a s.a s.b ]")]
	#[case("builtins.attrNames (builtins.mapAttrs (n: v: throw n) { a = 1; })")]
	#[case(
		"let s = builtins.mapAttrs (n: v: throw n) { a = 1; }; in [ (builtins.tryEval s.a) (builtins.tryEval s.a) ]"
	)]
	#[case("(builtins.mapAttrs (n: v: v.missing) { a = { }; }).a")]
	#[case("(builtins.mapAttrs (n: v: n + 1) { a = { }; }).a")]
	#[case("(builtins.mapAttrs (n: 1) { a = 2; }).a")]
	#[case("(builtins.mapAttrs 1 { a = 2; }).a")]
	#[case("(builtins.mapAttrs (throw \"function\") { a = 2; }).a")]
	#[case("let s = builtins.mapAttrs (n: v: s.b + v) { a = 1; b = 2; }; in s.a")]
	#[case("let s = builtins.mapAttrs (n: v: v) { a = s.b; b = s.a; }; in s.a")]
	#[case("let x = y; y = 1 + 2; s = builtins.mapAttrs (n: v: v) { a = x; }; in [ s.a x y ]")]
	#[case("builtins.mapAttrs builtins.hasAttr { a = { a = 1; }; b = { }; }")]
	#[case("builtins.mapAttrs (builtins.foldl' (a: b: a + b)) { a = [ \"b\" \"c\" ]; }")]
	#[case("builtins.mapAttrs { __functor = self: n: v: n + v; } { a = \"b\"; }")]
	#[case("builtins.mapAttrs (n: { x, y ? n }: x + y) { a = { x = \"b\"; }; }")]
	#[case("(builtins.mapAttrs (n: { x }: x) { a = { x = 1; y = 2; }; }).a")]
	#[case("(builtins.mapAttrs (n: { x }: x) { a = { }; }).a")]
	#[case("builtins.mapAttrs (n: v: with v; x) { a = { x = 1; }; }")]
	#[case("with { x = 1; }; builtins.mapAttrs (n: v: v + x) { a = 1; }")]
	#[case("(builtins.zipAttrsWith (n: vs: [ n vs ]) [ { a = 1; } { a = 2; b = 3; } ])")]
	#[case("(builtins.zipAttrsWith (n: vs: throw n) [ { a = 1; } ]).a")]
	#[case("(builtins.zipAttrsWith (n: 1) [ { a = 1; } ]).a")]
	// Curried functions called with all, some and too many arguments.
	#[case("let f = a: b: c: d: [ a b c d ]; g = f 1 2; in [ (g 3 4) (f 1 2 3 4) (f 1 2 3 5) ]")]
	#[case("let f = a: b: c: a.x; in f { } 1 2")]
	#[case("let f = a: b: c: a; in f 1 2 3 4")]
	#[case("let f = a: b: b; in f (throw \"unused\") 1")]
	#[case("let f = a: { b }: c: a + b + c; in [ (f 1 { b = 2; } 3) (f 1 { c = 2; } 3) ]")]
	#[case("let f = a: b: if a == 0 then b else f (a - 1) (b + a); in f 1000 0")]
	#[case("let f = a: b: f b a; in f 1 2")]
	#[case("let f = a: b: with a; c: x + b + c; in f { x = 1; } 2 3")]
	#[case("with { x = 1; }; let f = a: b: c: a + b + c + x; in f 1 2 3")]
	#[case("let f = a: b: c: with a; x + b + c; in f { x = 1; } 2 3")]
	#[case("let f = a: g: g a; in f 1 (x: y: x + y) 2")]
	// The second call loads a memoized capture, including a non-function.
	#[case(r#"let f = x: y: x; g = x: f x (throw "unused"); in [ (g 1) (g 2) ]"#)]
	#[case(r#"let f = { __functor = self: x: x + 1; }; g = x: f x; in [ (g 1) (g 2) ]"#)]
	#[case(r#"let f = builtins.head; g = x: f x; in [ (g [ 1 ]) (g [ ]) ]"#)]
	#[case(r#"let f = 1 + 2; g = x: f x; in builtins.seq f (g (throw "unused"))"#)]
	// Contexts around a failure, and one that a selection has replaced.
	#[case(r#"let f = x: { } // x; in true && !(f 1)"#)]
	#[case(r#"let s = { a.b = true; }; in (s.a.b && s.c) && true"#)]
	fn direct_execution_matches_observed_execution(#[case] expression: &str) {
		// Deep forcing reads every element rather than leaving thunks.
		let expression = format!("let v = ({expression}); in builtins.deepSeq v v");
		let mut observer = NoOpObserver::default();
		let observed = Evaluation::builder_pure()
			.runtime_observer(Some(&mut observer))
			.build()
			.evaluate(&expression, None);
		let direct = Evaluation::builder_pure()
			.build()
			.evaluate(&expression, None);
		assert_eq!(
			observed.value.map(|value| value.to_string()),
			direct.value.map(|value| value.to_string()),
		);
		let describe = |errors: &[crate::Error]| {
			errors
				.iter()
				.map(|error| format!("{error} at {:?}: {:?}", error.span, error.traces))
				.collect::<Vec<_>>()
		};
		assert_eq!(describe(&observed.errors), describe(&direct.errors));
	}
}
