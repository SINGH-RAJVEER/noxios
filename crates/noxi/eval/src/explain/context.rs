//! Where the store dependencies of a string came from.
//!
//! A string carries its dependencies without a record of how it got them, so
//! an observer notes every operation that joins, transforms or creates such
//! strings while the evaluation runs a second time. Strings are recognised by
//! their text, since equal strings have no identity of their own. The report
//! says so where the same text was produced at more than one place.

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use bstr::ByteSlice;
use codemap::Span;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

use super::files::{Files, Location, Origin, shorten};
use super::syntax;
use crate::observer::RuntimeObserver;
use crate::opcode::{CodeIdx, Op};
use crate::syntax::ast::{self, AstNode};
use crate::value::{Builtin, Lambda, NixContextElement, NixString};
use crate::{SourceCode, Value};

/// How a value got its store dependencies.
#[derive(Clone, Debug, Serialize)]
pub struct ContextReport {
	/// `string`, `derivation`, or the type of a value with no dependencies.
	pub kind: String,
	/// The string's text, shortened, or the derivation's name.
	pub value: String,
	pub dependencies: Vec<Dependency>,
	/// Dependencies of strings this one was made from that it does not have.
	pub dropped: Vec<Dropped>,
	/// What could not be determined, and why.
	pub unknown: Vec<String>,
}

/// One store dependency of a string.
#[derive(Clone, Debug, Serialize)]
pub struct Dependency {
	/// The attribute of the derivation that carries it.
	pub attribute: Option<String>,
	/// `path` for a source, `output` for the output of a derivation, or
	/// `derivation` for a derivation with everything needed to build it.
	pub kind: &'static str,
	/// The store path, or the local path of a source not copied yet.
	pub path: String,
	pub output: Option<String>,
	/// The operations it passed through, from the value back to its source.
	pub through: Vec<Hop>,
	pub source: Source,
}

/// An operation that passed a dependency on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Hop {
	/// `interpolation`, `concatenation`, `attribute` or the builtin's name.
	pub operation: String,
	pub location: Option<Location>,
	/// The part of the expression that carried the dependency.
	pub part: Option<Location>,
	/// Your expression that led to an operation in code that is not yours.
	pub called_from: Option<Location>,
	/// How many other parts of the expression carried it as well.
	pub other_parts: usize,
	/// How many other places produced a string with the same text.
	pub other_places: usize,
}

/// Where a dependency entered the evaluation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Source {
	/// A derivation of this evaluation.
	Derivation {
		name: String,
		location: Option<Location>,
	},
	/// A local path that was copied to the store.
	Path {
		location: Option<Location>,
	},
	/// A builtin that returns a store path or adds a dependency.
	Builtin {
		name: String,
		location: Option<Location>,
	},
	Unknown {
		reason: String,
	},
}

/// A dependency a builtin removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Dropped {
	pub path: String,
	pub output: Option<String>,
	/// The builtin that returned a string without it.
	pub builtin: String,
	pub location: Option<Location>,
	pub called_from: Option<Location>,
	/// Where the dependency had come from.
	pub source: Source,
}

/// Builtins whose result does not have all dependencies of the text it was
/// made from.
const DROPPING: &[&str] = &[
	"unsafeDiscardStringContext",
	"unsafeDiscardOutputDependency",
	"hashString",
	"convertHash",
	"match",
	"split",
	"fromJSON",
	"fromTOML",
];

/// Builtins that can return a string with dependencies their arguments did
/// not have. Others, such as `getAttr`, only pass values on.
fn introduces(name: &str) -> bool {
	name.starts_with("fetch")
		|| matches!(
			name,
			"addDrvOutputDependencies"
				| "appendContext"
				| "filterSource"
				| "outputOf"
				| "path"
				| "readFile"
				| "storePath"
				| "toFile"
				| "toJSON"
				| "toXML"
				| "unsafeDiscardOutputDependency"
		)
}

/// The most operations noted.
const MAX_EVENTS: usize = 1_000_000;
/// The most operations noted for one text.
const MAX_PLACES: usize = 8;
/// The most callers noted for one operation.
const MAX_CALLERS: usize = 12;
/// The most values looked at in the arguments of one builtin.
const MAX_ARGUMENTS: usize = 256;

/// The identity of a text.
type Text = u64;

fn text_of(string: &NixString) -> Text {
	let mut hasher = DefaultHasher::new();
	string.as_bytes().hash(&mut hasher);
	hasher.finish()
}

/// A dependency, by its index in the observer.
type Element = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
	Interpolation,
	Concatenation,
	/// A path was copied to the store to become a string.
	Copy,
	Builtin(&'static str),
}

struct Input {
	/// The index of the operand, in source order.
	operand: usize,
	text: Text,
	context: Box<[Element]>,
}

struct Event {
	operation: Operation,
	site: Span,
	/// The positions of the calls that led to the operation, nearest first.
	callers: Box<[Span]>,
	inputs: Box<[Input]>,
	context: Box<[Element]>,
}

enum Awaited {
	Joined(Operation, Vec<Input>),
	Copied,
	Called(&'static str, Vec<Value>),
}

struct Pending {
	/// The frame that receives the result.
	frame: usize,
	site: Span,
	/// The number of events before the operation started.
	since: usize,
	awaited: Awaited,
}

struct Running {
	frame: usize,
	lambda: Rc<Lambda>,
	ip: usize,
}

struct Built {
	name: String,
	written: Option<Span>,
	arguments: Value,
}

/// Notes the operations on strings with store dependencies.
#[derive(Default)]
pub(crate) struct ContextObserver {
	running: Vec<Running>,
	/// Whether the innermost frame runs bytecode, rather than a builtin.
	bytecode: bool,
	pending: Vec<Pending>,
	elements: Vec<NixContextElement>,
	known: FxHashMap<NixContextElement, Element>,
	events: Vec<Event>,
	by_text: FxHashMap<Text, Vec<u32>>,
	/// The derivations created, by the path of their `.drv` file.
	built: FxHashMap<String, Built>,
	full: bool,
}

/// A value that needs no more evaluation.
pub(super) fn ready(value: &Value) -> Option<Value> {
	match value {
		Value::Thunk(thunk) => thunk.value_if_evaluated().and_then(|value| ready(&value)),
		value => Some(value.clone()),
	}
}

impl ContextObserver {
	fn context(&mut self, string: &NixString) -> Box<[Element]> {
		let Some(context) = string.context() else {
			return Box::default();
		};
		let mut found: Vec<Element> = context
			.iter()
			.map(|element| {
				if let Some(known) = self.known.get(element) {
					return *known;
				}
				let id = self.elements.len() as Element;
				self.elements.push(element.clone());
				self.known.insert(element.clone(), id);
				id
			})
			.collect();
		found.sort_unstable();
		found.into()
	}

	/// An operand, if its dependencies or their loss matter.
	fn input(&mut self, operand: usize, string: &NixString) -> Option<Input> {
		let context = self.context(string);
		let text = text_of(string);
		(!context.is_empty() || self.by_text.contains_key(&text)).then_some(Input {
			operand,
			text,
			context,
		})
	}

	/// The strings with dependencies within evaluated `values`.
	fn inputs(&mut self, values: &[Value]) -> Vec<Input> {
		let mut found = vec![];
		let mut queue: VecDeque<(usize, Value)> = values.iter().cloned().enumerate().collect();
		let mut budget = MAX_ARGUMENTS;
		while let Some((operand, value)) = queue.pop_front() {
			if budget == 0 {
				break;
			}
			budget -= 1;
			match ready(&value) {
				Some(Value::String(string)) => found.extend(self.input(operand, &string)),
				Some(Value::List(list)) => {
					queue.extend(list.iter().take(budget).map(|item| (operand, item.clone())));
				}
				Some(Value::Attrs(attrs)) => match attrs.select("outPath") {
					Some(path) => queue.push_back((operand, path.clone())),
					None => queue.extend(
						attrs
							.iter_sorted()
							.take(budget)
							.map(|(_, item)| (operand, item.clone())),
					),
				},
				_ => {}
			}
		}
		found
	}

	fn callers(&self) -> Box<[Span]> {
		let mut callers = vec![];
		let mut frames = self.running.iter().rev();
		let mut current = frames.next();
		// A deferred value is computed for whoever needs it, which says
		// nothing about where it belongs, so the walk ends there.
		while let Some(frame) = current
			&& frame.lambda.span.is_some()
			&& callers.len() < MAX_CALLERS
		{
			current = frames.next();
			if let Some(caller) = current {
				callers.push(
					caller
						.lambda
						.chunk
						.get_span(CodeIdx(caller.ip.saturating_sub(1))),
				);
			}
		}
		callers.into()
	}

	fn note(&mut self, output: &NixString, operation: Operation, site: Span, inputs: Vec<Input>) {
		if self.events.len() >= MAX_EVENTS {
			self.full = true;
			return;
		}
		let text = text_of(output);
		let context = self.context(output);
		let id = self.events.len() as u32;
		if let Some(places) = self.by_text.get(&text) {
			let repeated = places.iter().any(|&place| {
				let event = &self.events[place as usize];
				event.site == site && event.operation == operation
			});
			if repeated || places.len() >= MAX_PLACES {
				return;
			}
		}
		let callers = self.callers();
		self.by_text.entry(text).or_default().push(id);
		self.events.push(Event {
			operation,
			site,
			callers,
			inputs: inputs.into(),
			context,
		});
	}

	/// The result of the innermost pending operation, if it was for `frame`.
	fn resolve(&mut self, frame: usize, stack: &[Value]) {
		while self.pending.last().is_some_and(|last| last.frame > frame) {
			self.pending.pop();
		}
		if self.pending.last().is_none_or(|last| last.frame != frame) {
			return;
		}
		let Pending {
			site,
			since,
			awaited,
			..
		} = self.pending.pop().expect("checked above");
		let Some(result) = stack.last().and_then(ready) else {
			return;
		};
		match (awaited, result) {
			(Awaited::Joined(operation, inputs), Value::String(output)) => {
				self.note(&output, operation, site, inputs);
			}
			(Awaited::Copied, Value::String(output)) => {
				self.note(&output, Operation::Copy, site, vec![]);
			}
			(Awaited::Called("derivationStrict", mut arguments), Value::Attrs(result)) => {
				let Some(Value::String(path)) = result.select("drvPath").and_then(ready) else {
					return;
				};
				let Some(arguments) = arguments.pop() else {
					return;
				};
				let Some(Value::Attrs(attrs)) = ready(&arguments) else {
					return;
				};
				let name = match attrs.select("name").and_then(ready) {
					Some(Value::String(name)) => name.to_str_lossy().into_owned(),
					_ => String::new(),
				};
				self.built.insert(
					path.to_str_lossy().into_owned(),
					Built {
						name,
						written: attrs
							.get_attr_pos("pname")
							.or_else(|| attrs.get_attr_pos("name")),
						arguments: Value::Attrs(attrs),
					},
				);
			}
			(Awaited::Called(name, arguments), result) => {
				let outputs: Vec<NixString> = match result {
					Value::String(output) => vec![output],
					Value::List(list) if DROPPING.contains(&name) => list
						.iter()
						.filter_map(ready)
						.filter_map(|item| match item {
							Value::String(item) => Some(item),
							_ => None,
						})
						.take(MAX_ARGUMENTS)
						.collect(),
					_ => return,
				};
				for output in outputs {
					let text = text_of(&output);
					// A function the builtin called produced the text itself.
					let inside = !DROPPING.contains(&name)
						&& self.by_text.get(&text).is_some_and(|places| {
							places.iter().any(|&place| place as usize >= since)
						});
					if inside {
						continue;
					}
					let inputs = self.inputs(&arguments);
					let context = self.context(&output);
					let introduced =
						introduces(name) && (!context.is_empty() || !inputs.is_empty());
					let dropped = DROPPING.contains(&name)
						&& inputs.iter().any(|input| {
							input
								.context
								.iter()
								.any(|element| context.binary_search(element).is_err())
						});
					let passed_on = inputs.iter().any(|input| input.text == text);
					if dropped || introduced || (!inputs.is_empty() && !passed_on) {
						self.note(&output, Operation::Builtin(name), site, inputs);
					}
				}
			}
			_ => {}
		}
	}

	fn enter(&mut self, frame: usize) {
		while self
			.running
			.last()
			.is_some_and(|running| running.frame >= frame)
		{
			self.running.pop();
		}
	}

	fn expect(&mut self, site: Span, awaited: Awaited) {
		let Some(running) = self.running.last() else {
			return;
		};
		self.pending.push(Pending {
			frame: running.frame,
			site,
			since: self.events.len(),
			awaited,
		});
	}
}

impl RuntimeObserver for ContextObserver {
	fn observe_enter_bytecode_frame(&mut self, _: usize, lambda: &Rc<Lambda>, frame: usize) {
		self.enter(frame);
		self.running.push(Running {
			frame,
			lambda: lambda.clone(),
			ip: 0,
		});
		self.bytecode = true;
	}

	fn observe_enter_generator(&mut self, frame: usize, _: &str, _: &[Value]) {
		self.enter(frame);
		self.bytecode = false;
	}

	fn observe_execute_op(&mut self, ip: CodeIdx, op: &Op, stack: &[Value]) {
		let Some(running) = self.running.last_mut() else {
			return;
		};
		running.ip = ip.0;
		let frame = running.frame;
		if !self.pending.is_empty() {
			self.resolve(frame, stack);
		}
		let chunk = &self.running.last().expect("checked above").lambda.chunk;
		let site = |ip: CodeIdx| chunk.get_span(CodeIdx(ip.0.saturating_sub(1)));
		match op {
			Op::Interpolate => {
				let (count, _) = chunk.read_uvarint(ip.0);
				let site = site(ip);
				let mut inputs = vec![];
				// The first part of the string is on top.
				for (operand, value) in stack.iter().rev().take(count as usize).enumerate() {
					if let Some(Value::String(part)) = ready(value) {
						inputs.extend(self.input(operand, &part));
					}
				}
				if !inputs.is_empty() {
					self.expect(site, Awaited::Joined(Operation::Interpolation, inputs));
				}
			}
			Op::Add => {
				let site = site(ip);
				let mut inputs = vec![];
				for (operand, value) in stack.iter().rev().take(2).rev().enumerate() {
					let part = match ready(value) {
						Some(Value::Attrs(attrs)) => attrs.select("outPath").and_then(ready),
						part => part,
					};
					if let Some(Value::String(part)) = part {
						inputs.extend(self.input(operand, &part));
					}
				}
				if !inputs.is_empty() {
					self.expect(site, Awaited::Joined(Operation::Concatenation, inputs));
				}
			}
			Op::CoerceToString => {
				if let Some(Value::Path(_)) = stack.last().and_then(ready) {
					let site = site(ip);
					self.expect(site, Awaited::Copied);
				}
			}
			_ => {}
		}
	}

	fn observe_enter_builtin(&mut self, builtin: &Builtin, stack: &[Value]) {
		// A builtin called by another one returns its result out of sight.
		if !self.bytecode || !builtin.is_last_argument() {
			return;
		}
		let (Some(running), Some(last)) = (self.running.last(), stack.last()) else {
			return;
		};
		let site = running
			.lambda
			.chunk
			.get_span(CodeIdx(running.ip.saturating_sub(1)));
		let mut arguments = builtin.partials().to_vec();
		arguments.push(last.clone());
		self.expect(site, Awaited::Called(builtin.name(), arguments));
	}
}

struct Reporter {
	files: Files,
	observer: ContextObserver,
	unknown: Vec<String>,
}

/// The most operations a dependency is followed through.
const MAX_HOPS: usize = 256;

impl Reporter {
	fn locate(&self, span: Span) -> Option<Location> {
		self.files.locate(span)
	}

	/// The caller in the user's files, for an operation outside them.
	fn called_from(&self, event: &Event, location: &Option<Location>) -> Option<Location> {
		if location
			.as_ref()
			.is_some_and(|location| location.origin == Origin::User)
		{
			return None;
		}
		event
			.callers
			.iter()
			.filter_map(|&caller| self.locate(caller))
			.find(|caller| caller.origin == Origin::User)
	}

	/// The position of an operand within the expression of its operation.
	fn part(&self, event: &Event, operand: usize) -> Option<Location> {
		if matches!(event.operation, Operation::Copy | Operation::Builtin(_)) {
			return None;
		}
		let file = self
			.files
			.source
			.get_file(self.files.source.original_span(event.site));
		let range: Range<u32> = syntax::with_tree(&self.files.source, event.site, |tree, at| {
			let expr = syntax::expression_at(tree, &at)?;
			let part = if event.operation == Operation::Concatenation {
				// The position of a sum is that of its right operand.
				let mut node = expr.any();
				let sum = loop {
					if let Some(sum) = node.cast::<ast::BinOp>()
						&& sum.operator() == Some(rnix::ast::BinOpKind::Add)
					{
						break sum;
					}
					node = node.parent()?;
				};
				if operand == 0 { sum.lhs()? } else { sum.rhs()? }
			} else {
				let ast::Expr::Str(string) = expr else {
					return None;
				};
				match crate::compiler::normalized_str_parts(&string).get(operand)? {
					ast::InterpolPart::Interpolation(part) => part.expr()?,
					ast::InterpolPart::Literal(_) => return None,
				}
			};
			let range = part.text_range();
			Some(range.start().into()..range.end().into())
		})?;
		self.locate(file.span.subspan(range.start.into(), range.end.into()))
	}

	fn describe(&self, element: Element) -> (&'static str, String, Option<String>) {
		match &self.observer.elements[element as usize] {
			NixContextElement::Plain(path) => ("path", path.clone(), None),
			NixContextElement::Single { name, derivation } => {
				("output", derivation.clone(), Some(name.clone()))
			}
			NixContextElement::Derivation(path) => ("derivation", path.clone(), None),
		}
	}

	/// The source of a dependency no recorded operation accounts for.
	fn source(&self, element: Element) -> Source {
		let (kind, path, _) = self.describe(element);
		if kind != "path"
			&& let Some(built) = self.observer.built.get(&path)
		{
			return Source::Derivation {
				name: built.name.clone(),
				location: built.written.and_then(|span| self.locate(span)),
			};
		}
		Source::Unknown {
			reason: if self.observer.full {
				"the evaluation has more string operations than are recorded".into()
			} else {
				"no recorded operation of this evaluation added it".into()
			},
		}
	}

	/// Follow `element` of the string with `text` back to its source.
	fn follow(&self, element: Element, mut text: Text) -> (Vec<Hop>, Source) {
		let mut through = vec![];
		let mut seen = FxHashSet::default();
		while through.len() < MAX_HOPS {
			let carrying: Vec<u32> = self
				.observer
				.by_text
				.get(&text)
				.into_iter()
				.flatten()
				.copied()
				.filter(|&id| {
					self.observer.events[id as usize]
						.context
						.binary_search(&element)
						.is_ok()
				})
				.collect();
			let Some(&id) = carrying.last() else { break };
			if !seen.insert(id) {
				break;
			}
			let event = &self.observer.events[id as usize];
			let location = self.locate(event.site);
			let mut carriers = event
				.inputs
				.iter()
				.filter(|input| input.context.binary_search(&element).is_ok());
			let Some(input) = carriers.next() else {
				let source = match event.operation {
					Operation::Copy => Source::Path { location },
					Operation::Builtin(name) if introduces(name) => Source::Builtin {
						name: name.into(),
						location,
					},
					_ => break,
				};
				return (through, source);
			};
			through.push(Hop {
				operation: match event.operation {
					Operation::Interpolation => "interpolation".into(),
					Operation::Concatenation => "concatenation".into(),
					Operation::Copy => "copy".into(),
					Operation::Builtin(name) => format!("builtins.{name}"),
				},
				called_from: self.called_from(event, &location),
				location,
				part: self.part(event, input.operand),
				other_parts: carriers.count(),
				other_places: carrying.len() - 1,
			});
			text = input.text;
		}
		(through, self.source(element))
	}

	/// The dependencies of `string`, reached through `attribute`.
	fn string(
		&mut self,
		string: &NixString,
		attribute: Option<&str>,
		first: Option<&Hop>,
	) -> Vec<Dependency> {
		let context = self.observer.context(string);
		let text = text_of(string);
		let mut dependencies: Vec<Dependency> = context
			.iter()
			.map(|&element| {
				let (kind, path, output) = self.describe(element);
				let (through, source) = self.follow(element, text);
				Dependency {
					attribute: attribute.map(str::to_owned),
					kind,
					path,
					output,
					through: first.cloned().into_iter().chain(through).collect(),
					source,
				}
			})
			.collect();
		dependencies.sort_by(|a, b| (&a.path, &a.output).cmp(&(&b.path, &b.output)));
		dependencies
	}

	/// The dependencies lost on the way to the string with `text`, which has
	/// those in `kept`.
	fn dropped(&self, text: Text, kept: &[Element]) -> Vec<Dropped> {
		let mut found: Vec<Dropped> = vec![];
		let mut seen = FxHashSet::from_iter([text]);
		let mut queue = VecDeque::from([text]);
		while let Some(text) = queue.pop_front() {
			if seen.len() > MAX_HOPS * MAX_PLACES {
				break;
			}
			for &id in self.observer.by_text.get(&text).into_iter().flatten() {
				let event = &self.observer.events[id as usize];
				for input in &event.inputs {
					if seen.insert(input.text) {
						queue.push_back(input.text);
					}
					let Operation::Builtin(name) = event.operation else {
						continue;
					};
					if !DROPPING.contains(&name) {
						continue;
					}
					for &element in &input.context {
						if event.context.binary_search(&element).is_ok()
							|| kept.binary_search(&element).is_ok()
						{
							continue;
						}
						let (_, path, output) = self.describe(element);
						let location = self.locate(event.site);
						let dropped = Dropped {
							path,
							output,
							builtin: name.into(),
							called_from: self.called_from(event, &location),
							location,
							source: self.follow(element, input.text).1,
						};
						if !found.contains(&dropped) {
							found.push(dropped);
						}
					}
				}
			}
		}
		found
	}

	/// The dependencies of the arguments of a derivation.
	fn derivation(&mut self, arguments: &Value) -> (Vec<Dependency>, Vec<Dropped>) {
		let Value::Attrs(attrs) = arguments else {
			return (vec![], vec![]);
		};
		let mut dependencies: Vec<Dependency> = vec![];
		let mut dropped: Vec<Dropped> = vec![];
		for (name, value) in attrs.iter_sorted() {
			let name = name.to_str_lossy();
			let location = attrs
				.get_attr_pos(name.as_ref())
				.and_then(|span| self.locate(span));
			let hop = Hop {
				operation: "attribute".into(),
				location,
				part: None,
				called_from: None,
				other_parts: 0,
				other_places: 0,
			};
			let mut queue = VecDeque::from([value.clone()]);
			let mut budget = MAX_ARGUMENTS * 16;
			while let Some(value) = queue.pop_front() {
				if budget == 0 {
					self.unknown.push(format!(
						"the attribute `{name}` has more values than are looked at"
					));
					break;
				}
				budget -= 1;
				let found = match ready(&value) {
					Some(Value::String(string)) => {
						let kept = self.observer.context(&string);
						for lost in self.dropped(text_of(&string), &kept) {
							if !dropped.contains(&lost) {
								dropped.push(lost);
							}
						}
						self.string(&string, Some(&name), Some(&hop))
					}
					Some(Value::Path(path)) => vec![Dependency {
						attribute: Some(name.to_string()),
						kind: "path",
						path: path.display().to_string(),
						output: None,
						through: vec![],
						source: Source::Path {
							location: hop.location.clone(),
						},
					}],
					Some(Value::List(list)) => {
						queue.extend(list.iter().cloned());
						continue;
					}
					Some(Value::Attrs(set)) => {
						match set.select("outPath") {
							Some(path) => queue.push_back(path.clone()),
							None => queue.extend(set.iter_sorted().map(|(_, item)| item.clone())),
						}
						continue;
					}
					_ => continue,
				};
				for dependency in found {
					let known = dependencies.iter().any(|known| {
						known.attribute == dependency.attribute
							&& known.path == dependency.path
							&& known.output == dependency.output
					});
					if !known {
						dependencies.push(dependency);
					}
				}
			}
		}
		// What the user wrote comes before what the package builder added.
		let own = |location: &Option<Location>| {
			location
				.as_ref()
				.is_some_and(|location| location.origin == Origin::User)
		};
		dependencies.sort_by_key(|dependency| {
			let source = match &dependency.source {
				Source::Derivation { location, .. }
				| Source::Path { location }
				| Source::Builtin { location, .. } => own(location),
				Source::Unknown { .. } => false,
			};
			let through = dependency
				.through
				.iter()
				.any(|hop| own(&hop.location) || own(&hop.called_from));
			!(source || through)
		});
		(dependencies, dropped)
	}
}

pub(super) fn report(
	source: &SourceCode,
	observer: ContextObserver,
	value: &Value,
	loaded: Vec<Arc<codemap::File>>,
) -> ContextReport {
	let mut reporter = Reporter {
		files: Files::new(source.clone(), loaded),
		observer,
		unknown: vec![],
	};
	let value = ready(value).unwrap_or(Value::Null);
	let (kind, shown, dependencies, dropped) = match &value {
		Value::String(string) => {
			let kept = reporter.observer.context(string);
			let dependencies = reporter.string(string, None, None);
			let dropped = reporter.dropped(text_of(string), &kept);
			(
				"string".to_owned(),
				shorten(&string.to_str_lossy()),
				dependencies,
				dropped,
			)
		}
		Value::Attrs(attrs) => {
			let path = match attrs.select("drvPath").and_then(ready) {
				Some(Value::String(path)) => Some(path.to_str_lossy().into_owned()),
				_ => None,
			};
			let built = path
				.as_ref()
				.and_then(|path| reporter.observer.built.get(path))
				.map(|built| (built.name.clone(), built.arguments.clone()));
			match (path, built) {
				(_, Some((name, arguments))) => {
					let (dependencies, dropped) = reporter.derivation(&arguments);
					("derivation".to_owned(), name, dependencies, dropped)
				}
				(Some(path), None) => {
					reporter.unknown.push(
						"this evaluation did not create the derivation, so the origins of its dependencies are not known"
							.into(),
					);
					("derivation".to_owned(), path, vec![], vec![])
				}
				(None, None) => ("set".to_owned(), String::new(), vec![], vec![]),
			}
		}
		value => (value.type_of().to_owned(), String::new(), vec![], vec![]),
	};
	ContextReport {
		kind,
		value: shown,
		dependencies,
		dropped,
		unknown: reporter.unknown,
	}
}
