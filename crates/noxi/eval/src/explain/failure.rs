//! The explanation of a failed evaluation.

use std::sync::Arc;

use codemap::Span;
use rustc_hash::FxHashMap;
use serde::Serialize;

use super::environment::Environment;
use super::files::{Files, Location, Origin};
use super::modules::{self, Root};
use super::origins::{self, Operand, Situation};
use super::syntax::{self, Meant, Place};
use super::{Alias, Capture, Captured};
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
	/// The expression in the user's files whose value the failing operation
	/// computed last, if that was not written there. It need not be at fault.
	pub computed_last: Option<Location>,
	/// The definitions in the user's files that the message is about.
	pub definitions: Vec<Location>,
	/// Definitions in the user's files of options the message names, where it
	/// is not known which of them it is about.
	pub candidates: Vec<Candidates>,
	/// The option the message says has no value.
	pub without_value: Option<WithoutValue>,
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

/// Definitions of an option, found by its name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Candidates {
	pub option: String,
	/// The option of the message, if this one is only another name of it.
	pub alias_of: Option<String>,
	/// The call that makes it one.
	pub renamed_at: Option<Location>,
	pub definitions: Vec<Location>,
}

/// An option that was read without a definition or default that takes effect.
#[derive(Clone, Debug, Serialize)]
pub struct WithoutValue {
	pub option: String,
	/// Where options of that name are declared.
	pub declarations: Vec<Location>,
	/// The definitions of it in the user's files, which gave it no value.
	pub definitions: Vec<Location>,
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
	pub(super) record: Record,
}

/// What was recorded of a step that is not shown. Steps that differ in
/// nothing else are the same to a reader.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Record {
	id: Option<usize>,
	call_site: Option<Span>,
	/// What its code is waiting for, and which recorded code that is.
	waiting: Option<(Span, Option<usize>)>,
	/// Whether its code has returned the value of the next step.
	returned: bool,
}

impl PartialEq for Record {
	fn eq(&self, _: &Self) -> bool {
		true
	}
}

impl Eq for Record {}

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
	/// Whether these are known to be all of them, in the code of others too.
	pub complete: bool,
}

/// Name a value for the attribute `name` it is of the set at `location`.
fn inherit(shown: &mut String, location: &mut Location, name: String) {
	let name = binding_name(&[name]);
	let set = &location.expression;
	location.expression = if set.contains(char::is_whitespace) && !set.starts_with('(') {
		format!("({set}).{name}")
	} else {
		format!("{set}.{name}")
	};
	*shown = format!("`{name}`");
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
			Some(Place::Default(name)) => format!("the default of `{name}`"),
			Some(Place::Inherited(_)) => format!("a name inherited from `{}`", location.expression),
			Some(Place::Expression) | None => format!("`{}`", location.expression),
		}
	}

	/// Say which of the names of an `inherit` the value of `step` is, if its
	/// `code` tells.
	fn name_inherited(&mut self, step: &mut Step, code: &super::Code) {
		if let Some(written) = &mut step.written
			&& self.files.source.original_span(code.lambda.thunk_span()) == written.span.0
			&& let Some(Place::Inherited(names)) = self.place(written.span.0)
			&& names.len() > 1
			&& let Some(name) = super::environment::inherited_name(&code.lambda)
			&& names.contains(&name)
		{
			inherit(&mut step.name, written, name);
		}
	}

	/// The name and location of the value written at `written`.
	fn value(&mut self, written: Span) -> Option<(String, Location)> {
		let mut location = self.files.locate(written)?;
		let mut name = self.value_name(written, &location);
		if let Some(Place::Inherited(names)) = self.place(written)
			&& let [only] = names.as_slice()
		{
			inherit(&mut name, &mut location, only.clone());
		}
		Some((name, location))
	}

	/// Whether the value written at `location`, which the expression at
	/// `needed` needed, is a part of the expression that `step` computes, and
	/// not a value of its own.
	fn is_part(
		&mut self,
		step: &Step,
		written: Span,
		location: &Location,
		needed: Option<&Location>,
	) -> bool {
		let Some(whole) = &step.written else {
			return false;
		};
		let file = self.files.source.get_file(whole.span.0);
		if step.kind == StepKind::Builtin || !file.span.contains(location.span.0) {
			return false;
		}
		let within = whole.span.0.contains(location.span.0) && whole.span != location.span;
		// The code of the step gave back its own result as another value.
		if step.record.returned
			&& within
			&& syntax::is_result_of(&self.files.source, whole.span.0, location.span.0)
		{
			return true;
		}
		match self.place(written) {
			Some(Place::Expression) if step.record.returned => within,
			Some(Place::Expression) => {
				needed == Some(location)
					|| within
						&& syntax::is_same_code(&self.files.source, whole.span.0, location.span.0)
			}
			_ => false,
		}
	}

	/// Add steps for values that turned out to be the one after them, except
	/// that the value `repeated` keeps a step of its own. `needed` is what the
	/// first of them is needed by. Returns what the value after them is needed
	/// by, unless that is the last step itself.
	fn aliases(
		&mut self,
		steps: &mut Vec<Step>,
		aliases: &[Alias],
		mut needed: Option<Location>,
		repeated: Option<usize>,
	) -> Option<Location> {
		for alias in aliases {
			let Some(written) = alias.written else {
				continue;
			};
			let Some((name, location)) = self.value(written) else {
				continue;
			};
			// The evaluator gives a value the identity of the one it turned out
			// to be, so that several in a row can have that of the repeated one.
			let part = steps.last().cloned().is_some_and(|step| {
				(repeated != Some(alias.id) || step.record.id == repeated)
					&& self.is_part(&step, written, &location, needed.as_ref())
			});
			if part && let Some(step) = steps.last_mut() {
				step.record.waiting = Some((written, step.record.waiting.and_then(|at| at.1)));
				step.waiting_for = Some(location.clone());
				needed = Some(location);
				continue;
			}
			steps.push(Step {
				kind: StepKind::Value,
				name,
				written: Some(location),
				needed_at: needed.take(),
				waiting_for: None,
				record: Record {
					id: Some(alias.id),
					waiting: Some((written, None)),
					returned: true,
					..Record::default()
				},
			});
		}
		needed
	}

	/// The steps of a recorded frame stack, outermost first.
	fn steps(&mut self, capture: &Capture) -> Vec<Step> {
		let mut steps: Vec<Step> = vec![];
		// Where the code that is running now is waiting.
		let mut waiting: Option<Location> = None;
		// The number of the code among those recorded.
		let mut codes = 0..;
		for (_, frame) in &capture.frames {
			match frame {
				Captured::Running(running) => {
					let code = codes.next();
					if let Some((location, _)) = self.running(capture.span) {
						waiting = Some(location);
					}
					if let Some(step) = steps.last_mut()
						&& matches!(step.kind, StepKind::Value | StepKind::Call)
						&& !step.record.returned
					{
						self.name_inherited(step, running);
						step.record.waiting = Some((capture.span, code));
					}
				}
				Captured::At { span, code: known } => {
					let code = known.as_ref().and_then(|_| codes.next());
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
							step.record.waiting = Some((*span, code));
							step.record.returned = false;
							if let Some(known) = known {
								self.name_inherited(step, known);
							}
						}
					}
				}
				Captured::Force {
					written,
					forced_at,
					deferred,
					id,
					aliases,
				} => {
					if !deferred {
						continue;
					}
					let needed_at = forced_at
						.and_then(|span| self.running(span))
						.map(|(location, _)| location)
						.or_else(|| waiting.clone());
					let needed_at = self
						.aliases(&mut steps, aliases, needed_at, capture.repeated)
						// The value of a file is not said to be needed by the
						// file.
						.filter(|needed| {
							let source = &self.files.source;
							let written = source.original_span(*written);
							needed.span.0 == written
								|| !source.get_file(needed.span.0).span.contains(written)
								|| !syntax::is_result_of(source, needed.span.0, written)
						});
					let Some((name, location)) = self.value(*written) else {
						continue;
					};
					// A deferred part of the expression the last step computes
					// only says what that step waits for.
					let part = steps.last().cloned().is_some_and(|step| {
						(id.is_none() || *id != capture.repeated || step.record.id == *id)
							&& self.is_part(&step, *written, &location, needed_at.as_ref())
					});
					if part && let Some(step) = steps.last_mut() {
						waiting = Some(location.clone());
						step.record.waiting = Some((*written, None));
						step.record.returned = false;
						step.waiting_for = Some(location);
						continue;
					}
					steps.push(Step {
						kind: StepKind::Value,
						name,
						written: Some(location),
						needed_at,
						waiting_for: None,
						record: Record {
							id: *id,
							..Record::default()
						},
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
							.filter(|name| {
								function.is_some_and(|function| {
									syntax::is_called(&self.files.source, function, name)
								})
							})
							.map_or("an anonymous function".into(), |name| format!("`{name}`")),
						written: Some(written),
						needed_at: call_site
							.and_then(|span| self.running(span))
							.map(|(location, _)| location),
						waiting_for: None,
						record: Record {
							call_site: *call_site,
							..Record::default()
						},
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
						record: Record {
							call_site: *call_site,
							..Record::default()
						},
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
						record: Record::default(),
					});
				}
			}
		}
		let needed = waiting.filter(|_| !capture.trailing.is_empty());
		self.aliases(&mut steps, &capture.trailing, needed, capture.repeated);
		steps
	}

	/// The steps of a cycle with those added that no code ran for: the
	/// compiler gives `b` in `b = a;` the value of `a` itself. They are found
	/// by following the names one step waits for, and hold if that leads to
	/// just what the evaluator computed next. Also whether that is known of
	/// all steps, and of those in the user's files.
	fn complete(
		&mut self,
		steps: Vec<Step>,
		environment: Environment<'_>,
		raised: Option<Span>,
	) -> (Vec<Step>, bool, bool) {
		let order: Vec<usize> = (0..steps.len())
			.filter(|index| steps[*index].kind != StepKind::Context)
			.collect();
		let mut between: Vec<Vec<Span>> = vec![vec![]; steps.len()];
		let mut named: Vec<Option<String>> = vec![None; steps.len()];
		let (mut complete, mut own_complete) = (true, true);
		let situation = Situation {
			files: &self.files,
			environment,
			option: None,
		};
		for (position, &index) in order.iter().enumerate() {
			let next = order[(position + 1) % order.len()];
			let (step, needed) = (&steps[index], &steps[next]);
			let (StepKind::Value, Some(to)) = (needed.kind, &needed.written) else {
				continue;
			};
			let from = match step.kind {
				StepKind::Builtin => step.record.call_site.map(|span| (span, None)),
				_ => step.record.waiting.or(raised
					.filter(|_| index == *order.last().expect("a step"))
					.map(|span| (span, None))),
			};
			let known = from.and_then(|(from, code)| {
				let from = self.files.source.original_span(from);
				let to = self.files.source.original_span(to.span.0);
				if index != next && from == to {
					return Some((vec![], None));
				}
				// An argument or element written right there.
				if from.contains(to)
					&& !matches!(
						syntax::place(&self.files.source, to),
						Some(Place::Binding(_))
					) {
					return Some((vec![], None));
				}
				origins::route(&situation, from, code, to)
			});
			match known {
				Some((names, inherited)) => {
					between[index] = names;
					named[next] = inherited;
				}
				None => {
					complete = false;
					own_complete &= !self.is_own(step.origin());
				}
			}
		}
		let mut out: Vec<Step> = vec![];
		let mut added_before = false;
		for (index, mut step) in steps.into_iter().enumerate() {
			if let Some(name) = named[index].take()
				&& let Some(written) = &mut step.written
				&& let Some(Place::Inherited(names)) = self.place(written.span.0)
				&& names.len() > 1
				&& !step.name.starts_with('`')
			{
				inherit(&mut step.name, written, name);
			}
			// The name before it is what needs it.
			if std::mem::take(&mut added_before) {
				step.needed_at = None;
			}
			let mut last = step.clone();
			let consumer = step.waiting_for.clone();
			out.push(step);
			let mut added = false;
			for written in std::mem::take(&mut between[index]) {
				if !matches!(self.place(written), Some(Place::Binding(_))) {
					continue;
				}
				let Some((name, location)) = self.value(written) else {
					continue;
				};
				let same = last.name == name
					&& last
						.written
						.as_ref()
						.is_some_and(|whole| whole.span.0.contains(location.span.0));
				if same {
					continue;
				}
				last = Step {
					kind: StepKind::Value,
					name,
					written: Some(location),
					needed_at: (!added).then(|| consumer.clone()).flatten(),
					waiting_for: None,
					record: Record {
						returned: true,
						..Record::default()
					},
				};
				added = true;
				out.push(last.clone());
			}
			added_before = added;
		}
		(out, complete, own_complete)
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

/// The texts between each `open` and the quote after it.
fn quoted<'a>(text: &'a str, open: &'a str) -> impl Iterator<Item = &'a str> {
	text.match_indices(open).filter_map(move |(at, _)| {
		let rest = &text[at + open.len()..];
		rest.find(['\'', '`']).map(|end| &rest[..end])
	})
}

/// The file that the module system names a module by, without what it adds to
/// that for modules of a flake or another module.
fn module_file(name: &str) -> &str {
	let name = name
		.split_once(", via option ")
		.map_or(name, |(file, _)| file);
	name.split_once('#').map_or(name, |(file, _)| file)
}

/// A definition the module system's message prints.
#[derive(Debug, PartialEq, Eq)]
struct Entry<'a> {
	/// `None` for a module without a file name.
	file: Option<&'a str>,
	/// The value as printed, if it is.
	value: Option<String>,
}

/// The definitions that `message` lists.
fn entries(message: &str) -> Vec<Entry<'_>> {
	let mut entries = vec![];
	let mut lines = message.lines().peekable();
	while let Some(line) = lines.next() {
		let Some((file, rest)) = line
			.trim_start()
			.strip_prefix("- In `")
			.and_then(|rest| rest.split_once('\''))
		else {
			continue;
		};
		let value = match rest.strip_prefix(':').map(str::trim) {
			None => None,
			Some("") => {
				let mut value = String::new();
				while let Some(line) = lines.next_if(|line| line.starts_with("    ")) {
					if !value.is_empty() {
						value.push('\n');
					}
					value.push_str(line.trim_start());
				}
				(!value.is_empty()).then_some(value)
			}
			Some(value) => Some(value.to_owned()),
		};
		entries.push(Entry {
			// `<unknown-file>` names no file.
			file: Some(file).filter(|file| !file.starts_with('<')),
			value,
		});
	}
	entries
}

/// The options that the message of failed assertions names.
fn asserted_options(message: &str) -> Vec<&str> {
	/// The most options looked for.
	const MAX_OPTIONS: usize = 8;
	let Some((_, assertions)) = message.split_once("Failed assertions:") else {
		return vec![];
	};
	let mut found: Vec<&str> = vec![];
	for word in assertions.split(|c: char| {
		c.is_whitespace() || matches!(c, '`' | '\'' | ',' | '(' | ')' | '=' | ';' | '{' | '}')
	}) {
		let word = word.trim_matches(['.', ':', '!', '?']);
		let name = |part: &str| {
			part.starts_with(|c: char| c.is_ascii_alphabetic() || c == '"' || c == '_')
				&& !part.contains('/')
		};
		if word.contains('.')
			&& word.split('.').all(name)
			&& !found.contains(&word)
			&& found.len() < MAX_OPTIONS
		{
			found.push(word);
		}
	}
	found
}

/// What is known of the definitions a message is about.
#[derive(Default)]
struct Named {
	definitions: Vec<Location>,
	candidates: Vec<Candidates>,
	without_value: Option<WithoutValue>,
	/// The user's files that the message names.
	files: Vec<String>,
	unknown: Vec<String>,
}

impl Named {
	/// Note `definitions` of `option` that the message can be about. `alias`
	/// is the option it is another name of, with where that is said.
	fn suggest(
		&mut self,
		option: &[String],
		alias: Option<(&[String], Option<Location>)>,
		definitions: Vec<Location>,
	) {
		if definitions.is_empty() {
			return;
		}
		let option = binding_name(option);
		let index = match self
			.candidates
			.iter()
			.position(|known| known.option == option)
		{
			Some(index) => index,
			None => {
				let (alias_of, renamed_at) = alias.unzip();
				self.candidates.push(Candidates {
					option,
					alias_of: alias_of.map(binding_name),
					renamed_at: renamed_at.flatten(),
					definitions: vec![],
				});
				self.candidates.len() - 1
			}
		};
		let known = &mut self.candidates[index].definitions;
		for definition in definitions {
			if !known.contains(&definition) {
				known.push(definition);
			}
		}
	}
}

/// The most options that one is followed through by which another is renamed.
const MAX_RENAMES: usize = 4;

/// The options that are other names of `option`, each with the one it is a name
/// of and where that is said. `first` is the file that defines `option` by
/// passing on the value of another, if that is known.
fn other_names(
	explainer: &Explainer,
	option: &[String],
	first: Option<&codemap::File>,
) -> Vec<(Vec<String>, Vec<String>, Option<Location>)> {
	let mut found: Vec<(Vec<String>, Vec<String>, Option<Location>)> = vec![];
	let mut pending = vec![(option.to_vec(), 0)];
	while let Some((wanted, depth)) = pending.pop() {
		for file in &explainer.files.loaded {
			let is_meant = depth > 0 || first.is_none_or(|first| first.span == file.span);
			if !is_meant || !modules::can_rename(file.source()) {
				continue;
			}
			for (name, call) in modules::renamed(file, &wanted) {
				if name == option || found.iter().any(|(known, _, _)| *known == name) {
					continue;
				}
				let call = file.span.subspan(call.start.into(), call.end.into());
				if depth + 1 < MAX_RENAMES {
					pending.push((name.clone(), depth + 1));
				}
				found.push((name, wanted.clone(), explainer.files.locate(call)));
			}
		}
	}
	found
}

/// Find the definitions the module system's message is about. It names the
/// option, and the file and value of each definition that counts, but no
/// position. A definition in the source is the one meant if nothing else in
/// the modules of that file can have given the entry. `raised` is where the
/// error was raised.
fn named_definitions(
	explainer: &Explainer,
	message: &str,
	raised: Option<&Location>,
	steps: &[Step],
) -> Named {
	let mut named = Named::default();
	let own_files = || {
		explainer
			.files
			.loaded
			.iter()
			.filter(|file| explainer.is_own(Some(explainer.files.origin(file.name()))))
	};
	let locate = |file: &codemap::File, range: &std::ops::Range<u32>| {
		explainer
			.files
			.locate(file.span.subspan(range.start.into(), range.end.into()))
	};
	// The definitions in all of the user's files, except those that write down
	// another value than the one printed.
	let everywhere = |option: &[String], value: Option<&String>| -> Vec<Location> {
		own_files()
			.flat_map(|file| {
				modules::definitions(file, option)
					.found
					.into_iter()
					.filter(|found| match (&found.value, value) {
						(Some(literal), Some(value)) => literal.can_print(value),
						_ => true,
					})
					.filter_map(|found| locate(file, &found.range))
					.collect::<Vec<_>>()
			})
			.collect()
	};
	// Anyone can write such a text in a `throw` of their own.
	if raised.is_some_and(|raised| raised.origin == Origin::User) {
		return named;
	}
	for option in asserted_options(message) {
		let option = syntax::option_path(option);
		named.suggest(&option, None, everywhere(&option, None));
	}
	if raised.is_some_and(|raised| raised.origin != Origin::Framework) {
		return named;
	}
	let contexts = || {
		steps
			.iter()
			.rev()
			.filter(|step| step.kind == StepKind::Context)
			.map(|step| step.name.as_str())
	};
	// The innermost option being evaluated, and the file whose definitions of
	// it were.
	let (evaluated, evaluated_file) = {
		let mut file = None;
		let mut option = None;
		for text in contexts() {
			if file.is_none() {
				file = quoted(text, "definitions from `").next();
			}
			option = quoted(text, "the option `").next();
			if option.is_some() {
				break;
			}
		}
		(option, file)
	};
	let in_message = quoted(message, "option `").next();
	let option = in_message.or_else(|| {
		// Only for an error the module system raises about definitions.
		message
			.contains("Definition values")
			.then_some(evaluated)
			.flatten()
	});
	let Some(shown) = option else {
		return named;
	};
	let option = syntax::option_path(shown);
	if message.contains("was accessed but has no value defined")
		|| message.contains("is used but not defined")
	{
		let declared = |own: bool| -> Vec<Location> {
			explainer
				.files
				.loaded
				.iter()
				.filter(|file| {
					let origin = explainer.files.origin(file.name());
					origin != Origin::Framework && (origin == Origin::User) == own
				})
				.flat_map(|file| {
					modules::declarations(file.source(), &option)
						.into_iter()
						.filter_map(|range| locate(file, &range))
						.collect::<Vec<_>>()
				})
				.collect()
		};
		let mut declarations = declared(true);
		if declarations.is_empty() {
			declarations = declared(false);
		}
		if declarations.is_empty() {
			named.unknown.push(format!(
				"where the option `{shown}` is declared was not found by its name"
			));
		}
		named.without_value = Some(WithoutValue {
			option: shown.to_owned(),
			declarations,
			definitions: everywhere(&option, None),
		});
		return named;
	}
	let mut entries = entries(message);
	if entries.is_empty()
		// The message of a failed definition names its file around it.
		&& let (Some(evaluated), Some(file)) = (evaluated, evaluated_file)
		&& option.starts_with(&syntax::option_path(evaluated))
	{
		entries.push(Entry {
			file: Some(file).filter(|file| !file.starts_with('<')),
			value: None,
		});
	}
	if entries.is_empty() {
		named.suggest(&option, None, everywhere(&option, None));
		return named;
	}
	let mut seen: Vec<&Entry<'_>> = vec![];
	// The files of others that the message says define the option.
	let mut foreign: Vec<&str> = vec![];
	for entry in &entries {
		if seen.contains(&entry) {
			continue;
		}
		seen.push(entry);
		let times = entries.iter().filter(|other| *other == entry).count();
		let mut matches: Vec<Location> = vec![];
		let mut elsewhere: Vec<Location> = vec![];
		// A message without a file name does not tell which of several
		// evaluations it is about, and these can have equal definitions.
		let mut certain = entry.file.is_some();
		let is_file = |file: &codemap::File| {
			entry.file.map(module_file).is_some_and(|name| {
				name == file.name() || name == explainer.files.source.display_name(file).as_ref()
			})
		};
		let names_file = explainer.files.loaded.iter().find(|file| is_file(file));
		for file in own_files() {
			let shown = explainer.files.source.display_name(file);
			let is_named = is_file(file);
			if is_named && !named.files.contains(&shown.to_string()) {
				named.files.push(shown.to_string());
			}
			let definitions = modules::definitions(file, &option);
			// One that cannot be read can have the same value and be the one in
			// effect, by its priority or as part of another evaluation.
			certain &= !definitions
				.opaque
				.iter()
				.any(|root| is_named || *root == Root::Renamed);
			for found in definitions.found {
				let printed = match (&found.value, &entry.value) {
					(Some(literal), Some(value)) => literal.can_print(value),
					_ => true,
				};
				if !printed {
					continue;
				}
				let Some(location) = locate(file, &found.range) else {
					continue;
				};
				let meant = match entry.file {
					Some(_) => is_named,
					None => found.root == Root::Unnamed,
				};
				if meant {
					// The default of the option has the name of the file too.
					certain &= !(found.whole || definitions.declared && found.guarded);
					if !matches.contains(&location) {
						matches.push(location);
					}
				} else if found.root == Root::Renamed || entry.file.is_none() {
					// It can have that name, or be imported as a value.
					certain = false;
					elsewhere.push(location);
				}
			}
		}
		if matches.len() == times && certain {
			for location in matches {
				if !named.definitions.contains(&location) {
					named.definitions.push(location);
				}
			}
			continue;
		}
		// A file of the user's, or a name that is of no file that was read.
		let is_own = names_file
			.is_none_or(|file| explainer.is_own(Some(explainer.files.origin(file.name()))));
		let mut possible = matches;
		possible.extend(elsewhere);
		let none = possible.is_empty();
		named.suggest(&option, None, possible);
		if !none {
			continue;
		}
		// The definition there can pass on that of another option.
		let mut passed_on = false;
		for (name, of, call) in other_names(explainer, &option, names_file.map(|file| &**file)) {
			let definitions = everywhere(&name, entry.value.as_ref());
			passed_on |= !definitions.is_empty();
			named.suggest(&name, Some((&of, call)), definitions);
		}
		if passed_on {
			continue;
		}
		if !is_own {
			foreign.extend(entry.file);
			continue;
		}
		let value = entry
			.value
			.as_ref()
			.map(|value| format!(" `{}`", super::files::shorten(value)))
			.unwrap_or_default();
		let place = match entry.file {
			Some(file) => format!("in `{}`", super::files::file_name(file)),
			None => "in a module without a file name".to_owned(),
		};
		named.unknown.push(format!(
			"the definition{value} {place} that the message names could not be located by the option's name"
		));
	}
	if named.definitions.is_empty()
		&& named.candidates.is_empty()
		&& let Some(file) = foreign.first()
	{
		named.unknown.push(format!(
			"the definition of `{shown}` that the message names is in `{}`, which is not yours; if that passes on the value of another option, the definition to change is one of that option, and it was not found",
			super::files::file_name(module_file(file))
		));
	}
	// What the message is about is not listed as a mere possibility as well.
	let certain = &named.definitions;
	for known in &mut named.candidates {
		known
			.definitions
			.retain(|definition| !certain.contains(definition));
	}
	named
		.candidates
		.retain(|known| !known.definitions.is_empty());
	named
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
				.and_then(|step| step.record.call_site);
			info.span
				.or(thrown_at)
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
	// An operator or builtin is raised where the code waits for it, unless
	// the error has a position of its own.
	let mut is_sum = false;
	let mut computed_last = None;
	let raised = match &capture {
		Some(capture)
			if capture.fatal
				&& !capture.in_code
				&& raised == Some(inner.span)
				&& capture
					.frames
					.iter()
					.any(|(_, frame)| matches!(frame, Captured::At { .. })) =>
		{
			// Which operand a sum was computing is in its trace. With a number
			// on the left, it fails at the right one whichever is wrong.
			let adds = matches!(&inner.kind, ErrorKind::EvalError(message) if message.starts_with("cannot add "));
			let sum = origins::sum_of(&error.source, capture.span);
			if !matches!(inner.kind, ErrorKind::InfiniteRecursion { .. }) {
				let last = syntax::given_back(&error.source, inner.span);
				computed_last = explainer.files.locate(last);
			}
			let at_operand = sum.as_ref().and_then(|sum| {
				info.traces
					.iter()
					.filter(|trace| trace.hint == "while evaluating a path segment")
					.filter_map(|trace| Some(error.source.original_span(trace.span?)))
					.find(|at| [sum.left, sum.right].contains(at))
			});
			match sum {
				Some(sum) if adds || at_operand == Some(sum.right) => {
					is_sum = true;
					Some(sum.right)
				}
				// It fails at the left one also if a set there has a text and
				// the right one has none.
				Some(sum) if at_operand.is_some() => {
					is_sum = true;
					Some(sum.whole)
				}
				_ => Some(capture.span),
			}
		}
		_ => raised,
	};
	let last = steps
		.iter_mut()
		.rev()
		.find(|step| step.kind != StepKind::Context);
	let raised = match (&inner.kind, &capture, last) {
		// Code that ended in the value which is being computed already is no
		// longer there to wait for it.
		(ErrorKind::InfiniteRecursion { .. }, Some(capture), Some(last))
			if !capture.in_code && last.kind == StepKind::Value && last.record.returned =>
		{
			last.record.waiting.map(|(span, _)| span).or(raised)
		}
		// Code waits for a sum at its right operand, whichever it was at.
		(_, Some(capture), Some(last))
			if is_sum
				&& !last.record.returned
				&& last
					.record
					.waiting
					.is_some_and(|(at, _)| at == capture.span) =>
		{
			last.waiting_for = raised.and_then(|span| explainer.files.locate(span));
			raised
		}
		_ => raised,
	};
	// A selection from a value that is not a set is raised at the name of the
	// attribute, which the operands are found from. It is shown whole.
	let selection = raised.and_then(|span| match inner.kind {
		ErrorKind::TypeError { .. } => origins::selection_of(&error.source, span),
		ErrorKind::InfiniteRecursion { .. } => origins::waited_selection(&error.source, span),
		_ => None,
	});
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
	let Named {
		definitions,
		candidates,
		without_value,
		files: named_files,
		unknown: unlocated,
	} = named_definitions(&explainer, &info.message, raised_at.as_ref(), &steps);
	unknown.extend(unlocated);
	let found_any = !definitions.is_empty()
		|| !candidates.is_empty()
		|| without_value.as_ref().is_some_and(|option| {
			option
				.declarations
				.iter()
				.chain(&option.definitions)
				.any(|location| location.origin == Origin::User)
		});
	let (mut operands, more_operands) = match raised {
		Some(raised) if raised_at.is_some() && concerns_operands(&inner.kind) => {
			let option = steps
				.iter()
				.rev()
				.filter(|step| step.kind == StepKind::Context)
				.find_map(|step| quoted(&step.name, "while evaluating the option `").next())
				.map(syntax::option_path);
			let situation = Situation {
				files: &explainer.files,
				environment: capture
					.as_ref()
					.map(|capture| Environment::new(capture, &error.source))
					.unwrap_or_default(),
				option,
			};
			origins::operands(&situation, raised, is_sum, &inner.kind)
		}
		_ => (vec![], 0),
	};
	let computed_last = computed_last
		.filter(|last| last.origin == Origin::User)
		.filter(|last| {
			// What is shown already is not repeated.
			let mut shown = operands
				.iter()
				.flat_map(|operand| operand.through.iter().chain(&operand.set_at));
			// An expression that the failing operation is a part of gave no value
			// in this call.
			let failed = raised_at
				.as_ref()
				.is_some_and(|raised| last.span.0.contains(raised.span.0));
			if failed || shown.any(|location| location.span == last.span) {
				return false;
			}
			let Some(raised) = raised_at
				.as_ref()
				.filter(|raised| raised.span.0.contains(last.span.0))
			else {
				return true;
			};
			// An argument within the call that failed can be long, and the
			// value be that of a small part of it.
			syntax::in_argument(&error.source, raised.span.0, last.span.0)
				&& !operands
					.iter()
					.any(|operand| operand.expression == last.expression)
		});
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
		if touches(&explainer) || named || found_any || !named_files.is_empty() {
			break;
		}
		explainer.own.push(origin);
	}
	if explainer.own.len() > 1 && !steps.is_empty() {
		unknown.push(
			"none of the recorded steps is in your files, so the code of others is shown in full"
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
	let compiled = !matches!(
		inner.kind,
		ErrorKind::ParseErrors(_)
			| ErrorKind::ImportParseError { .. }
			| ErrorKind::ImportCompilerError { .. }
			| ErrorKind::UnknownStaticVariable(_)
			| ErrorKind::DuplicateDefinition { .. }
			| ErrorKind::DynamicKeyInScope(_)
			| ErrorKind::VariableAlreadyDefined(..)
	);
	if !compiled {
		unknown.push(
			if steps.is_empty() {
				"the code did not compile, so no value was being computed and there is no chain"
			} else {
				"the file with the error did not compile, so none of its values was being computed, and the chain ends where it was imported"
			}
			.into(),
		);
	}
	match &capture {
		None if !compiled => {}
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
		&& !found_any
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
				.position(|step| step.record.id.is_some() && step.record.id == capture.repeated)
				.or_else(|| {
					// A value the evaluator computes itself has no identity
					// here. It is one of those being computed, so it is the
					// one written at the position it repeats, if that is one.
					let at = super::files::SpanKey(error.source.original_span((*suspended_at)?));
					let mut written = steps.iter().enumerate().filter(|(_, step)| {
						step.kind == StepKind::Value
							&& step.written.as_ref().map(|written| written.span) == Some(at)
					});
					let (index, step) = written.next()?;
					(written.next().is_none() && step.record.id.is_none()).then_some(index)
				});
			let parts = first.map(|first| {
				let (before, steps) = steps.split_at(first);
				(before.to_vec(), steps.to_vec())
			});
			if parts.is_none() {
				unknown.push(
					if steps.is_empty() {
						"the evaluator found the recursion before it computed any value, so there is no recorded cycle"
					} else {
						"the value that needs itself is not among the recorded steps, so it is not known which of them the cycle consists of"
					}
					.into(),
				);
			}
			parts.map(|(before, steps)| {
				let (steps, complete, own_complete) =
					explainer.complete(steps, Environment::new(capture, &error.source), Some(capture.span));
				if !own_complete {
					unknown.push(
						"not all names between the steps of the cycle could be followed, so it can have more steps than are shown: those of names that only stand for another value, as `b` in `b = c;`"
							.into(),
					);
				}
				let own = steps
					.iter()
					.position(|step| explainer.is_own(step.origin()));
				let mut closed = close(&steps, &raised_at);
				closed.rotate_left(own.unwrap_or(0));
				Cycle {
					complete,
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
	if more_operands > 0 && !operands.is_empty() {
		unknown.push(format!(
			"{more_operands} more of the values the failing expression used are not shown"
		));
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
		computed_last,
		definitions,
		candidates,
		without_value,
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
		&& !last.record.returned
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
