//! This module implements generator logic for the VM. Generators are functions
//! used during evaluation which can suspend their execution during their
//! control flow, and request that the VM do something.
//!
//! This is used to keep the VM's stack size constant even when evaluating
//! deeply nested recursive data structures.
//!
//! We implement generators using the [`genawaiter`] crate.

use core::pin::Pin;
use genawaiter::rc::Co;
pub use genawaiter::rc::Gen;
use std::ffi::OsString;
use std::fmt::Display;
use std::future::Future;

use crate::FileType;
use crate::NixSearchPathEntry;
use crate::NixString;
use crate::value::{PointerEquality, PrintOptions, ValuePrinter};
use crate::warnings::{EvalWarning, WarningKind};

use super::*;

// -- Implementation of generic generator logic.

/// States that a generator can be in while being driven by the VM.
pub(crate) enum GeneratorState {
	/// Normal execution of the generator.
	Running,

	/// Generator is awaiting the result of a forced value.
	AwaitingValue,

	/// Generator is awaiting the result of an argument forced under a
	/// builtin context frame, which is cleared once the value arrives unless
	/// it is catchable.
	AwaitingValueInContext,
}

/// Messages that can be sent from generators *to* the VM. In most
/// cases, the VM will suspend the generator when receiving a message
/// and enter some other frame to process the request.
///
/// Responses are returned to generators via the [`VMResponse`] type.
pub enum VMRequest {
	/// Look up a builtin in this evaluation, preserving its compiler globals.
	Builtin(&'static str),
	/// Request that the VM forces this value. This message is first sent to the
	/// VM with the unforced value, then returned to the generator with the
	/// forced result.
	ForceValue(Value),

	/// Request that the VM deep-forces the value.
	DeepForceValue(Value),

	/// Request the value at the given index from the VM's with-stack, in forced
	/// state.
	///
	/// The value is returned in the `ForceValue` message.
	WithValue(usize),

	/// Request the value at the given index from the *captured* with-stack, in
	/// forced state.
	CapturedWithValue(usize),

	/// Request that the two values be compared for Nix equality. The result is
	/// returned in the `ForceValue` message.
	NixEquality(Box<(Value, Value)>, PointerEquality),

	/// Push the given value to the VM's stack. This is used to prepare the
	/// stack for requesting a function call from the VM.
	///
	/// The VM does not respond to this request, so the next message received is
	/// `Empty`.
	StackPush(Value),

	/// Pop a value from the stack and return it to the generator.
	StackPop,

	/// Request that the VM coerces this value to a string.
	/// Coerce a value to a string, with the CppNix trace frame of a failure.
	StringCoerce(Value, CoercionKind, Option<&'static str>),

	/// Request that the VM calls the given value, with arguments already
	/// prepared on the stack. Value must already be forced.
	Call(Value),

	/// Call an evaluated function with one argument in a single request.
	CallWith {
		callable: Value,
		argument: Value,
	},

	/// Call an evaluated function at a position, with its argument given
	/// or already prepared on the stack.
	CallAt {
		callable: Value,
		argument: Option<Value>,
		call_site: Option<Span>,
	},

	/// Request a bytecode frame entering the given lambda immediately. This can be
	/// used to force thunks.
	EnterLambda {
		lambda: Rc<Lambda>,
		upvalues: FrameUpvalues,
		span: Span,
	},

	/// Emit a runtime warning (already containing a span) through the VM.
	EmitWarning(EvalWarning),

	/// Emit a runtime warning through the VM. The span of the current generator
	/// is used for the final warning.
	EmitWarningKind(WarningKind),

	/// Request a lookup in the VM's import cache, which tracks the
	/// thunks yielded by previously imported files.
	ImportCacheLookup(PathBuf),

	/// Provide the VM with an imported value for a given path, which
	/// it can populate its input cache with.
	ImportCachePut(PathBuf, Value),

	/// Request that the VM imports the given path through its I/O interface.
	PathImport(PathBuf),

	/// Request that the VM opens the specified file and provides a reader.
	OpenFile(PathBuf),

	/// Get the source accessor name for a file without changing how it is opened.
	SourceDisplayPath(PathBuf),

	/// Read a contextual Nix string from a file.
	ReadFile(PathBuf),

	/// Resolve an expression path through the evaluation filesystem.
	ResolveImportPath {
		path: PathBuf,
		memoize: bool,
	},

	/// Realize a path string through the evaluator's store integration.
	RealisePath(NixString),

	/// Ensure an appended context dependency exists in a writable store.
	EnsureContextPath(PathBuf),

	/// Read the raw attributes of a registered derivation, if applicable.
	ImportDerivation(PathBuf),

	/// Request that the VM checks whether the given path exists.
	PathExists(PathBuf),

	/// Request that the VM reads the given path.
	ReadDir(PathBuf),

	/// Request a reasonable span from the VM.
	Span,

	/// Request evaluation of `builtins.tryEval` from the VM.
	TryForce(Value),

	/// Add a lazy user context to an evaluation failure.
	ErrorContext(Value, Value),
	BuiltinContext(Vec<crate::errors::Trace>),
	/// Force a value under one builtin context frame, as a
	/// `BuiltinContext` request before a `ForceValue` and an empty one after
	/// it would. The frame stays if the value is catchable.
	ForceInContext(Value, Option<Span>, &'static str),
	/// Set builtin contexts whose values are printed only when a trace
	/// needs them.
	BuiltinContextPrinted(Vec<(&'static str, Value)>),
	/// Set builtin context frames that are one positionless frame
	/// repeated, built only when a trace needs them.
	BuiltinContextRepeated(&'static str, usize),
	RecursionBudget,
	/// Count one more call for the running generator, as CppNix's
	/// `addCallDepth` does for work it nests without calling a function.
	AddCallDepth,
	TracePath(std::rc::Rc<std::cell::RefCell<Vec<crate::errors::Trace>>>),

	/// Request the VM for the file type of the given path.
	ReadFileType(PathBuf),

	// Request that the VM reads the given environment variable.
	GetEnv(OsString),

	/// Request column, line and file name for the given span.
	/// Used by builtins.unsafeGetAttrPos
	GetSpanPos(Span),
	Position(Span),

	/// Request the doc comment of the lambda starting at the span, or with
	/// `false`, of the attribute whose path starts there.
	DocComment(Span, bool),

	/// Request that the VM looks `path` up in a lookup path of `entries`.
	FindFile(Vec<NixSearchPathEntry>, String),

	/// Request that the VM prints the value as CppNix's `ValuePrinter`
	/// does, which needs the source positions of functions.
	Print(Value, PrintOptions),
}

/// Human-readable representation of a generator message, used by observers.
impl Display for VMRequest {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			VMRequest::ForceValue(v) => write!(f, "force_value({})", v.type_of()),
			VMRequest::DeepForceValue(v) => {
				write!(f, "deep_force_value({})", v.type_of())
			}
			VMRequest::WithValue(_) => write!(f, "with_value"),
			VMRequest::CapturedWithValue(_) => write!(f, "captured_with_value"),
			VMRequest::NixEquality(values, ptr_eq) => {
				write!(
					f,
					"nix_eq({}, {}, PointerEquality::{:?})",
					values.0.type_of(),
					values.1.type_of(),
					ptr_eq
				)
			}
			VMRequest::StackPush(v) => write!(f, "stack_push({})", v.type_of()),
			VMRequest::StackPop => write!(f, "stack_pop"),
			VMRequest::StringCoerce(
				v,
				CoercionKind {
					strong,
					import_paths,
				},
				_,
			) => write!(
				f,
				"{}_{}importing_string_coerce({})",
				if *strong { "strong" } else { "weak" },
				if *import_paths { "" } else { "non_" },
				v.type_of()
			),
			VMRequest::Builtin(name) => write!(f, "builtin({name})"),
			VMRequest::Call(v) => write!(f, "call({v})"),
			VMRequest::CallWith { callable, .. } => write!(f, "call_with({callable})"),
			VMRequest::CallAt { callable, .. } => write!(f, "call_at({callable})"),
			VMRequest::EnterLambda { lambda, .. } => {
				write!(f, "enter_lambda({:p})", *lambda)
			}
			VMRequest::EmitWarning(_) => write!(f, "emit_warning"),
			VMRequest::EmitWarningKind(_) => write!(f, "emit_warning_kind"),
			VMRequest::ImportCacheLookup(p) => {
				write!(f, "import_cache_lookup({})", p.to_string_lossy())
			}
			VMRequest::ImportCachePut(p, _) => {
				write!(f, "import_cache_put({})", p.to_string_lossy())
			}
			VMRequest::PathImport(p) => write!(f, "path_import({})", p.to_string_lossy()),
			VMRequest::OpenFile(p) => {
				write!(f, "open_file({})", p.to_string_lossy())
			}
			VMRequest::SourceDisplayPath(p) => {
				write!(f, "source_display_path({})", p.display())
			}
			VMRequest::ResolveImportPath { path: p, .. } => {
				write!(f, "resolve_import_path({})", p.to_string_lossy())
			}
			VMRequest::RealisePath(p) => write!(f, "realise_path({p})"),
			VMRequest::EnsureContextPath(p) => write!(f, "ensure_context_path({})", p.display()),
			VMRequest::ImportDerivation(p) => {
				write!(f, "import_derivation({})", p.to_string_lossy())
			}
			VMRequest::ReadFile(p) => write!(f, "read_file({})", p.to_string_lossy()),
			VMRequest::PathExists(p) => write!(f, "path_exists({})", p.to_string_lossy()),
			VMRequest::ReadDir(p) => write!(f, "read_dir({})", p.to_string_lossy()),
			VMRequest::Span => write!(f, "span"),
			VMRequest::BuiltinContext(_) => write!(f, "builtin_context"),
			VMRequest::ForceInContext(v, ..) => write!(f, "force_in_context({})", v.type_of()),
			VMRequest::BuiltinContextPrinted(_) => write!(f, "builtin_context_printed"),
			VMRequest::BuiltinContextRepeated(..) => write!(f, "builtin_context_repeated"),
			VMRequest::RecursionBudget => write!(f, "recursion_budget"),
			VMRequest::AddCallDepth => write!(f, "add_call_depth"),
			VMRequest::TracePath(_) => write!(f, "trace_path"),
			VMRequest::ErrorContext(_, _) => write!(f, "error_context"),
			VMRequest::TryForce(v) => write!(f, "try_force({})", v.type_of()),
			VMRequest::ReadFileType(p) => write!(f, "read_file_type({})", p.to_string_lossy()),
			VMRequest::GetEnv(p) => write!(f, "get_env({})", p.to_string_lossy()),
			VMRequest::Position(_) => write!(f, "position"),
			VMRequest::DocComment(..) => write!(f, "doc_comment"),
			VMRequest::GetSpanPos(span) => write!(f, "get_span_pos({:?})", span),
			VMRequest::FindFile(_, path) => write!(f, "find_file({path})"),
			VMRequest::Print(v, _) => write!(f, "print({})", v.type_of()),
		}
	}
}

/// Responses returned to generators *from* the VM.
pub enum VMResponse {
	/// Empty message. Passed to the generator as the first message,
	/// or when return values were optional.
	Empty,

	/// Value produced by the VM and returned to the generator.
	Value(Value),

	/// Path produced by the VM in response to some IO operation.
	Path(PathBuf),

	/// VM response with the contents of a directory.
	Directory(Vec<(bytes::Bytes, FileType)>),

	/// VM response with a span to use at the current point.
	Span(Span),

	/// Reader produced by the VM in response to some IO operation.
	Reader(Box<dyn std::io::Read>),

	FileType(FileType),

	/// environment variable
	Env(OsString),

	GetSpanPos(Value),
}

impl Display for VMResponse {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			VMResponse::Empty => write!(f, "empty"),
			VMResponse::Value(v) => write!(f, "value({v})"),
			VMResponse::Path(p) => write!(f, "path({})", p.to_string_lossy()),
			VMResponse::Directory(d) => write!(f, "dir(len = {})", d.len()),
			VMResponse::Span(_) => write!(f, "span"),
			VMResponse::Reader(_) => write!(f, "reader"),
			VMResponse::FileType(t) => write!(f, "file_type({t})"),
			VMResponse::Env(t) => write!(f, "env({})", t.to_string_lossy()),
			VMResponse::GetSpanPos(pos) => write!(f, "get_span_pos({:?})", pos),
		}
	}
}

pub(crate) type Generator =
	Gen<VMRequest, VMResponse, Pin<Box<dyn Future<Output = Result<Value, ErrorKind>>>>>;

/// Helper function to provide type annotations which are otherwise difficult to
/// infer.
pub fn pin_generator(
	f: impl Future<Output = Result<Value, ErrorKind>> + 'static,
) -> Pin<Box<dyn Future<Output = Result<Value, ErrorKind>>>> {
	Box::pin(f)
}

/// Counts a `deep_force` generator while it exists, so that a recursion
/// budget request only scans the frame stack when one may be on it.
struct DeepForceGuard(Rc<std::cell::Cell<usize>>);

impl DeepForceGuard {
	fn new(count: &Rc<std::cell::Cell<usize>>) -> Self {
		count.set(count.get() + 1);
		Self(count.clone())
	}
}

impl Drop for DeepForceGuard {
	fn drop(&mut self) {
		self.0.set(self.0.get() - 1);
	}
}

impl<IO> VM<'_, IO>
where
	IO: AsRef<dyn EvalIO> + 'static,
{
	/// Helper function to re-enqueue the current generator while it
	/// is awaiting a value.
	fn reenqueue_generator(&mut self, name: &'static str, span: Span, generator: Generator) {
		self.reenqueue_generator_in(name, span, generator, GeneratorState::AwaitingValue);
	}

	/// [`reenqueue_generator`](Self::reenqueue_generator) in the given
	/// awaiting state.
	fn reenqueue_generator_in(
		&mut self,
		name: &'static str,
		span: Span,
		generator: Generator,
		state: GeneratorState,
	) {
		self.frames.push(Frame::Generator {
			name,
			generator,
			span,
			state,
			depth: self.call_depth,
			// The generator was running, so the running trace is its own; once it
			// is back on the frame stack, `traces` no longer reads it.
			trace: std::mem::take(&mut self.current.1),
		});
	}

	/// Set the running builtin's context frames, or clear them with none.
	/// Outside a builtin they replace the running trace.
	fn set_builtin_context(&mut self, traces: Vec<crate::errors::Trace>) {
		if let FrameTrace::Builtin { contexts, .. } = &mut self.current.1 {
			*contexts = (!traces.is_empty()).then(|| Box::new(BuiltinContexts::Traces(traces)));
		} else {
			self.current.1 = FrameTrace::Dynamic(Rc::new(std::cell::RefCell::new(traces)));
		}
	}

	/// Helper function to enqueue a new generator.
	pub(super) fn enqueue_generator<F, G>(&mut self, name: &'static str, span: Span, r#gen: G)
	where
		F: Future<Output = Result<Value, ErrorKind>> + 'static,
		G: FnOnce(GenCo) -> F,
	{
		self.frames.push(Frame::Generator {
			name,
			span,
			state: GeneratorState::Running,
			generator: Gen::new(|co| pin_generator(r#gen(co))),
			depth: self.call_depth,
			trace: FrameTrace::None,
		});
	}

	/// Run a generator frame until it yields to the outer control loop, or runs
	/// to completion.
	///
	/// The return value indicates whether the generator has completed (true),
	/// or was suspended (false).
	pub(crate) fn run_generator(
		&mut self,
		name: &'static str,
		span: Span,
		frame_id: usize,
		state: GeneratorState,
		mut generator: Generator,
		initial_message: Option<VMResponse>,
	) -> EvalResult<bool> {
		// A tryEval suppresses capture only while its argument is active.
		if matches!(
			state,
			GeneratorState::AwaitingValue | GeneratorState::AwaitingValueInContext
		) && self.try_eval_frames.last() == Some(&frame_id)
		{
			self.try_eval_frames.pop();
		}
		// Determine what to send to the generator based on its state.
		let mut message = match (initial_message, state) {
			(Some(msg), _) => msg,
			(_, GeneratorState::Running) => VMResponse::Empty,

			// If control returned here, and the generator is
			// awaiting a value, send it the top of the stack.
			(_, GeneratorState::AwaitingValue) => VMResponse::Value(self.stack_pop()),
			(_, GeneratorState::AwaitingValueInContext) => {
				let value = self.stack_pop();
				if !value.is_catchable() {
					self.set_builtin_context(Vec::new());
				}
				VMResponse::Value(value)
			}
		};

		loop {
			match generator.resume_with(message) {
				// If the generator yields, it contains an instruction
				// for what the VM should do.
				genawaiter::GeneratorState::Yielded(request) => {
					self.observer.observe_generator_request(name, &request);

					match request {
						VMRequest::StackPush(value) => {
							self.stack.push(value);
							message = VMResponse::Empty;
						}

						VMRequest::StackPop => {
							message = VMResponse::Value(self.stack_pop());
						}

						// Generator has requested a force, which means that
						// this function prepares the frame stack and yields
						// back to the outer VM loop.
						VMRequest::TracePath(value) => {
							if let FrameTrace::Builtin { path, .. } = &mut self.current.1 {
								*path = Some(value);
							}
							message = VMResponse::Empty;
						}
						VMRequest::RecursionBudget => {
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
							message = VMResponse::Value(Value::Integer(
								self.max_call_depth
									.saturating_sub(self.call_depth + outer_depth + 1)
									as i64,
							));
						}
						// The generator's frame records the depth when it is
						// re-enqueued, so the count lasts until it returns.
						VMRequest::AddCallDepth => {
							self.call_depth += 1;
							message = VMResponse::Empty;
						}
						VMRequest::BuiltinContext(traces) => {
							self.set_builtin_context(traces);
							message = VMResponse::Empty;
						}
						VMRequest::ForceInContext(value, position, hint) => {
							if let FrameTrace::Builtin { contexts, .. } = &mut self.current.1 {
								*contexts = Some(Box::new(BuiltinContexts::Static(position, hint)));
							} else {
								self.set_builtin_context(vec![crate::errors::Trace::new(
									position, hint,
								)]);
							}
							self.reenqueue_generator_in(
								name,
								span,
								generator,
								GeneratorState::AwaitingValueInContext,
							);
							self.enqueue_force_value(span, value);
							return Ok(false);
						}
						VMRequest::BuiltinContextPrinted(values) => {
							if let FrameTrace::Builtin { contexts, .. } = &mut self.current.1 {
								*contexts = (!values.is_empty())
									.then(|| Box::new(BuiltinContexts::Printed(values)));
							} else {
								let traces = values
									.iter()
									.map(|(prefix, value)| self.printed_context(prefix, value))
									.collect();
								self.current.1 = FrameTrace::Dynamic(std::rc::Rc::new(
									std::cell::RefCell::new(traces),
								));
							}
							message = VMResponse::Empty;
						}
						VMRequest::BuiltinContextRepeated(hint, count) => {
							if let FrameTrace::Builtin { contexts, .. } = &mut self.current.1 {
								*contexts = (count > 0)
									.then(|| Box::new(BuiltinContexts::Repeated(hint, count)));
							} else {
								self.set_builtin_context(vec![
									crate::errors::Trace::new(None, hint);
									count
								]);
							}
							message = VMResponse::Empty;
						}
						VMRequest::ErrorContext(context, value) => {
							self.current.1 = FrameTrace::None;
							self.reenqueue_generator(name, span, generator);
							self.frames.push(Frame::ErrorContext {
								context,
								span,
								depth: self.call_depth,
								stack_base: self.stack.len(),
							});
							self.enqueue_force_value(span, value);
							return Ok(false);
						}

						VMRequest::ForceValue(value) => {
							self.reenqueue_generator(name, span, generator);
							self.enqueue_force_value(span, value);
							return Ok(false);
						}

						// Generator has requested a deep-force.
						VMRequest::DeepForceValue(value) => {
							self.reenqueue_generator(name, span, generator);
							let path = Rc::new(std::cell::RefCell::new(vec![]));
							let live = DeepForceGuard::new(&self.deep_forces);
							self.enqueue_generator("deep_force", span, {
								let path = path.clone();
								|co| async move {
									let _live = live;
									value.deep_force(co, span, path).await
								}
							});
							if let Some(Frame::Generator { trace, .. }) = self.frames.last_mut() {
								*trace = FrameTrace::Dynamic(path);
							}
							return Ok(false);
						}

						// Generator has requested a value from the with-stack.
						// Logic is similar to `ForceValue`, except with the
						// value being taken from that stack.
						VMRequest::WithValue(idx) => {
							self.reenqueue_generator(name, span, generator);

							let value = self.stack[self.with_stack[idx]].clone();
							self.enqueue_force_value(span, value);

							return Ok(false);
						}

						// Generator has requested a value from the *captured*
						// with-stack. Logic is same as above, except for the
						// value being from that stack.
						VMRequest::CapturedWithValue(idx) => {
							self.reenqueue_generator(name, span, generator);

							let bytecode_frame = self.last_bytecode_frame().expect(
								"noxi bug: generator requested captured with-value, but there is no bytecode frame",
							);

							let value = bytecode_frame
								.upvalues
								.get_from_with_stack(idx)
								.expect("noxi bug: upvalue not found on stack");
							self.enqueue_force_value(span, value);

							return Ok(false);
						}

						VMRequest::NixEquality(values, ptr_eq) => {
							let values = *values;
							if let Some(equal) = native::equal(&values.0, &values.1, ptr_eq) {
								message = VMResponse::Value(Value::Bool(equal));
								continue;
							}
							self.reenqueue_generator(name, span, generator);
							self.enqueue_generator("nix_eq", span, |co| {
								values.0.nix_eq_owned_genco(values.1, co, ptr_eq, span)
							});
							return Ok(false);
						}

						VMRequest::StringCoerce(val, kind, context) => {
							if let Some(value) = native::coerce(&val, kind) {
								message = VMResponse::Value(value);
								continue;
							}
							self.reenqueue_generator(name, span, generator);
							self.enqueue_generator("coerce_to_string", span, |co| {
								val.coerce_to_string(co, kind, span)
							});
							if let Some(context) = context
								&& let Some(Frame::Generator { trace, .. }) = self.frames.last_mut()
							{
								*trace = FrameTrace::Context(context);
							}
							return Ok(false);
						}

						VMRequest::Call(callable) => {
							self.reenqueue_generator(name, span, generator);
							self.call_value(span, None, callable)?;
							return Ok(false);
						}

						VMRequest::CallWith { callable, argument } => {
							self.stack.push(argument);
							self.reenqueue_generator(name, span, generator);
							self.call_value(span, None, callable)?;
							return Ok(false);
						}

						VMRequest::CallAt {
							callable,
							argument,
							call_site,
						} => {
							if let Some(argument) = argument {
								self.stack.push(argument);
							}
							self.reenqueue_generator(name, span, generator);
							self.pending_call_site = call_site;
							self.call_value(call_site.unwrap_or(span), None, callable)?;
							return Ok(false);
						}

						VMRequest::EnterLambda {
							lambda,
							upvalues,
							span,
						} => {
							self.reenqueue_generator(name, span, generator);

							self.frames.push(Frame::BytecodeFrame {
								span,
								bytecode_frame: BytecodeFrame {
									trace: FrameTrace::None,
									lambda,
									upvalues,
									ip: CodeIdx(0),
									stack_offset: self.stack.len(),
									depth: self.call_depth,
								},
							});

							return Ok(false);
						}

						VMRequest::EmitWarning(warning) => {
							self.push_warning(warning);
							message = VMResponse::Empty;
						}

						VMRequest::EmitWarningKind(kind) => {
							self.emit_warning(kind);
							message = VMResponse::Empty;
						}

						VMRequest::Builtin(name) => {
							let attrs = self.globals["builtins"]
								.to_attrs()
								.expect("builtins is an attribute set");
							message = VMResponse::Value(
								attrs
									.select_required(name.as_bytes())
									.with_span(span, self)?
									.clone(),
							);
						}

						VMRequest::ImportCacheLookup(path) => {
							if let Some(cached) = self.import_cache.get(&path) {
								message = VMResponse::Value(cached.clone());
							} else {
								message = VMResponse::Empty;
							}
						}

						VMRequest::ImportCachePut(path, value) => {
							self.import_cache.insert(path, value);
							message = VMResponse::Empty;
						}

						VMRequest::PathImport(path) => {
							let imported = if let Some(p) = self.path_import_cache.get(&path) {
								p.to_owned()
							} else {
								let imported = self
									.io_handle
									.as_ref()
									.import_path(&path)
									.map_err(|e| ErrorKind::IO {
										path: Some(path.to_owned()),
										error: e.into(),
									})
									.with_span(span, self)?;

								self.path_import_cache.insert(path, imported.clone());
								imported
							};

							message = VMResponse::Path(imported);
						}

						VMRequest::OpenFile(path) => {
							let reader = self
								.io_handle
								.as_ref()
								.open(&path)
								.map_err(|e| ErrorKind::IO {
									path: Some(path),
									error: e.into(),
								})
								.with_span(span, self)?;

							message = VMResponse::Reader(reader)
						}

						VMRequest::SourceDisplayPath(path) => {
							message = VMResponse::Path(
								self.io_handle.as_ref().source_display_path(&path),
							);
						}
						VMRequest::ResolveImportPath { path, memoize } => {
							let cached = memoize
								.then(|| self.import_resolution_cache.get(&path))
								.flatten();
							let resolved = if let Some(cached) = cached {
								cached.clone()
							} else {
								let resolved = self
									.io_handle
									.as_ref()
									.resolve_import_path(&path)
									.map_err(|e| ErrorKind::IO {
										path: Some(path.clone()),
										error: e.into(),
									})
									.with_span(span, self)?;
								if memoize {
									self.import_resolution_cache.insert(path, resolved.clone());
								}
								resolved
							};
							message = VMResponse::Path(resolved);
						}

						VMRequest::RealisePath(path) => {
							let realised = self.io_handle.as_ref().realise_path(&path);
							if let Err(error) = &realised
								&& let Some(ifd) = error.get_ref().and_then(|error| {
									error.downcast_ref::<crate::DeferredIfdError>()
								}) {
								let value =
									CatchableErrorKind::ImportFromDerivationDisabled(ifd.0.clone())
										.into();
								message =
									VMResponse::Value(self.trace_catchable(value, None, None));
								continue;
							}
							let realised = realised
								// CppNix's `realisePath` names the path whose context failed.
								.map_err(|e| ErrorKind::WithContext {
									context: format!(
										"while realising the context of path '{}'",
										path.to_str_lossy()
									),
									span: None,
									underlying: Box::new(ErrorKind::NoxiError(
										std::sync::Arc::new(e),
									)),
								})
								.with_span(span, self)?;
							message = VMResponse::Path(realised);
						}

						VMRequest::EnsureContextPath(path) => {
							self.io_handle
								.as_ref()
								.ensure_context_path(&path)
								.map_err(|error| ErrorKind::IO {
									path: Some(path),
									error: error.into(),
								})
								.with_span(span, self)?;
							message = VMResponse::Empty;
						}

						VMRequest::ImportDerivation(path) => {
							let attrs = self
								.io_handle
								.as_ref()
								.import_derivation(&path)
								.map_err(|e| ErrorKind::IO {
									path: Some(path),
									error: e.into(),
								})
								.with_span(span, self)?;
							message = VMResponse::Value(attrs.unwrap_or(Value::Null));
						}

						VMRequest::ReadFile(path) => {
							let string = self
								.io_handle
								.as_ref()
								.read_file(&path)
								.map_err(|e| ErrorKind::IO {
									path: Some(path),
									error: e.into(),
								})
								.with_span(span, self)?;
							message = VMResponse::Value(Value::String(string));
						}

						VMRequest::PathExists(path) => {
							let exists = self
								.io_handle
								.as_ref()
								.path_exists(&path)
								.map_err(|e| ErrorKind::IO {
									path: Some(path),
									error: e.into(),
								})
								.map(Value::Bool)
								.with_span(span, self)?;

							message = VMResponse::Value(exists);
						}

						VMRequest::ReadDir(path) => {
							let mut error_path = path.clone();
							for _ in 0..40 {
								let Ok(target) = self.io_handle.as_ref().read_link(&error_path)
								else {
									break;
								};
								error_path = if target.is_absolute() {
									target
								} else {
									error_path
										.parent()
										.unwrap_or(std::path::Path::new("/"))
										.join(target)
								};
								error_path = crate::canon_path(error_path);
							}
							let dir = self
								.io_handle
								.as_ref()
								.read_dir(&path)
								.map_err(|e| ErrorKind::IO {
									path: Some(error_path),
									error: e.into(),
								})
								.with_span(span, self)?;
							message = VMResponse::Directory(dir);
						}

						VMRequest::FindFile(entries, path) => {
							let found = self
								.nix_search_path
								.with_entries(entries)
								.resolve(&self.io_handle, &path);
							let found = crate::nix_search_path::lookup_value(found)
								.with_span(span, self)?;
							message = VMResponse::Value(found);
						}

						VMRequest::Span => {
							message = VMResponse::Span(self.reasonable_span);
						}

						VMRequest::TryForce(value) => {
							self.try_eval_frames.push(frame_id);
							self.reenqueue_generator(name, span, generator);

							debug_assert!(
								self.frames.len() == frame_id + 1,
								"generator should be reenqueued with the same frame ID"
							);

							self.enqueue_generator("force", span, |co| {
								value.force_owned_genco(co, span)
							});
							return Ok(false);
						}

						VMRequest::ReadFileType(path) => {
							let file_type = self
								.io_handle
								.as_ref()
								.file_type(&path)
								.map_err(|e| ErrorKind::IO {
									path: Some(path),
									error: e.into(),
								})
								.with_span(span, self)?;

							message = VMResponse::FileType(file_type);
						}
						VMRequest::GetEnv(key) => {
							let env = self.io_handle.as_ref().get_env(&key).unwrap_or_default();

							message = VMResponse::Env(env);
						}

						VMRequest::Position(span) => {
							let position = crate::diagnostics::position(&self.source, span)
								.map(|pos| pos.to_string())
								.unwrap_or_else(|| "«none»:0".into());
							message = VMResponse::Value(position.into());
						}
						VMRequest::DocComment(span, lambda) => {
							let span = self.source.original_span(span);
							let file = self.source.get_file(span);
							// `getDocCommentForPos` reads attribute comments
							// only from files; a lambda keeps its own.
							let unread = self.source.is_hidden(span)
								|| crate::diagnostics::is_internal_file(file.name())
								|| (!lambda
									&& matches!(
										file.name(),
										"«string»" | "«stdin»" | "<stdin>" | "[code]"
									));
							let offset = (span.low() - file.span.low()) as usize;
							let doc = (!unread)
								.then(|| crate::doc_comment::find(file.source(), offset, lambda))
								.flatten();
							message = VMResponse::Value(doc.map_or(Value::Null, Value::from));
						}
						VMRequest::GetSpanPos(span) => {
							let span = self.source.original_span(span);
							let file = self.source.get_file(span);
							if matches!(file.name(), "«string»" | "«stdin»" | "<stdin>" | "[code]")
							{
								message = VMResponse::GetSpanPos(Value::Null);
								continue;
							}
							// CppNix columns count bytes, not characters.
							let line = file.find_line(span.low());
							let column = span.low() - file.line_span(line).low();
							let abs_path = std::fs::canonicalize(file.name())
								// canonicalize might return an error if
								// span points to an attrset generated by builtins.derivation
								.unwrap_or(PathBuf::from(file.name()))
								.to_string_lossy()
								.to_string();

							let v = NixAttrs::from_iter([
								("line", Value::Integer((line + 1) as i64)),
								("column", Value::Integer((column + 1) as i64)),
								("file", Value::String(NixString::from(abs_path))),
							]);
							message = VMResponse::GetSpanPos(Value::Attrs(v));
						}

						VMRequest::Print(value, options) => {
							let printed = ValuePrinter::print(&self.source, options, &value);
							message = VMResponse::Value(NixString::from(printed).into());
						}
					}
				}

				// Generator has completed, and its result value should
				// be left on the stack.
				genawaiter::GeneratorState::Complete(result) => {
					let value = result.with_span(span, self)?;
					let value = self.trace_catchable(value, None, None);
					self.stack.push(value);
					return Ok(true);
				}
			}
		}
	}
}

pub type GenCo = Co<VMRequest, VMResponse>;

// -- Implementation of concrete generator use-cases.

/// Request that the VM place the given value on its stack.
pub async fn request_stack_push(co: &GenCo, val: Value) {
	match co.yield_(VMRequest::StackPush(val)).await {
		VMResponse::Empty => {}
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// Request that the VM pop a value from the stack and return it to the
/// generator.
pub async fn request_stack_pop(co: &GenCo) -> Value {
	match co.yield_(VMRequest::StackPop).await {
		VMResponse::Value(value) => value,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// The doc comment of the lambda that starts at `span`, or with `lambda`
/// false, of the attribute whose path starts there, as `:doc` shows it.
pub async fn request_doc_comment(co: &GenCo, span: Span, lambda: bool) -> Option<NixString> {
	match co.yield_(VMRequest::DocComment(span, lambda)).await {
		VMResponse::Value(Value::String(doc)) => Some(doc),
		VMResponse::Value(_) => None,
		_ => unreachable!("doc comment response"),
	}
}

/// Resolve a span through source-fragment mappings for diagnostic hints.
pub async fn request_position(co: &GenCo, span: Span) -> NixString {
	match co.yield_(VMRequest::Position(span)).await {
		VMResponse::Value(Value::String(position)) => position,
		_ => unreachable!("position response"),
	}
}

/// Set the current builtin's runtime contexts before forcing attributes.
/// The frames apply to both catchable and uncatchable evaluation errors.
pub async fn request_builtin_context(co: &GenCo, traces: Vec<crate::errors::Trace>) {
	match co.yield_(VMRequest::BuiltinContext(traces)).await {
		VMResponse::Empty => {}
		_ => unreachable!("builtin context response"),
	}
}

/// Force a builtin argument under one context frame, as
/// [`request_builtin_context`] with that frame, then [`request_force`], then
/// [`request_builtin_context`] with none would when the value is not
/// catchable. A catchable value is returned with the frame still set, for the
/// caller to return.
///
/// Forcing an evaluated value cannot fail, so it skips the frame, and a thunk
/// is forced with the frame set and cleared in one round trip.
pub async fn force_argument_in_context(
	co: &GenCo,
	value: Value,
	position: Option<Span>,
	hint: &'static str,
) -> Value {
	match ready_argument(value) {
		Ok(value) => value,
		Err(thunk @ Value::Thunk(_)) => {
			match co
				.yield_(VMRequest::ForceInContext(thunk, position, hint))
				.await
			{
				VMResponse::Value(value) => value,
				msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
			}
		}
		Err(catchable) => {
			request_builtin_context(co, vec![crate::errors::Trace::new(position, hint)]).await;
			catchable
		}
	}
}

/// Set the current builtin's runtime contexts: each a prefix and a value
/// printed as CppNix's `ValuePrinter` does when a trace needs it.
pub async fn request_builtin_context_printed(co: &GenCo, values: Vec<(&'static str, Value)>) {
	match co.yield_(VMRequest::BuiltinContextPrinted(values)).await {
		VMResponse::Empty => {}
		_ => unreachable!("builtin context response"),
	}
}

/// Set the current builtin's runtime contexts to `count` copies of one frame
/// without a position, built only when a trace needs them.
pub async fn request_builtin_context_repeated(co: &GenCo, hint: &'static str, count: usize) {
	match co
		.yield_(VMRequest::BuiltinContextRepeated(hint, count))
		.await
	{
		VMResponse::Empty => {}
		_ => unreachable!("builtin context response"),
	}
}

/// Evaluate with a context that is coerced only when evaluation fails.
pub async fn request_error_context(co: &GenCo, context: Value, value: Value) -> Value {
	match co.yield_(VMRequest::ErrorContext(context, value)).await {
		VMResponse::Value(value) => value,
		_ => unreachable!("error context response"),
	}
}

/// Force any value and return the evaluated result from the VM.
pub async fn request_force(co: &GenCo, val: Value) -> Value {
	if let Value::Thunk(thunk) = val {
		let thunk = match thunk.force_if_evaluated() {
			Ok(value) => return value,
			Err(thunk) => thunk,
		};
		match co.yield_(VMRequest::ForceValue(Value::Thunk(thunk))).await {
			VMResponse::Value(value) => value,
			msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
		}
	} else {
		val
	}
}

/// The value of an argument whose force cannot fail: one already evaluated
/// and not catchable. Otherwise the argument, with an evaluated thunk
/// replaced by its value, for an ordinary force.
#[inline]
pub fn ready_argument(value: Value) -> Result<Value, Value> {
	let value = match value {
		Value::Thunk(thunk) => match thunk.force_if_evaluated() {
			Ok(value) => value,
			Err(thunk) => return Err(Value::Thunk(thunk)),
		},
		value => value,
	};
	if value.is_catchable() {
		Err(value)
	} else {
		Ok(value)
	}
}

/// Return a builtin from the active evaluation. Store-aware builtins use this
/// to import Nix helpers with the caller's globals and import cache.
pub async fn request_builtin(co: &GenCo, name: &'static str) -> Value {
	match co.yield_(VMRequest::Builtin(name)).await {
		VMResponse::Value(value) => value,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// Force a value
pub(crate) async fn request_try_force(co: &GenCo, val: Value) -> Value {
	if let Value::Thunk(thunk) = val {
		let thunk = match thunk.force_if_evaluated() {
			Ok(value) => return value,
			Err(thunk) => thunk,
		};
		match co.yield_(VMRequest::TryForce(Value::Thunk(thunk))).await {
			VMResponse::Value(value) => value,
			msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
		}
	} else {
		val
	}
}

/// Call the given value as a callable. The argument(s) must already be prepared
/// on the stack.
pub async fn request_call(co: &GenCo, val: Value) -> Value {
	let val = request_force(co, val).await;
	match co.yield_(VMRequest::Call(val)).await {
		VMResponse::Value(value) => value,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// Helper function to call the given value with the provided list of arguments.
/// Each curried application submits its argument and function together.
pub async fn request_call_with<I>(co: &GenCo, mut callable: Value, args: I) -> Value
where
	I: IntoIterator<Item = Value>,
{
	let mut num_args = 0_usize;
	for argument in args {
		num_args += 1;
		let forced = request_force(co, callable).await;
		callable = match co
			.yield_(VMRequest::CallWith {
				callable: forced,
				argument,
			})
			.await
		{
			VMResponse::Value(value) => value,
			msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
		};
	}

	debug_assert!(num_args > 0, "call_with called with an empty list of args");

	callable
}

pub async fn request_string_coerce(
	co: &GenCo,
	val: Value,
	kind: CoercionKind,
) -> Result<NixString, CatchableErrorKind> {
	request_string_coerce_in(co, val, kind, None).await
}

/// [`request_string_coerce`] with CppNix's trace frame for a failure, such as
/// `while evaluating the first argument passed to builtins.toString`.
pub async fn request_string_coerce_in(
	co: &GenCo,
	val: Value,
	kind: CoercionKind,
	context: Option<&'static str>,
) -> Result<NixString, CatchableErrorKind> {
	match val {
		Value::String(s) => Ok(s),
		_ => match co.yield_(VMRequest::StringCoerce(val, kind, context)).await {
			VMResponse::Value(Value::Catchable(c)) => Err(*c),
			VMResponse::Value(value) => Ok(value
				.to_contextful_str()
				.expect("coerce_to_string always returns a string")),
			msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
		},
	}
}

/// Deep-force any value and return the evaluated result from the VM.
pub async fn request_deep_force(co: &GenCo, val: Value) -> Value {
	match co.yield_(VMRequest::DeepForceValue(val)).await {
		VMResponse::Value(value) => value,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// Ask the VM to compare two values for equality.
pub(crate) async fn check_equality(
	co: &GenCo,
	a: Value,
	b: Value,
	ptr_eq: PointerEquality,
) -> Result<Result<bool, CatchableErrorKind>, ErrorKind> {
	// The VM would answer these operands natively, without suspending.
	if let Some(equal) = super::native::equal(&a, &b, ptr_eq) {
		return Ok(Ok(equal));
	}
	match co
		.yield_(VMRequest::NixEquality(Box::new((a, b)), ptr_eq))
		.await
	{
		VMResponse::Value(Value::Bool(b)) => Ok(Ok(b)),
		VMResponse::Value(Value::Catchable(cek)) => Ok(Err(*cek)),
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// Emit a fully constructed runtime warning.
pub(crate) async fn emit_warning(co: &GenCo, warning: EvalWarning) {
	match co.yield_(VMRequest::EmitWarning(warning)).await {
		VMResponse::Empty => {}
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// Emit a runtime warning with the span of the current generator.
pub async fn emit_warning_kind(co: &GenCo, kind: WarningKind) {
	match co.yield_(VMRequest::EmitWarningKind(kind)).await {
		VMResponse::Empty => {}
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// Request that the VM enter the given lambda.
pub(crate) async fn request_enter_lambda(
	co: &GenCo,
	lambda: Rc<Lambda>,
	upvalues: Upvalues,
	span: Span,
) -> Value {
	let msg = VMRequest::EnterLambda {
		lambda,
		upvalues: upvalues.into(),
		span,
	};

	match co.yield_(msg).await {
		VMResponse::Value(value) => value,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// Request a lookup in the VM's import cache.
pub(crate) async fn request_import_cache_lookup(co: &GenCo, path: PathBuf) -> Option<Value> {
	match co.yield_(VMRequest::ImportCacheLookup(path)).await {
		VMResponse::Value(value) => Some(value),
		VMResponse::Empty => None,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// Request that the VM populate its input cache for the given path.
pub(crate) async fn request_import_cache_put(co: &GenCo, path: PathBuf, value: Value) {
	match co.yield_(VMRequest::ImportCachePut(path, value)).await {
		VMResponse::Empty => {}
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// Request that the VM import the given path.
pub(crate) async fn request_path_import(co: &GenCo, path: PathBuf) -> PathBuf {
	match co.yield_(VMRequest::PathImport(path)).await {
		VMResponse::Path(path) => path,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// Resolve an import through the evaluator's filesystem rather than the host.
pub(crate) async fn request_resolve_import_path(
	co: &GenCo,
	path: PathBuf,
	memoize: bool,
) -> PathBuf {
	match co
		.yield_(VMRequest::ResolveImportPath { path, memoize })
		.await
	{
		VMResponse::Path(path) => path,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// Realize a path's string context before reading its file.
pub async fn request_realise_path(
	co: &GenCo,
	path: NixString,
) -> Result<PathBuf, CatchableErrorKind> {
	match co.yield_(VMRequest::RealisePath(path)).await {
		VMResponse::Path(path) => Ok(path),
		VMResponse::Value(Value::Catchable(error)) => Err(*error),
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

pub(crate) async fn request_ensure_context_path(co: &GenCo, path: PathBuf) {
	match co.yield_(VMRequest::EnsureContextPath(path)).await {
		VMResponse::Empty => (),
		message => panic!("noxi bug: unexpected context validation response: {message}"),
	}
}

pub(crate) async fn request_import_derivation(co: &GenCo, path: PathBuf) -> Option<Value> {
	match co.yield_(VMRequest::ImportDerivation(path)).await {
		VMResponse::Value(Value::Null) => None,
		VMResponse::Value(attrs) => Some(attrs),
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

pub(crate) async fn request_read_file(co: &GenCo, path: PathBuf) -> Value {
	match co.yield_(VMRequest::ReadFile(path)).await {
		VMResponse::Value(string) => string,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// Request that the VM open a [std::io::Read] for the specified file.
pub async fn request_open_file(co: &GenCo, path: PathBuf) -> Box<dyn std::io::Read> {
	match co.yield_(VMRequest::OpenFile(path)).await {
		VMResponse::Reader(value) => value,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

pub(crate) async fn request_source_display_path(co: &GenCo, path: PathBuf) -> PathBuf {
	match co.yield_(VMRequest::SourceDisplayPath(path)).await {
		VMResponse::Path(path) => path,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

#[cfg_attr(not(feature = "impure"), allow(unused))]
pub(crate) async fn request_find_file(
	co: &GenCo,
	entries: Vec<NixSearchPathEntry>,
	path: String,
) -> Value {
	match co.yield_(VMRequest::FindFile(entries, path)).await {
		VMResponse::Value(value) => value,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

#[cfg_attr(not(feature = "impure"), allow(unused))]
pub(crate) async fn request_path_exists(co: &GenCo, path: PathBuf) -> Value {
	match co.yield_(VMRequest::PathExists(path)).await {
		VMResponse::Value(value) => value,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

#[cfg_attr(not(feature = "impure"), allow(unused))]
pub(crate) async fn request_read_dir(co: &GenCo, path: PathBuf) -> Vec<(bytes::Bytes, FileType)> {
	match co.yield_(VMRequest::ReadDir(path)).await {
		VMResponse::Directory(dir) => dir,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

pub async fn request_span(co: &GenCo) -> Span {
	match co.yield_(VMRequest::Span).await {
		VMResponse::Span(span) => span,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// Print a value as CppNix's `ValuePrinter` does.
pub async fn request_print(co: &GenCo, value: Value, options: PrintOptions) -> NixString {
	match co.yield_(VMRequest::Print(value, options)).await {
		VMResponse::Value(Value::String(s)) => s,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// The `file`, `line` and `column` of a span as `unsafeGetAttrPos` returns
/// them, or `null` for a span in an unnamed source.
pub async fn request_span_pos(co: &GenCo, span: Span) -> Value {
	match co.yield_(VMRequest::GetSpanPos(span)).await {
		VMResponse::GetSpanPos(span) => span,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

#[cfg_attr(not(feature = "impure"), allow(unused))]
pub(crate) async fn request_read_file_type(co: &GenCo, path: PathBuf) -> FileType {
	match co.yield_(VMRequest::ReadFileType(path)).await {
		VMResponse::FileType(file_type) => file_type,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

#[cfg_attr(not(feature = "impure"), allow(unused))]
pub(crate) async fn request_get_env(co: &GenCo, key: OsString) -> OsString {
	match co.yield_(VMRequest::GetEnv(key)).await {
		VMResponse::Env(env) => env,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// Call the given value as if it was an attribute set containing a functor. The
/// arguments must already be prepared on the stack when a generator frame from
/// this function is invoked.
///
pub(crate) async fn call_functor(
	co: GenCo,
	value: Value,
	functor_site: Option<Span>,
) -> Result<Value, ErrorKind> {
	let attrs = value.to_attrs()?;

	match attrs.select("__functor") {
		None => Err(ErrorKind::NotCallable(
			"set without `__functor_` attribute",
			Some(Box::new(value)),
		)),
		Some(functor) => {
			// The functor receives the set itself as its first argument; CppNix
			// applies it to both arguments at the `__functor` attribute.
			let functor = request_force(&co, functor.clone()).await;
			let primed = request_call_at(&co, functor, Some(value), functor_site).await;
			let primed = request_force(&co, primed).await;
			Ok(request_call_at(&co, primed, None, functor_site).await)
		}
	}
}

/// Call `callable` at `call_site`, with `argument` or the one already on the stack.
async fn request_call_at(
	co: &GenCo,
	callable: Value,
	argument: Option<Value>,
	call_site: Option<Span>,
) -> Value {
	match co
		.yield_(VMRequest::CallAt {
			callable,
			argument,
			call_site,
		})
		.await
	{
		VMResponse::Value(value) => value,
		msg => panic!("noxi bug: VM responded with incorrect generator message: {msg}"),
	}
}

/// Attach an iterative traversal's active path to the running builtin.
pub async fn request_trace_path(
	co: &GenCo,
	path: std::rc::Rc<std::cell::RefCell<Vec<crate::errors::Trace>>>,
) {
	co.yield_(VMRequest::TracePath(path)).await;
}

/// Remaining reference recursion budget for recursive value traversals.
pub async fn request_recursion_budget(co: &GenCo) -> usize {
	match co.yield_(VMRequest::RecursionBudget).await {
		VMResponse::Value(Value::Integer(n)) => n as usize,
		_ => unreachable!("recursion budget response"),
	}
}

/// Count one more call for the running builtin until it returns, so the
/// calls it makes from then on fail sooner with `max-call-depth exceeded`.
pub async fn request_add_call_depth(co: &GenCo) {
	match co.yield_(VMRequest::AddCallDepth).await {
		VMResponse::Empty => {}
		_ => unreachable!("add call depth response"),
	}
}
