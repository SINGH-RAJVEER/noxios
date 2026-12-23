//! The explanation of a failed evaluation.

use std::sync::Arc;

use codemap::Span;
use rustc_hash::FxHashMap;
use serde::Serialize;

use super::files::{Files, Location, Origin};
use super::origins::{self, Bound, Operand};
use super::syntax::{self, Meant, Place};
use super::{Capture, Captured};
use crate::diagnostics;
use crate::errors::{CatchableErrorKind, Error, ErrorKind};

/// Why an evaluation failed.
#[derive(Clone, Debug, Serialize)]
pub struct Failure {
	/// The message `noxi eval` prints.
	pub message: String,
	/// The evaluator's code of the error, such as `E006`.
	pub code: &'static str,
	pub suggestions: Vec<String>,
	/// Where the error was raised, in whoever's code that is.
	pub raised_at: Option<Location>,
	/// The expression in the user's files to look at first.
	pub cause: Option<Cause>,
	/// Where the values used by the expression that failed were written. If
	/// that is not in the user's files, only the values that are.
	pub operands: Vec<Operand>,
	/// The definitions in the user's files that the message is about.
	pub definitions: Vec<Location>,
	/// The dependency cycle of an infinite recursion.
	pub cycle: Option<Cycle>,
	/// How the failing expression was reached, from the first consumer to the
	/// failure, with other people's code collapsed.
	pub chain: Vec<Link>,
	/// Every step, collapsed or not.
	pub frames: Vec<Step>,
	/// What could not be determined, and why.
	pub unknown: Vec<String>,
}

/// The expression in the user's files behind a failure.
#[derive(Clone, Debug, Serialize)]
pub struct Cause {
	pub location: Location,
	/// Whether this expression itself failed. Otherwise it is the last one in
	/// the user's files before other code failed on its behalf.
	pub direct: bool,
	/// The binding the expression belongs to.
	pub binding: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum StepKind {
	/// A deferred value being computed.
	Value,
	/// A function call.
	Call,
	/// A call of a builtin.
	Builtin,
	/// A message added with `builtins.addErrorContext`.
	Context,
}

/// One step on the way to a failure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Step {
	pub kind: StepKind,
	/// The binding, function, builtin or message.
	pub name: String,
	/// Where the value or function was written.
	pub written: Option<Location>,
	/// Where it was needed or called.
	pub needed_at: Option<Location>,
	/// The part of it being computed, which the next step belongs to.
	pub waiting_for: Option<Location>,
	#[serde(skip)]
	pub(super) id: Option<usize>,
	#[serde(skip)]
	pub(super) function: Option<super::files::SpanKey>,
	#[serde(skip)]
	pub(super) call_site: Option<super::files::SpanKey>,
}

impl Step {
	/// Whose code the step runs.
	pub fn origin(&self) -> Option<Origin> {
		match self.kind {
			StepKind::Builtin => self.needed_at.as_ref(),
			_ => self.written.as_ref(),
		}
		.map(|location| location.origin)
	}
}

/// The steps of a collapsed run that are in one file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FileSteps {
	pub file: String,
	pub steps: usize,
}

/// An entry of a chain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
#[allow(clippy::large_enum_variant, reason = "a report has few entries")]
pub enum Link {
	Step(Step),
	/// Consecutive steps in code that is not the user's.
	Collapsed {
		steps: usize,
		/// The files the steps are in, most frequent first.
		files: Vec<FileSteps>,
		/// The `addErrorContext` messages among them, which name options.
		contexts: Vec<String>,
	},
	/// The last `links` entries, repeated this many more times.
	Repeated {
		links: usize,
		times: usize,
	},
}

/// A cycle of values that each need the next, the last of which needs the
/// first.
#[derive(Clone, Debug, Serialize)]
pub struct Cycle {
	/// Starts in the user's files if any of them take part.
	pub links: Vec<Link>,
	/// How the cycle was reached, from the first consumer.
	pub reached_through: Vec<Link>,
	/// Whether any of the user's files take part.
	pub in_user_files: bool,
	/// The number of steps in the cycle, collapsed ones included.
	pub steps: usize,
}

struct Explainer {
	files: Files,
	/// The code treated as the user's own.
	own: Vec<Origin>,
	names: FxHashMap<(codemap::Pos, codemap::Pos), Option<Place>>,
	running: FxHashMap<(codemap::Pos, codemap::Pos), Option<(Location, bool)>>,
}

impl Explainer {
	fn is_own(&self, origin: Option<Origin>) -> bool {
		origin.is_some_and(|origin| self.own.contains(&origin))
	}

	fn place(&mut self, span: Span) -> Option<Place> {
		let key = (span.low(), span.high());
		if let Some(place) = self.names.get(&key) {
			return place.clone();
		}
		let place = syntax::place(&self.files.source, span);
		self.names.insert(key, place.clone());
		place
	}

	/// The location of the expression a position in running code stands for,
	/// and whether that is an operator rather than a call.
	fn running(&mut self, span: Span) -> Option<(Location, bool)> {
		let key = (span.low(), span.high());
		if let Some(known) = self.running.get(&key) {
			return known.clone();
		}
		// Generated code is not worth looking up.
		let found = self.files.locate(span).and_then(|_| {
			let (span, operator) = match syntax::meant(&self.files.source, span) {
				Meant::Operation(span) => (span, true),
				Meant::Other(span) => (span, false),
			};
			Some((self.files.locate(span)?, operator))
		});
		self.running.insert(key, found.clone());
		found
	}

	/// A name for the value written at `span`.
	fn value_name(&mut self, span: Span, location: &Location) -> String {
		match self.place(span) {
			Some(Place::Binding(path)) => format!("`{}`", binding_name(&path)),
			Some(Place::Argument(function)) => format!("an argument of `{function}`"),
			Some(Place::Element) => format!("the list element `{}`", location.expression),
			Some(Place::File) => "the value of the file".into(),
			Some(Place::Expression) | None => format!("`{}`", location.expression),
		}
	}

	/// The steps of a recorded frame stack, outermost first.
	fn steps(&mut self, capture: &Capture) -> Vec<Step> {
		let mut steps: Vec<Step> = vec![];
		// Where the code that is running now is waiting.
		let mut waiting: Option<Location> = None;
		for (_, frame) in &capture.frames {
			match frame {
				Captured::At(span) => {
					let Some((location, _)) = self.running(*span) else {
						continue;
					};
					waiting = Some(location.clone());
					if let Some(step) = steps
						.iter_mut()
						.rev()
						.find(|step| step.kind != StepKind::Context)
					{
						// Only code of the step itself, not that of a hidden
						// frame above it.
						let same = step.kind != StepKind::Builtin
							&& step.written.as_ref().is_some_and(|written| {
								self.files.source.get_file(written.span.0).span.low()
									== self.files.source.get_file(location.span.0).span.low()
							});
						if same {
							step.waiting_for = Some(location);
						}
					}
				}
				Captured::Force {
					written,
					forced_at,
					deferred,
					id,
				} => {
					if !deferred {
						continue;
					}
					let Some(location) = self.files.locate(*written) else {
						continue;
					};
					let needed_at = forced_at
						.and_then(|span| self.running(span))
						.map(|(location, _)| location)
						.or_else(|| waiting.clone());
					// A deferred part of the expression the last step computes
					// only says what that step waits for.
					let part = (id.is_none() || *id != capture.repeated)
						&& self.place(*written) == Some(Place::Expression);
					if part
						&& let Some(step) = steps.last_mut()
						&& step.kind != StepKind::Builtin
						&& step.written.as_ref().is_some_and(|whole| {
							self.files
								.source
								.get_file(whole.span.0)
								.span
								.contains(location.span.0)
						})
						&& needed_at.as_ref().is_none_or(|needed| *needed == location)
					{
						waiting = Some(location.clone());
						step.waiting_for = Some(location);
						continue;
					}
					let name = self.value_name(*written, &location);
					steps.push(Step {
						kind: StepKind::Value,
						name,
						written: Some(location),
						needed_at,
						waiting_for: None,
						id: *id,
						function: None,
						call_site: None,
					});
				}
				Captured::Call {
					name,
					function,
					call_site,
				} => {
					let Some(written) = function.and_then(|span| self.files.locate(span)) else {
						continue;
					};
					steps.push(Step {
						kind: StepKind::Call,
						name: name
							.as_ref()
							.map_or("an anonymous function".into(), |name| format!("`{name}`")),
						written: Some(written),
						needed_at: call_site
							.and_then(|span| self.running(span))
							.map(|(location, _)| location),
						waiting_for: None,
						id: None,
						function: function.map(super::files::SpanKey),
						call_site: call_site.map(super::files::SpanKey),
					});
				}
				Captured::Builtin { name, call_site } => {
					// Operators run as builtins too, but are not calls.
					let Some((needed_at, false)) = call_site.and_then(|span| self.running(span))
					else {
						continue;
					};
					steps.push(Step {
						kind: StepKind::Builtin,
						name: format!("`builtins.{name}`"),
						written: None,
						needed_at: Some(needed_at),
						waiting_for: None,
						id: None,
						function: None,
						call_site: call_site.map(super::files::SpanKey),
					});
				}
				Captured::Context { text } => {
					let Some(text) = text else { continue };
					steps.push(Step {
						kind: StepKind::Context,
						name: text.clone(),
						written: None,
						needed_at: None,
						waiting_for: None,
						id: None,
						function: None,
						call_site: None,
					});
				}
			}
		}
		steps
	}

	/// `steps` with consecutive ones outside the user's code collapsed, and
	/// repetitions folded.
	fn links(&self, steps: &[Step]) -> Vec<Link> {
		let mut links: Vec<Link> = vec![];
		for step in steps {
			if self.is_own(step.origin()) {
				links.push(Link::Step(step.clone()));
				continue;
			}
			if !matches!(links.last(), Some(Link::Collapsed { .. })) {
				links.push(Link::Collapsed {
					steps: 0,
					files: vec![],
					contexts: vec![],
				});
			}
			let Some(Link::Collapsed {
				steps,
				files,
				contexts,
			}) = links.last_mut()
			else {
				unreachable!("a collapsed link was just added")
			};
			if step.kind == StepKind::Context {
				if !contexts.contains(&step.name) {
					contexts.push(step.name.clone());
				}
				continue;
			}
			*steps += 1;
			let file = match step.kind {
				StepKind::Builtin => step.needed_at.as_ref(),
				_ => step.written.as_ref(),
			}
			.map(|location| location.file.clone());
			if let Some(file) = file {
				match files.iter_mut().find(|known| known.file == file) {
					Some(known) => known.steps += 1,
					None => files.push(FileSteps { file, steps: 1 }),
				}
			}
		}
		for link in &mut links {
			if let Link::Collapsed { files, .. } = link {
				files.sort_by(|a, b| b.steps.cmp(&a.steps).then_with(|| a.file.cmp(&b.file)));
			}
		}
		fold_repetitions(links)
	}
}

/// The longest repeating group of links that is folded.
const LONGEST_REPETITION: usize = 12;

/// Fold consecutive repetitions of up to [`LONGEST_REPETITION`] links, which
/// a recursion that only ends at the call depth limit produces by thousands.
fn fold_repetitions(links: Vec<Link>) -> Vec<Link> {
	let mut out: Vec<Link> = vec![];
	let mut at = 0;
	while at < links.len() {
		let repetition = (1..=LONGEST_REPETITION).find_map(|length| {
			let group = links.get(at..at + length)?;
			let times = links[at + length..]
				.chunks_exact(length)
				.take_while(|next| *next == group)
				.count();
			// A single repetition is shorter written out.
			(times * length > length.max(2)).then_some((length, times))
		});
		match repetition {
			Some((length, times)) => {
				out.extend_from_slice(&links[at..at + length]);
				out.push(Link::Repeated {
					links: length,
					times,
				});
				at += length * (times + 1);
			}
			None => {
				out.push(links[at].clone());
				at += 1;
			}
		}
	}
	out
}

/// A binding path as it would be written, quoting names that need it.
pub(super) fn binding_name(path: &[String]) -> String {
	let names: Vec<String> = path
		.iter()
		.map(|name| {
			let plain = name.starts_with("${")
				|| name
					.chars()
					.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '\''));
			if plain && !name.is_empty() {
				name.clone()
			} else {
				format!("\"{name}\"")
			}
		})
		.collect();
	names.join(".")
}

/// The texts between each `open` and the `'` after it.
fn quoted<'a>(text: &'a str, open: &'a str) -> impl Iterator<Item = &'a str> {
	text.match_indices(open).filter_map(move |(at, _)| {
		let rest = &text[at + open.len()..];
		rest.find('\'').map(|end| &rest[..end])
	})
}

/// The definitions the module system's message is about. Its messages name
/// the option and the files defining it, but no position in them.
/// The definitions in the user's files that the message is about, found by
/// the option's name, and the user's files the message names.
fn named_definitions(
	explainer: &Explainer,
	message: &str,
	steps: &[Step],
) -> (Vec<Location>, Vec<String>) {
	let contexts = || {
		steps
			.iter()
			.rev()
			.filter(|step| step.kind == StepKind::Context)
			.map(|step| step.name.as_str())
	};
	let in_message = quoted(message, "option `").next();
	let option = in_message.or_else(|| {
		// Only for an error the module system raises about definitions.
		message
			.contains("Definition values")
			.then(|| contexts().find_map(|text| quoted(text, "the option `").next()))
			.flatten()
	});
	let Some(option) = option else {
		return (vec![], vec![]);
	};
	let option = syntax::option_path(option);
	// A module without `_file` is `<unknown-file>`, which names no file.
	let known = |name: &&str| !name.starts_with('<');
	let mut named: Vec<&str> = quoted(message, "In `").filter(known).collect();
	if named.is_empty() {
		named = contexts()
			.flat_map(|text| quoted(text, "definitions from `"))
			.filter(known)
			.take(1)
			.collect();
	}
	let mut found = vec![];
	let mut own = vec![];
	for file in &explainer.files.loaded {
		if !explainer.is_own(Some(explainer.files.origin(file.name()))) {
			continue;
		}
		let shown = explainer.files.source.display_name(file);
		let is_named = named
			.iter()
			.any(|name| *name == file.name() || *name == shown.as_ref());
		if is_named && !own.contains(&shown.to_string()) {
			own.push(shown.to_string());
		}
		if !named.is_empty() && !is_named {
			continue;
		}
		for range in syntax::definitions(file.source(), &option) {
			let span = file.span.subspan(range.start.into(), range.end.into());
			found.extend(explainer.files.locate(span));
		}
	}
	(found, own)
}

/// Whether the error is about the values the failing expression used.
fn concerns_operands(kind: &ErrorKind) -> bool {
	matches!(kind, ErrorKind::EvalError(message) if message.starts_with("cannot add "))
		|| matches!(
			kind,
			ErrorKind::TypeError { .. }
			| ErrorKind::NotCoercibleToString { .. }
			| ErrorKind::NotCallable(..)
			| ErrorKind::Incomparable { .. }
			| ErrorKind::AttributeNotFound { .. }
			| ErrorKind::DivisionByZero
			| ErrorKind::IndexOutOfBounds { .. }
			| ErrorKind::InvalidAttributeName(_)
			// Names that only stand for each other leave no other trace.
			| ErrorKind::InfiniteRecursion { .. }
		)
}

/// The most steps listed in full. The ones left out are in the middle.
const MAX_FRAMES: usize = 2000;

pub(super) fn explain(
	error: &Error,
	capture: Option<Capture>,
	earlier: Option<Capture>,
	missing: Option<String>,
	loaded: Vec<Arc<codemap::File>>,
) -> Failure {
	let info = diagnostics::error_info(error);
	let inner = error.innermost();
	let mut explainer = Explainer {
		files: Files::new(error.source.clone(), loaded),
		own: vec![Origin::User],
		names: FxHashMap::default(),
		running: FxHashMap::default(),
	};
	let mut unknown = vec![];
	let mut steps = capture
		.as_ref()
		.map(|capture| explainer.steps(capture))
		.unwrap_or_default();
	let earlier_steps = earlier.as_ref().map(|earlier| explainer.steps(earlier));

	// The error's own position. For a throw, that is the call that threw.
	let raised = match &inner.kind {
		ErrorKind::CatchableError(kind) => {
			let origin_steps = earlier_steps.as_ref().unwrap_or(&steps);
			let thrown_at = matches!(kind.untraced(), CatchableErrorKind::Throw(_))
				.then(|| origin_steps.last())
				.flatten()
				.filter(|step| step.kind == StepKind::Builtin)
				.and_then(|step| step.call_site);
			info.span
				.or(thrown_at.map(|span| span.0))
				.or_else(|| {
					earlier
						.as_ref()
						.or(capture.as_ref())
						.map(|capture| capture.span)
				})
				// Without a record, the call that threw is still in the trace
				// the error carries, and failing that the error's position.
				.or_else(|| {
					let thrown = info
						.traces
						.last()
						.filter(|trace| trace.hint == "while calling the 'throw' builtin")
						.and_then(|trace| trace.span);
					capture.is_none().then(|| thrown.unwrap_or(error.span))
				})
		}
		_ => info.span.or(Some(inner.span)),
	};
	// A selection from a value that is not a set is raised at the name of the
	// attribute, which the operands are found from. It is shown whole.
	let selection = raised
		.filter(|_| matches!(inner.kind, ErrorKind::TypeError { .. }))
		.and_then(|span| origins::selection_of(&error.source, span));
	let raised_at = selection
		.or(raised)
		.and_then(|span| explainer.files.locate(span));

	// Someone working on Nixpkgs or a flake input has no files of their own
	// in the trace: that code is then what they can change.
	let touches = |explainer: &Explainer| {
		explainer.is_own(raised_at.as_ref().map(|location| location.origin))
			|| steps.iter().any(|step| {
				[&step.written, &step.needed_at, &step.waiting_for]
					.into_iter()
					.flatten()
					.any(|location| explainer.is_own(Some(location.origin)))
			})
	};
	let (definitions, named_files) = named_definitions(&explainer, &info.message, &steps);
	if definitions.is_empty() && !named_files.is_empty() {
		unknown.push(format!(
			"the definitions in {} that the message names could not be located by the option's name, which happens when they are made by a function such as `genAttrs` or `mapAttrs`",
			named_files
				.iter()
				.map(|file| format!("`{}`", super::files::file_name(file)))
				.collect::<Vec<_>>()
				.join(", ")
		));
	}
	let mut operands = match raised {
		Some(raised) if raised_at.is_some() && concerns_operands(&inner.kind) => origins::operands(
			&explainer.files,
			raised,
			&inner.kind,
			&steps,
			capture.as_ref().map_or(&[], |capture| &capture.scope),
		),
		_ => vec![],
	};
	// Of the values someone else's code used, only the user's matter.
	if let Some(raised) = &raised_at
		&& raised.origin != Origin::User
	{
		let own = |operand: &Operand| {
			!operand.definitions.is_empty()
				|| operand
					.through
					.iter()
					.chain(&operand.set_at)
					.any(|location| location.origin == Origin::User)
		};
		if touches(&explainer) || operands.iter().any(own) {
			operands.retain(own);
		}
	}
	for origin in [Origin::Dependency, Origin::Nixpkgs, Origin::Framework] {
		let named = operands.iter().any(|operand| {
			operand
				.through
				.iter()
				.chain(&operand.set_at)
				.any(|location| location.origin == Origin::User)
		});
		// A file of the user's that the message names takes part.
		if touches(&explainer) || named || !definitions.is_empty() || !named_files.is_empty() {
			break;
		}
		explainer.own.push(origin);
	}
	if explainer.own.len() > 1 && !steps.is_empty() {
		unknown.push(
			"none of your files take part in this failure, so the code of others is shown in full"
				.into(),
		);
	}

	// `tryEval` stops every error it can, so one that came through it was kept
	// in its value and raised again when that value was read later.
	let caught = |steps: &[Step]| {
		steps
			.iter()
			.any(|step| step.kind == StepKind::Builtin && step.name == "`builtins.tryEval`")
	};
	if matches!(inner.kind, ErrorKind::CatchableError(_))
		&& (caught(&steps) || earlier_steps.as_deref().is_some_and(caught))
	{
		unknown.push(
			"the failed value was first computed inside `builtins.tryEval`, which this chain leads to; what read it again afterwards is not recorded"
				.into(),
		);
	}
	match &capture {
		None if matches!(
			inner.kind,
			ErrorKind::ParseErrors(_)
				| ErrorKind::ImportParseError { .. }
				| ErrorKind::ImportCompilerError { .. }
				| ErrorKind::UnknownStaticVariable(_)
				| ErrorKind::DuplicateDefinition { .. }
				| ErrorKind::DynamicKeyInScope(_)
				| ErrorKind::VariableAlreadyDefined(..)
		) =>
		{
			unknown.push(
				"the code did not compile, so no value was being computed and there is no chain"
					.into(),
			)
		}
		None => unknown.push(
			missing.unwrap_or_else(|| "the evaluator recorded no chain for this error".into()),
		),
		Some(capture) if capture.skipped > 0 => {
			unknown.push(format!("{} outer steps were not recorded", capture.skipped))
		}
		Some(_) => {}
	}

	let cause = cause(
		&mut explainer,
		raised_at.as_ref(),
		earlier_steps.as_deref().unwrap_or(&steps),
		&steps,
	);
	if cause.is_none()
		&& definitions.is_empty()
		&& named_files.is_empty()
		&& operands.is_empty()
		&& capture.is_some()
	{
		unknown.push("no expression in a source file led to this error".into());
	}

	let cycle = match (&inner.kind, &capture) {
		(ErrorKind::InfiniteRecursion { suspended_at, .. }, Some(capture)) => {
			let first = steps
				.iter()
				.rposition(|step| step.id.is_some() && step.id == capture.repeated)
				.or_else(|| {
					// A value the evaluator computes itself has no identity
					// here, but it was written at the position it repeats.
					steps.iter().rposition(|step| {
						step.kind == StepKind::Value
							&& step.written.as_ref().map(|written| written.span)
								== suspended_at.map(|span| {
									super::files::SpanKey(error.source.original_span(span))
								})
					})
				});
			// A value that only names another one is computed without a
			// record. Where it is the one that needs itself, the names from
			// the raise lead through it to the outermost recorded step of the
			// cycle, or around a cycle of names alone.
			let by_names = match first {
				Some(_) => None,
				None if steps.is_empty() => None,
				None => raised_at
					.as_ref()
					.and_then(|raised| names_around(&mut explainer, &error.source, raised, &steps)),
			};
			// Failing that, it starts after the outermost step that selects
			// it.
			let named = match first {
				Some(_) => None,
				None if steps.is_empty() || by_names.is_some() => None,
				None => raised_at.as_ref().and_then(|raised| {
					let (step, bound) =
						named_binding(&mut explainer, &error.source, raised.span.0, &[])?;
					let last = bound.name;
					let selects = |location: &Option<Location>| {
						location.as_ref().is_some_and(|location| {
							let text = location.expression.trim_end_matches(')');
							text == last || text.ends_with(&format!(".{last}"))
						})
					};
					// If no step selects it, only names lead to it, and the
					// cycle is that of names.
					let selected = steps
						.iter()
						.position(|step| selects(&step.written) || selects(&step.waiting_for))
						.unwrap_or(steps.len().saturating_sub(1));
					Some((
						selected + 1,
						Step {
							waiting_for: None,
							..step
						},
					))
				}),
			};
			match (first, &named) {
				(None, None) if by_names.is_some() => {}
				(None, None) => unknown.push(
					if steps.is_empty() {
						"the evaluator found the recursion before it computed any value, so there is no recorded cycle"
					} else {
						"the value that needs itself was not among the recorded values, so the cycle could not be determined"
					}
					.into(),
				),
				(None, Some(_)) => unknown.push(
					"values that only name another value are computed without a record, so the cycle can pass through more of them than are shown"
						.into(),
				),
				_ => {}
			}
			let parts = match (first, named) {
				(Some(first), _) => {
					let (before, steps) = steps.split_at(first);
					Some((before.to_vec(), steps.to_vec()))
				}
				(None, Some((start, step))) => {
					let (before, steps) = steps.split_at(start);
					Some((
						before.to_vec(),
						std::iter::once(step).chain(steps.iter().cloned()).collect(),
					))
				}
				(None, None) => by_names,
			};
			let parts = parts.map(|(before, mut steps)| {
				if complete_by_names(&mut explainer, &error.source, &mut steps, raised_at.as_ref()) {
					unknown.push(
						"the cycle passes through values that only name another, which could not all be followed to the next step, so it can have more steps than are shown"
							.into(),
					);
				}
				(before, steps)
			});
			parts.map(|(before, steps)| {
				let own = steps
					.iter()
					.position(|step| explainer.is_own(step.origin()));
				let mut closed = close(&steps, &raised_at);
				closed.rotate_left(own.unwrap_or(0));
				Cycle {
					in_user_files: steps.iter().any(|step| step.origin() == Some(Origin::User)),
					steps: steps
						.iter()
						.filter(|step| step.kind != StepKind::Context)
						.count(),
					links: explainer.links(&closed),
					reached_through: explainer.links(&before),
				}
			})
		}
		_ => None,
	};

	// Names that stand for each other are shown by the values used.
	if cycle.as_ref().is_some_and(|cycle| cycle.steps > 1) {
		operands.clear();
	}
	let chain = explainer.links(&steps);
	if steps.len() > MAX_FRAMES {
		let omitted = steps.len() - MAX_FRAMES;
		steps.drain(MAX_FRAMES / 2..MAX_FRAMES / 2 + omitted);
		unknown.push(format!(
			"{omitted} steps in the middle of the full list are left out"
		));
	}
	Failure {
		message: info.message,
		code: error.code(),
		suggestions: info.suggestions,
		raised_at,
		cause,
		operands,
		definitions,
		cycle,
		chain,
		frames: steps,
		unknown,
	}
}

/// The steps of a cycle, with the last one waiting for the first and the
/// first one needed by the last.
fn close(steps: &[Step], raised_at: &Option<Location>) -> Vec<Step> {
	let mut steps = steps.to_vec();
	if let Some(last) = steps
		.iter_mut()
		.rev()
		.find(|step| step.kind != StepKind::Context)
		&& last.waiting_for.is_none()
		&& last.kind != StepKind::Builtin
	{
		last.waiting_for = raised_at.clone();
	}
	let consumer = steps
		.iter()
		.rev()
		.find(|step| step.kind != StepKind::Context)
		.and_then(|step| step.waiting_for.clone());
	if let Some(first) = steps.first_mut() {
		first.needed_at = consumer;
	}
	steps
}

/// The most bindings followed from one name to the value it stands for.
const MAX_NAMES: usize = 16;

/// The binding that the attribute at `path` of the expression at `span`
/// stands for, as a step of a cycle.
fn named_binding(
	explainer: &mut Explainer,
	source: &crate::SourceCode,
	span: Span,
	path: &[String],
) -> Option<(Step, Bound)> {
	let bound = origins::binding_of(source, span, path)?;
	let mut location = explainer.files.locate(bound.value)?;
	let name = match explainer.place(bound.value) {
		Some(Place::Binding(path)) => binding_name(&path),
		_ => bound.name.clone(),
	};
	if !bound.path.is_empty() {
		location.attribute = Some(binding_name(&bound.path));
	}
	let step = Step {
		kind: StepKind::Value,
		name: format!("`{name}`"),
		written: Some(location.clone()),
		needed_at: None,
		// Its value is the name of the next one.
		waiting_for: Some(location),
		id: None,
		function: None,
		call_site: None,
	};
	Some((step, bound))
}

/// Where the value of `binding` is among `steps`.
fn written_at(steps: &[Step], binding: &Step) -> Option<usize> {
	steps
		.iter()
		.position(|step| step.kind == StepKind::Value && step.written == binding.written)
}

/// The steps before a cycle and the cycle, when the value that needs itself
/// only names another and so has no step: from the name at the raise, the
/// bindings it stands for, up to the first of `steps` whose value one of them
/// names, which starts the recorded rest of the cycle, or back to one of them.
fn names_around(
	explainer: &mut Explainer,
	source: &crate::SourceCode,
	raised: &Location,
	steps: &[Step],
) -> Option<(Vec<Step>, Vec<Step>)> {
	let mut chain: Vec<Step> = vec![];
	let mut current = (raised.span.0, vec![]);
	for _ in 0..MAX_NAMES {
		let (binding, bound) = named_binding(explainer, source, current.0, &current.1)?;
		if let Some(at) = written_at(&chain, &binding) {
			// Names that stand for each other.
			let cycle = chain.split_off(at);
			let mut before = steps.to_vec();
			before.extend(chain);
			return Some((before, cycle));
		}
		if let Some(at) = written_at(steps, &binding) {
			let (before, recorded) = steps.split_at(at);
			chain.extend(recorded.iter().cloned());
			return (chain.len() > recorded.len()).then(|| (before.to_vec(), chain));
		}
		current = (bound.value, bound.path);
		chain.push(binding);
	}
	None
}

/// How a step of a cycle leads to the next one.
enum Lead {
	/// Through these bindings, which only name another one.
	Through(Vec<Step>),
	/// Nothing says that there is a binding in between.
	Direct,
	/// Through names that could not be followed to the next step.
	Lost,
}

/// Follow the names from the attribute at `path` of the expression at `start`
/// to the value of `target`.
fn lead(
	explainer: &mut Explainer,
	source: &crate::SourceCode,
	(start, path): (Span, Vec<String>),
	target: &Step,
	cycle: &[Step],
) -> Lead {
	let mut current = (start, path);
	let mut names: Vec<Step> = vec![];
	for _ in 0..MAX_NAMES {
		let Some((binding, bound)) = named_binding(explainer, source, current.0, &current.1) else {
			break;
		};
		if binding.written == target.written {
			return Lead::Through(names);
		}
		if written_at(&names, &binding).is_some() || written_at(cycle, &binding).is_some() {
			return Lead::Lost;
		}
		current = (bound.value, bound.path);
		names.push(binding);
	}
	if !names.is_empty() {
		return Lead::Lost;
	}
	// A name the source does not bind, such as an attribute of a parameter,
	// does not stand for a binding of another name directly.
	let own = |explainer: &Explainer, span: Span| {
		let location = explainer.files.locate(span);
		explainer.is_own(location.map(|location| location.origin))
	};
	let (Some(name), Some(written)) = (origins::name_at(source, start), &target.written) else {
		return Lead::Direct;
	};
	if !own(explainer, start) || !explainer.is_own(Some(written.origin)) {
		return Lead::Direct;
	}
	match explainer.place(written.span.0) {
		Some(Place::Binding(path)) if path.last() != Some(&name) => Lead::Lost,
		_ => Lead::Direct,
	}
}

/// Insert into `cycle`, between each step and the next, the bindings that
/// only name another, which the evaluator passes through without a record.
/// Returns whether a link went through names that could not be followed to
/// the next step.
fn complete_by_names(
	explainer: &mut Explainer,
	source: &crate::SourceCode,
	cycle: &mut Vec<Step>,
	raised: Option<&Location>,
) -> bool {
	let ends: Vec<usize> = (0..cycle.len())
		.filter(|&index| cycle[index].kind != StepKind::Context)
		.collect();
	let mut lost = false;
	let mut inserts: Vec<(usize, Vec<Step>)> = vec![];
	for (order, &index) in ends.iter().enumerate() {
		let last = order + 1 == ends.len();
		let target = &cycle[ends[(order + 1) % ends.len()]];
		if target.kind != StepKind::Value {
			continue;
		}
		let step = &cycle[index];
		// What the step was computing when it needed the next one: the part
		// it waits for, the raise for the last one, or else its own value.
		let start = step
			.waiting_for
			.as_ref()
			.or(if last { raised } else { None })
			.or(if step.kind == StepKind::Value {
				step.written.as_ref()
			} else {
				None
			});
		let Some(start) = start else {
			continue;
		};
		let mut through: Vec<Vec<Step>> = vec![];
		let mut direct = false;
		let mut unclear = false;
		let path = start
			.attribute
			.as_deref()
			.map(syntax::option_path)
			.unwrap_or_default();
		for part in origins::needed_parts(source, start.span.0) {
			match lead(explainer, source, (part, path.clone()), target, cycle) {
				Lead::Through(names) => through.push(names),
				Lead::Direct => direct = true,
				Lead::Lost => unclear = true,
			}
		}
		match through.len() {
			1 => {
				let names = through.remove(0);
				if !names.is_empty() {
					inserts.push((index + 1, names));
				}
			}
			0 => lost |= unclear && !direct,
			// Which of them the value came through is not known.
			_ => lost |= through.iter().any(|names| !names.is_empty()),
		}
	}
	for (at, names) in inserts.into_iter().rev() {
		cycle.splice(at..at, names);
	}
	lost
}

/// The innermost expression in the user's files.
fn cause(
	explainer: &mut Explainer,
	raised_at: Option<&Location>,
	steps: &[Step],
	outer: &[Step],
) -> Option<Cause> {
	let mut location = raised_at
		.filter(|location| explainer.is_own(Some(location.origin)))
		.map(|location| (location.clone(), true));
	for steps in [steps, outer] {
		if location.is_some() {
			break;
		}
		location = steps.iter().rev().find_map(|step| {
			[&step.waiting_for, &step.written, &step.needed_at]
				.into_iter()
				.flatten()
				.find(|location| explainer.is_own(Some(location.origin)))
				.map(|location| (location.clone(), false))
		});
	}
	let (location, direct) = location?;
	let binding = enclosing_binding(explainer, location.span.0).map(|path| binding_name(&path));
	Some(Cause {
		location,
		direct,
		binding,
	})
}

/// The binding whose value contains the expression at `span`.
fn enclosing_binding(explainer: &Explainer, span: Span) -> Option<Vec<String>> {
	syntax::with_tree(&explainer.files.source, span, |tree, range| {
		use crate::syntax::ast::AstNode;
		let mut node = Some(syntax::expression_at(tree, &range)?.any());
		while let Some(current) = node {
			if let Place::Binding(path) = syntax::place_of(current) {
				return Some(path);
			}
			node = current.parent();
		}
		None
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	fn context(name: &str) -> Link {
		Link::Collapsed {
			steps: 1,
			files: vec![FileSteps {
				file: name.into(),
				steps: 1,
			}],
			contexts: vec![],
		}
	}

	#[test]
	fn folds_periodic_chains_and_keeps_the_rest() {
		let mut links = vec![context("start")];
		for _ in 0..50 {
			links.push(context("a"));
			links.push(context("b"));
		}
		links.push(context("end"));
		assert_eq!(
			fold_repetitions(links),
			vec![
				context("start"),
				context("a"),
				context("b"),
				Link::Repeated {
					links: 2,
					times: 49
				},
				context("end"),
			]
		);
		let short = vec![context("a"), context("a"), context("b")];
		assert_eq!(fold_repetitions(short.clone()), short);
	}

	#[test]
	fn quotes_names_that_are_not_identifiers() {
		assert_eq!(
			binding_name(&["hosts".into(), "example.org".into(), "${name}".into()]),
			"hosts.\"example.org\".${name}"
		);
	}
}
