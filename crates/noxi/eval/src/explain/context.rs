//! Where the store dependencies of a string came from.
//!
//! A string carries its dependencies without a record of how it got them, so
//! an observer notes every operation that joins, transforms or creates such
//! strings while the evaluation runs a second time. Strings with dependencies
//! are recognised by their text and dependencies, since equal strings have
//! no identity of their own. The report says so where the same text was
//! produced at more than one place. Strings without dependencies are told
//! apart by their addresses, for which short ones are not shared while the
//! observer watches.

use std::collections::VecDeque;
use std::hash::Hasher;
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
use crate::opcode::{CodeIdx, ConstantIdx, Op};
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
	/// `None` if they could not be followed.
	pub dependencies: Option<Vec<Dependency>>,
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
	/// Whether it passed through others before those that are not recorded.
	pub incomplete: bool,
	/// How many more operations than those of `through` it passed.
	pub omitted: usize,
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
	/// How many other operations, at another place or with other operands,
	/// produced a string with the same text. Any of them can be the one meant.
	pub other_places: usize,
	/// Whether more operations than `other_places` did, which were not counted.
	pub more_places: bool,
	/// Whether the text is the same without this operation, so that the value
	/// need not have passed through it.
	pub unchanged: bool,
}

/// How many other operations can be the one that is shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Others {
	/// As those of a [`Hop`].
	pub other_places: usize,
	pub more_places: bool,
}

/// Where a dependency entered the evaluation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Source {
	/// A derivation of this evaluation.
	Derivation {
		name: String,
		location: Option<Location>,
		/// The other places where the same derivation was named.
		#[serde(flatten)]
		others: Others,
	},
	/// A local path that was copied to the store.
	Path {
		location: Option<Location>,
		#[serde(flatten)]
		others: Others,
	},
	/// A builtin that returns a store path or adds a dependency.
	Builtin {
		name: String,
		location: Option<Location>,
		#[serde(flatten)]
		others: Others,
	},
	Unknown {
		reason: String,
	},
}

/// A dependency a builtin removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Dropped {
	/// As that of a [`Dependency`].
	pub kind: &'static str,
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

/// Builtins that make their result from the text of their arguments alone,
/// so that one with the text of an argument is a copy of it. Others can call
/// a function or read a file that gives another string with that text.
fn copies(name: &str) -> bool {
	DROPPING.contains(&name)
		|| matches!(
			name,
			"baseNameOf"
				| "concatStringsSep"
				| "dirOf"
				| "replaceStrings"
				| "substring"
				| "toString"
		)
}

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
/// The most values followed in the arguments of one builtin.
const MAX_ARGUMENTS: usize = 256;
/// The most values among which one that a builtin returned, or that matters
/// but is not followed, is looked for.
const MAX_RETURNED: usize = 4096;
/// The most places kept where one derivation was named.
const MAX_NAMED: usize = 8;

/// The identity of a text.
type Text = u64;

/// The longest text identified by all of its bytes. A longer one, which
/// building a string piece by piece makes again at every step, is
/// identified by its length and a sample of its bytes, so that following it
/// costs the same at every step.
const SAMPLED_TEXT: usize = 4096;
/// The bytes taken from each end of a longer text, and spread over it.
const SAMPLE: usize = 1024;

fn text_of(string: &NixString) -> Text {
	let bytes = string.as_bytes();
	let mut hasher = rustc_hash::FxHasher::default();
	hasher.write_usize(bytes.len());
	if bytes.len() <= SAMPLED_TEXT {
		hasher.write(bytes);
	} else {
		hasher.write(&bytes[..SAMPLE]);
		hasher.write(&bytes[bytes.len() - SAMPLE..]);
		let spread: Vec<u8> = bytes
			.iter()
			.step_by(bytes.len() / SAMPLE)
			.copied()
			.collect();
		hasher.write(&spread);
	}
	hasher.finish()
}

/// How a string is told from others with the same text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Identity {
	/// By its dependencies.
	Context,
	/// By the address of its allocation. A string without dependencies is
	/// shared rather than copied, so this is the string itself.
	Address(usize),
}

fn identity(string: &NixString, context: &[Element]) -> Identity {
	if !context.is_empty() {
		Identity::Context
	} else {
		Identity::Address(string.address())
	}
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

#[derive(Clone)]
struct Input {
	/// The index of the operand, in source order.
	operand: usize,
	text: Text,
	identity: Identity,
	/// The event that produced it, for a string without dependencies.
	made_by: Option<u32>,
	context: Box<[Element]>,
}

impl Input {
	/// Whether an operation could not tell this operand from `other`, down to
	/// what they were made from.
	fn equals(&self, other: &Input) -> bool {
		self.operand == other.operand
			&& self.text == other.text
			&& self.made_by == other.made_by
			&& self.context == other.context
	}
}

/// An operand that has no text yet when it is joined to another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unread {
	/// The operand with this index is a path, which is copied to the store.
	Path(usize),
	/// One is a set with a function that gives its text.
	Set,
}

struct Event {
	operation: Operation,
	site: Span,
	unread: Option<Unread>,
	/// Whether an argument that is not among the inputs can matter.
	truncated: bool,
	/// The positions of the calls that led to the operation, nearest first.
	callers: Box<[Span]>,
	inputs: Box<[Input]>,
	context: Box<[Element]>,
	length: usize,
	/// Whether the same operation at the same place ran again later on equal
	/// operands, with other callers, which are not noted.
	repeated: bool,
}

impl Event {
	/// Whether `other` gave its result from equal operands.
	fn same_inputs(&self, other: &[Input]) -> bool {
		self.inputs.len() == other.len() && self.inputs.iter().zip(other).all(|(a, b)| a.equals(b))
	}

	/// Whether this is a builtin that left out dependencies of its input.
	fn drops(&self) -> bool {
		matches!(self.operation, Operation::Builtin(name) if DROPPING.contains(&name))
			&& self.inputs.iter().any(|input| {
				input
					.context
					.iter()
					.any(|element| self.context.binary_search(element).is_err())
			})
	}
}

enum Awaited {
	Joined(Operation, Vec<Input>, Option<Unread>),
	/// A value is coerced to a string, which copies a path to the store and
	/// a deferred string in memory.
	Coerced(Value),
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
	/// The other positions where the same derivation was named.
	elsewhere: Vec<Span>,
	/// The texts of its paths, as its attributes have them.
	paths: Vec<Text>,
	/// Kept only for the derivation the report is about.
	arguments: Option<Value>,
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
	/// The event that produced the string at an address, for strings
	/// without dependencies.
	by_address: FxHashMap<usize, u32>,
	/// Those strings, kept so that their addresses are not reused by others.
	pinned: Vec<NixString>,
	/// Texts produced at more places than are noted.
	crowded: FxHashSet<Text>,
	/// The addresses of the strings written in the source, and those strings.
	literals: FxHashMap<usize, NixString>,
	/// Texts that a builtin which left out dependencies produced.
	stripped: FxHashSet<Text>,
	/// The lengths of strings without dependencies that operations produced.
	/// Only a string of such a length can be one of them, so others are not
	/// looked at further.
	plain_lengths: FxHashSet<usize>,
	/// The derivations created, by the path of their `.drv` file.
	built: FxHashMap<String, Built>,
	/// The `.drv` path of the derivation the report is about.
	target: Option<String>,
	/// The `.drv` path and arguments of the last derivation created, which
	/// is the one an evaluation of a derivation ends with, should that not
	/// be the target.
	latest: Option<(String, Value)>,
	full: bool,
}

/// A value that needs no more evaluation.
pub(super) fn ready(value: &Value) -> Option<Value> {
	match value {
		Value::Thunk(thunk) => thunk.value_if_evaluated().and_then(|value| ready(&value)),
		value => Some(value.clone()),
	}
}

/// The string a value that needs no more evaluation is, read in place: a
/// string with dependencies is copied whole when it is cloned.
fn with_string<T>(value: &Value, read: impl FnOnce(&NixString) -> T) -> Option<T> {
	match value {
		Value::String(string) => Some(read(string)),
		Value::Thunk(thunk) if thunk.is_evaluated() => with_string(&thunk.value(), read),
		_ => None,
	}
}

/// Whether a value coerced to a string is a path, or a set that stands for one.
fn is_path(value: &Value) -> bool {
	match value {
		Value::Path(_) => true,
		Value::Attrs(set) if set.select("__toString").is_none() => {
			set.select("outPath").is_some_and(is_path)
		}
		Value::Thunk(thunk) if thunk.is_evaluated() => is_path(&thunk.value()),
		_ => false,
	}
}

/// Whether a value is a set with a function that gives its text.
fn has_function(value: &Value) -> bool {
	match value {
		Value::Attrs(set) => set.select("__toString").is_some(),
		Value::Thunk(thunk) if thunk.is_evaluated() => has_function(&thunk.value()),
		_ => false,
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

	/// The observer for an evaluation of the derivation at `target`, or of
	/// a string.
	pub(crate) fn new(target: Option<String>) -> Self {
		Self {
			target,
			..Self::default()
		}
	}

	/// The events that can have produced the string with `text`, `identity`
	/// and `context`. For one without dependencies that is the one that did.
	fn produced(&self, text: Text, identity: Identity, context: &[Element]) -> Vec<u32> {
		match identity {
			Identity::Address(address) => {
				self.by_address.get(&address).copied().into_iter().collect()
			}
			Identity::Context => self
				.by_text
				.get(&text)
				.into_iter()
				.flatten()
				.copied()
				.filter(|&id| *self.events[id as usize].context == *context)
				.collect(),
		}
	}

	/// Whether the string is one written in the source.
	fn is_literal(&self, identity: Identity) -> bool {
		matches!(identity, Identity::Address(address) if self.literals.contains_key(&address))
	}

	/// Note that the event `id` produced `output`.
	fn pin(&mut self, id: u32, output: &NixString, identity: Identity) {
		let Identity::Address(address) = identity else {
			return;
		};
		if self.by_address.contains_key(&address) {
			return;
		}
		if self.pinned.len() >= MAX_EVENTS {
			self.full = true;
			return;
		}
		self.by_address.insert(address, id);
		self.pinned.push(output.clone());
		self.plain_lengths.insert(output.as_bytes().len());
	}

	/// Note that `copy` is the string at `address` in another place.
	fn copied(&mut self, address: usize, copy: &NixString) {
		if !copy.has_context()
			&& let Some(&id) = self.by_address.get(&address)
		{
			self.pin(id, copy, identity(copy, &[]));
		}
	}

	/// An operand, if its dependencies or their loss matter: if it has
	/// dependencies, or was produced by an operation that is noted, or has
	/// the text of a string that lost some and can be that string.
	fn input(&mut self, operand: usize, string: &NixString) -> Option<Input> {
		let context = self.context(string);
		let length = string.as_bytes().len();
		if context.is_empty() && !self.plain_lengths.contains(&length) {
			return None;
		}
		let identity = identity(string, &context);
		let text = text_of(string);
		let made_by = match identity {
			Identity::Address(address) => self.by_address.get(&address).copied(),
			Identity::Context => None,
		};
		let stripped = || self.stripped.contains(&text) && !self.is_literal(identity);
		(!context.is_empty() || made_by.is_some() || stripped()).then_some(Input {
			operand,
			text,
			identity,
			made_by,
			context,
		})
	}

	/// The strings with dependencies within evaluated `values`, and whether
	/// there can be more than those.
	fn inputs(&mut self, values: &[Value]) -> (Vec<Input>, bool) {
		let mut found = vec![];
		let mut truncated = false;
		let mut queue: VecDeque<(usize, Value)> = values.iter().cloned().enumerate().collect();
		let mut read = 0;
		while let Some((operand, value)) = queue.pop_front() {
			if read == MAX_RETURNED {
				return (found, true);
			}
			read += 1;
			// One more than can be read tells that some are left.
			let left = MAX_RETURNED - read + 1;
			if read > MAX_ARGUMENTS
				&& let Some(matters) = with_string(&value, |string| {
					string.has_context() || self.plain_lengths.contains(&string.as_bytes().len())
				}) {
				truncated |= matters;
				continue;
			}
			match ready(&value) {
				Some(Value::String(string)) => found.extend(self.input(operand, &string)),
				Some(Value::List(list)) => {
					queue.extend(list.iter().take(left).map(|item| (operand, item.clone())));
				}
				Some(Value::Attrs(attrs)) => match attrs.select("outPath") {
					Some(path) => queue.push_back((operand, path.clone())),
					None => queue.extend(
						attrs
							.iter_sorted()
							.take(left)
							.map(|(_, item)| (operand, item.clone())),
					),
				},
				_ => {}
			}
		}
		(found, truncated)
	}

	/// Whether `output`, which has no dependencies, is one of the strings
	/// within evaluated `values`, which a builtin such as `seq` returned.
	fn returned(values: &[Value], output: &NixString) -> bool {
		let mut queue: VecDeque<Value> = values.iter().cloned().collect();
		let mut budget = MAX_RETURNED;
		while let Some(value) = queue.pop_front() {
			if budget == 0 {
				break;
			}
			budget -= 1;
			match ready(&value) {
				Some(Value::String(string)) if string.address() == output.address() => return true,
				Some(Value::List(list)) => queue.extend(list.iter().take(budget).cloned()),
				Some(Value::Attrs(attrs)) => {
					queue.extend(
						attrs
							.iter_sorted()
							.take(budget)
							.map(|(_, item)| item.clone()),
					);
				}
				_ => {}
			}
		}
		false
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

	fn note(
		&mut self,
		output: &NixString,
		operation: Operation,
		site: Span,
		inputs: Vec<Input>,
		unread: Option<Unread>,
		truncated: bool,
	) {
		if self.events.len() >= MAX_EVENTS {
			self.full = true;
			return;
		}
		let text = text_of(output);
		let context = self.context(output);
		let identity = identity(output, &context);
		let id = self.events.len() as u32;
		if let Some(places) = self.by_text.get(&text) {
			let repeated = places.iter().copied().find(|&place| {
				let event = &self.events[place as usize];
				event.site == site
					&& event.operation == operation
					&& *event.context == *context
					&& event.unread == unread
					&& event.truncated == truncated
					&& event.same_inputs(&inputs)
			});
			if let Some(place) = repeated {
				self.events[place as usize].repeated = true;
				self.pin(place, output, identity);
				return;
			}
			if places.len() >= MAX_PLACES {
				self.crowded.insert(text);
				// One without dependencies is still found by its address.
				if identity == Identity::Context {
					return;
				}
			}
		}
		self.pin(id, output, identity);
		let callers = self.callers();
		let places = self.by_text.entry(text).or_default();
		if places.len() < MAX_PLACES {
			places.push(id);
		}
		let event = Event {
			operation,
			site,
			unread,
			truncated,
			callers,
			inputs: inputs.into(),
			context,
			length: output.as_bytes().len(),
			repeated: false,
		};
		if event.drops() {
			self.stripped.insert(text);
			self.plain_lengths.insert(event.length);
		}
		self.events.push(event);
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
		let Some(last) = stack.last() else {
			return;
		};
		let awaited = match awaited {
			Awaited::Joined(operation, inputs, unread) => {
				with_string(last, |output| {
					if !inputs.is_empty() || output.has_context() {
						self.note(output, operation, site, inputs, unread, false);
					}
				});
				return;
			}
			Awaited::Coerced(value) => {
				with_string(last, |output| {
					if let Some(address) = with_string(&value, NixString::address) {
						self.copied(address, output);
					} else if is_path(&value) {
						self.note(output, Operation::Copy, site, vec![], None, false);
					}
				});
				return;
			}
			awaited => awaited,
		};
		let Some(result) = ready(last) else {
			return;
		};
		match (awaited, result) {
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
				let path = path.to_str_lossy().into_owned();
				let target = self.target.as_ref() == Some(&path);
				self.latest = Some((path.clone(), Value::Attrs(attrs.clone())));
				let written = attrs
					.get_attr_pos("pname")
					.or_else(|| attrs.get_attr_pos("name"));
				let mut elsewhere = vec![];
				if let Some(known) = self.built.remove(&path) {
					elsewhere = known.elsewhere;
					elsewhere.extend(known.written);
					elsewhere.retain(|other| Some(*other) != written);
					let mut seen = vec![];
					elsewhere.retain(|other| {
						let new = !seen.contains(other);
						seen.push(*other);
						new
					});
					elsewhere.truncate(MAX_NAMED);
				}
				let paths = result
					.iter_sorted()
					.filter_map(|(_, path)| with_string(path, text_of))
					.collect();
				self.built.insert(
					path,
					Built {
						name,
						written,
						elsewhere,
						paths,
						arguments: target.then_some(Value::Attrs(attrs)),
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
				let (given, truncated) = self.inputs(&arguments);
				if truncated && !copies(name) && !introduces(name) {
					// Such a builtin passes on values, and which one it was
					// is not known. That one is recorded where it was made.
					return;
				}
				for output in outputs {
					let context = self.context(&output);
					let inputs = given.clone();
					if inputs.is_empty() && context.is_empty() && !truncated {
						continue;
					}
					let text = text_of(&output);
					// A function the builtin called produced the string itself.
					// A builtin that adds dependencies is noted anyway, as
					// the string it returns has them from it.
					let identity = identity(&output, &context);
					let inside = !DROPPING.contains(&name)
						&& !introduces(name)
						&& self
							.produced(text, identity, &context)
							.iter()
							.any(|&place| {
								// An operation that ran again keeps its first event.
								place as usize >= since || identity != Identity::Context
							});
					if inside || !output.has_context() && Self::returned(&arguments, &output) {
						continue;
					}
					let introduced = introduces(name)
						&& (!context.is_empty() || !inputs.is_empty() || truncated);
					let dropped = DROPPING.contains(&name)
						&& inputs.iter().any(|input| {
							input
								.context
								.iter()
								.any(|element| context.binary_search(element).is_err())
						});
					let same: FxHashSet<Identity> = inputs
						.iter()
						.filter(|input| input.text == text)
						.map(|input| input.identity)
						.collect();
					let passed_on = !same.is_empty();
					// A copy of the only argument with its text.
					if copies(name)
						&& same.len() == 1
						&& let Some(&Identity::Address(address)) = same.iter().next()
					{
						self.copied(address, &output);
					}
					if dropped || introduced || ((!inputs.is_empty() || truncated) && !passed_on) {
						self.note(
							&output,
							Operation::Builtin(name),
							site,
							inputs,
							None,
							truncated,
						);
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
					if let Some(input) = with_string(value, |part| self.input(operand, part)) {
						inputs.extend(input);
					}
				}
				if !inputs.is_empty() {
					self.expect(
						site,
						Awaited::Joined(Operation::Interpolation, inputs, None),
					);
				}
			}
			Op::Add => {
				let site = site(ip);
				let mut inputs = vec![];
				let mut unread = None;
				for (operand, value) in stack.iter().rev().take(2).rev().enumerate() {
					if is_path(value) {
						unread = Some(Unread::Path(operand));
					} else if has_function(value) {
						unread = Some(Unread::Set);
						continue;
					}
					let found = with_string(value, |part| self.input(operand, part));
					let found = match found {
						Some(found) => found,
						// A derivation is added as its `outPath`.
						None => match ready(value) {
							Some(Value::Attrs(attrs)) => attrs
								.select("outPath")
								.and_then(|path| {
									with_string(path, |part| self.input(operand, part))
								})
								.flatten(),
							_ => None,
						},
					};
					inputs.extend(found);
				}
				if !inputs.is_empty() || unread.is_some() {
					self.expect(
						site,
						Awaited::Joined(Operation::Concatenation, inputs, unread),
					);
				}
			}
			Op::Constant => {
				let (index, _) = chunk.read_uvarint(ip.0);
				if let Some(Value::String(text)) = chunk.get_constant(ConstantIdx(index as usize))
					&& !self.literals.contains_key(&text.address())
				{
					let text = text.clone();
					self.literals.insert(text.address(), text);
				}
			}
			Op::CoerceToString => {
				if let Some(value @ (Value::Path(_) | Value::Thunk(_) | Value::Attrs(_))) =
					stack.last()
				{
					let site = site(ip);
					self.expect(site, Awaited::Coerced(value.clone()));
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
	/// Whether a string with dependencies was followed by a sample of its
	/// text.
	sampled: std::cell::Cell<bool>,
}

/// The most operations a dependency is shown to pass through.
const MAX_HOPS: usize = 256;
/// The most that it is followed through.
const MAX_FOLLOWED: usize = 16384;

/// The way of a dependency to its source.
struct Followed {
	through: Vec<Hop>,
	/// The number of operations after those of `through`.
	omitted: usize,
	/// Whether operations in between are missing.
	incomplete: bool,
	source: Source,
}

impl Reporter {
	fn locate(&self, span: Span) -> Option<Location> {
		self.files.locate(span)
	}

	/// The caller in the user's files, for an operation outside them. Not
	/// known for an operation that ran again for other callers.
	fn called_from(&self, event: &Event, location: &Option<Location>) -> Option<Location> {
		if event.repeated
			|| location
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

	/// The source of a dependency of the string with `text`, which no recorded
	/// operation is known to have given it. `at` is the operation that did
	/// without having it from an operand. Also whether that string is not one
	/// that the source has itself, so that operations are missing in between.
	fn source(&self, element: Element, text: Text, at: Option<&Event>) -> (Source, bool) {
		let (kind, path, _) = self.describe(element);
		if kind != "path"
			&& let Some(built) = self.observer.built.get(&path)
		{
			let source = Source::Derivation {
				name: built.name.clone(),
				location: built.written.and_then(|span| self.locate(span)),
				others: Others {
					other_places: built.elsewhere.len(),
					more_places: built.elsewhere.len() == MAX_NAMED,
				},
			};
			return (source, at.is_some() || !built.paths.contains(&text));
		}
		let reason = match at {
			Some(event) if event.truncated => {
				"an operation on the way was given more values than are looked at, and any of them can have had it"
			}
			Some(event) if event.unread == Some(Unread::Set) => {
				"it is from the `__toString` of a set, which is not followed"
			}
			_ if self.observer.crowded.contains(&text) => {
				"more operations produced the text that carried it than are recorded"
			}
			_ if self.observer.full => {
				"the evaluation has more string operations than are recorded"
			}
			_ => {
				let adds = |event: &Event| {
					let has = |context: &[Element]| context.binary_search(&element).is_ok();
					has(&event.context) && !event.inputs.iter().any(|input| has(&input.context))
				};
				if self.observer.events.iter().any(adds) {
					"it was added by an operation that is recorded, but not all of those that led from there are"
				} else {
					"no recorded operation of this evaluation added it"
				}
			}
		};
		let source = Source::Unknown {
			reason: reason.into(),
		};
		(source, false)
	}

	/// The recorded operations that the expression at `span` itself is, if it
	/// is one, among the events `ids`.
	fn made_there(&self, span: Span, ids: &[u32]) -> Vec<u32> {
		let source = &self.files.source;
		let span = source.original_span(span);
		let file = source.get_file(span);
		let found = syntax::with_tree(source, span, |tree, at| {
			let mut expr = syntax::expression_at(tree, &at)?;
			while let ast::Expr::Paren(paren) = expr {
				expr = paren.expr()?;
			}
			let (operation, node) = match expr {
				ast::Expr::Str(_) => (Some(Operation::Interpolation), expr.any()),
				ast::Expr::BinOp(sum) if sum.operator() == Some(rnix::ast::BinOpKind::Add) => {
					(Some(Operation::Concatenation), sum.rhs()?.any())
				}
				ast::Expr::Apply(_) => (None, expr.any()),
				ast::Expr::PathRel(_) | ast::Expr::PathAbs(_) | ast::Expr::PathHome(_) => {
					// It is copied by the interpolation around it.
					(Some(Operation::Copy), expr.any().parent()?)
				}
				_ => return None,
			};
			let range = node.text_range();
			Some((operation, u32::from(range.start())..u32::from(range.end())))
		});
		let Some((operation, range)) = found else {
			return vec![];
		};
		let site = file.span.subspan(range.start.into(), range.end.into());
		ids.iter()
			.copied()
			.filter(|&id| {
				let event = &self.observer.events[id as usize];
				source.original_span(event.site) == site
					&& match operation {
						Some(operation) => event.operation == operation,
						None => matches!(event.operation, Operation::Builtin(_)),
					}
			})
			.collect()
	}

	/// The value that the attribute at `position` is bound to.
	fn bound_at(&self, position: Span) -> Option<Span> {
		let source = &self.files.source;
		let position = source.original_span(position);
		let file = source.get_file(position);
		let range = syntax::with_tree(source, position, |tree, at| {
			let binding = syntax::binding_around(tree, &at)?;
			let name = binding.attrpath()?.attrs().last()?.any().text_range();
			(u32::from(name.start()) == at.start && u32::from(name.end()) == at.end)
				.then(|| binding.value())?
				.map(|value| value.any().text_range())
		})?;
		Some(file.span.subspan(
			u32::from(range.start()).into(),
			u32::from(range.end()).into(),
		))
	}

	/// Follow `element` of a string back to its source: the string with `text`
	/// and `context`, which is the value of the expression at `written` if that
	/// is known.
	///
	/// An operation is only looked for among those before the one that used its
	/// result. Several can have given the same text. Then the last of them is
	/// shown, with the number of the others that are not on the way as well.
	fn follow(
		&self,
		element: Element,
		mut text: Text,
		context: &[Element],
		mut written: Option<Span>,
	) -> Followed {
		let mut through: Vec<Hop> = vec![];
		let mut context: Box<[Element]> = context.into();
		let mut before = u32::MAX;
		// The operations on the way, and those that each hop, and at the end
		// the source, can be as well.
		let mut path: FxHashSet<u32> = FxHashSet::default();
		let mut omitted = 0;
		let mut possible: Vec<Vec<u32>> = vec![];
		let others = |possible: &[u32], path: &FxHashSet<u32>, text: Text| Others {
			other_places: possible.iter().filter(|id| !path.contains(id)).count(),
			more_places: !possible.is_empty() && self.observer.crowded.contains(&text),
		};
		let mut texts: Vec<Text> = vec![];
		let (source, incomplete) = loop {
			let ids: Vec<u32> = self
				.observer
				.produced(text, Identity::Context, &context)
				.into_iter()
				.filter(|&id| id < before)
				.collect();
			let crowded = self.observer.crowded.contains(&text);
			let there = written.map_or(vec![], |written| self.made_there(written, &ids));
			let (id, certain) = match there.as_slice() {
				[only] if !crowded => (*only, true),
				[.., last] => (*last, false),
				[] => match ids.last() {
					Some(last) => (*last, false),
					None => break self.source(element, text, None),
				},
			};
			let event = &self.observer.events[id as usize];
			if event.length > SAMPLED_TEXT {
				self.sampled.set(true);
			}
			path.insert(id);
			texts.push(text);
			possible.push(if certain { vec![] } else { ids });
			let location = self.locate(event.site);
			let mut carriers = event
				.inputs
				.iter()
				.filter(|input| input.context.binary_search(&element).is_ok());
			let Some(input) = carriers.next() else {
				let possible = possible.pop().unwrap_or_default();
				let others = others(&possible, &path, text);
				let source = match (event.operation, event.unread) {
					_ if event.truncated => None,
					(Operation::Copy, _) => Some(Source::Path { location, others }),
					(Operation::Builtin(name), _) if introduces(name) => Some(Source::Builtin {
						name: name.into(),
						location,
						others,
					}),
					(_, Some(Unread::Path(operand))) => Some(Source::Path {
						location: self.part(event, operand).or(location),
						others,
					}),
					_ => None,
				};
				break match source {
					Some(source) => (source, false),
					None => self.source(element, text, Some(event)),
				};
			};
			let part = self.part(event, input.operand);
			written = part.as_ref().map(|part| part.span.0);
			if through.len() == MAX_HOPS {
				omitted += 1;
				texts.pop();
				possible.pop();
				if omitted == MAX_FOLLOWED {
					let reason = format!("it leads through more than {MAX_FOLLOWED} operations");
					break (Source::Unknown { reason }, false);
				}
				(text, context, before) = (input.text, input.context.clone(), id);
				continue;
			}
			through.push(Hop {
				operation: match event.operation {
					Operation::Interpolation => "interpolation".into(),
					Operation::Concatenation => "concatenation".into(),
					Operation::Copy => "copy".into(),
					Operation::Builtin(name) => format!("builtins.{name}"),
				},
				called_from: self.called_from(event, &location),
				location,
				part,
				other_parts: carriers.count(),
				other_places: 0,
				more_places: false,
				unchanged: !certain && input.text == text && *input.context == *context,
			});
			(text, context, before) = (input.text, input.context.clone(), id);
		};
		for ((hop, possible), text) in through.iter_mut().zip(&possible).zip(texts) {
			let others = others(possible, &path, text);
			(hop.other_places, hop.more_places) = (others.other_places, others.more_places);
		}
		Followed {
			through,
			omitted,
			incomplete,
			source,
		}
	}

	/// The dependencies of `string`, reached through `attribute`.
	fn string(
		&mut self,
		string: &NixString,
		attribute: Option<&str>,
		first: Option<&Hop>,
		written: Option<Span>,
	) -> Vec<Dependency> {
		let context = self.observer.context(string);
		let text = text_of(string);
		let mut dependencies: Vec<Dependency> = context
			.iter()
			.map(|&element| {
				let (kind, path, output) = self.describe(element);
				let followed = self.follow(element, text, &context, written);
				Dependency {
					attribute: attribute.map(str::to_owned),
					kind,
					path,
					output,
					through: first.cloned().into_iter().chain(followed.through).collect(),
					omitted: followed.omitted,
					incomplete: followed.incomplete,
					source: followed.source,
				}
			})
			.collect();
		dependencies.sort_by(|a, b| (&a.path, &a.output).cmp(&(&b.path, &b.output)));
		dependencies
	}

	/// The dependencies lost on the way to `string`, reached through
	/// `attribute`. Only the operations that produced the string, and those
	/// that produced their operands, are looked at. Others that produced the
	/// same text and dropped dependencies are noted as unknown, since the
	/// string may be a literal, which is not recorded.
	fn dropped(&mut self, string: &NixString, attribute: Option<&str>) -> Vec<Dropped> {
		let kept = self.observer.context(string);
		let start = (text_of(string), identity(string, &kept), kept.clone());
		let mut found: Vec<Dropped> = vec![];
		let mut seen = FxHashSet::from_iter([(start.0, start.1)]);
		// The operations that produced a string of this text without some
		// dependencies of theirs, for one that none is known to have produced.
		let elsewhere = |text: &Text| {
			self.observer
				.by_text
				.get(text)
				.into_iter()
				.flatten()
				.filter(|&&id| self.observer.events[id as usize].drops())
				.count()
		};
		let subject = match attribute {
			Some(attribute) => format!("the attribute `{attribute}`"),
			None => "this string".into(),
		};
		let note = |number: usize, subject: &str, itself: &str| {
			let operations = match number {
				1 => "an operation".to_owned(),
				number => format!("{number} operations"),
			};
			format!(
				"{operations} that produced the same text as {subject} dropped store dependencies, but no recorded operation produced {itself}, so whether it lost any is not known"
			)
		};
		let mut notes: Vec<String> = vec![];
		let mut parts = 0;
		// Whether operations that need not have led to this string dropped
		// dependencies.
		let mut unclear = false;
		let mut truncated = false;
		let mut queue = VecDeque::from([(start, true, true)]);
		while let Some(((text, identity, context), whole, certain)) = queue.pop_front() {
			if seen.len() > MAX_HOPS * MAX_PLACES {
				self.unknown.push(format!(
					"{subject} was made by more operations than are looked at, so it can have lost more store dependencies than are shown"
				));
				break;
			}
			let mut ids = self.observer.produced(text, identity, &context);
			if ids.len() > 1 {
				// One that gives back its only operand as it is adds nothing.
				let same = |id: u32| match &*self.observer.events[id as usize].inputs {
					[only] => {
						only.text == text && only.identity == identity && only.context == context
					}
					_ => false,
				};
				if ids.iter().any(|&id| !same(id)) {
					ids.retain(|&id| !same(id));
				}
			}
			let events = || ids.iter().map(|&id| &self.observer.events[id as usize]);
			if identity == Identity::Context && events().any(|event| event.length > SAMPLED_TEXT) {
				self.sampled.set(true);
			}
			if ids.is_empty() && context.is_empty() && !self.observer.is_literal(identity) {
				match elsewhere(&text) {
					0 => {}
					number if whole => {
						notes.push(note(number, &subject, &format!("{subject} itself")));
					}
					number => parts += number,
				}
			}
			// Several operations that gave equal strings with dependencies
			// cannot be told apart. That matters if they had other operands.
			let agree = events()
				.next()
				.is_none_or(|first| events().all(|event| first.same_inputs(&event.inputs)));
			let certain = certain
				&& agree
				&& !(identity == Identity::Context && self.observer.crowded.contains(&text));
			for &id in &ids {
				let event = &self.observer.events[id as usize];
				truncated |= event.truncated;
				for input in &event.inputs {
					if seen.insert((input.text, input.identity)) {
						let part = (input.text, input.identity, input.context.clone());
						queue.push_back((part, false, certain));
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
						if !certain {
							unclear = true;
							continue;
						}
						let (kind, path, output) = self.describe(element);
						let location = self.locate(event.site);
						let dropped = Dropped {
							kind,
							path,
							output,
							builtin: name.into(),
							called_from: self.called_from(event, &location),
							location,
							source: self
								.follow(element, input.text, &input.context, None)
								.source,
						};
						if !found.contains(&dropped) {
							found.push(dropped);
						}
					}
				}
			}
		}
		if parts > 0 {
			notes.push(note(
				parts,
				&format!("a part of {subject}"),
				"that part itself",
			));
		}
		if unclear {
			notes.push(format!(
				"several operations produced a text that {subject} was made from, from different operands, and some of them dropped store dependencies; which of them led to {subject} is not known"
			));
		}
		if truncated {
			notes.push(format!(
				"an operation that {subject} was made by was given more values than are looked at, so it can have lost more store dependencies than are shown"
			));
		}
		self.unknown.extend(notes);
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
				more_places: false,
				unchanged: false,
			};
			// The whole value of the attribute, not one within it.
			let written = attrs
				.get_attr_pos(name.as_ref())
				.filter(|_| matches!(ready(value), Some(Value::String(_))))
				.and_then(|position| self.bound_at(position));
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
						for lost in self.dropped(&string, Some(&name)) {
							if !dropped.contains(&lost) {
								dropped.push(lost);
							}
						}
						self.string(&string, Some(&name), Some(&hop), written)
					}
					Some(Value::Path(path)) => vec![Dependency {
						attribute: Some(name.to_string()),
						kind: "path",
						path: path.display().to_string(),
						output: None,
						through: vec![],
						incomplete: false,
						omitted: 0,
						source: Source::Path {
							location: hop.location.clone(),
							others: Others::default(),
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
				| Source::Path { location, .. }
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
		sampled: std::cell::Cell::new(false),
	};
	let value = ready(value).unwrap_or(Value::Null);
	let (kind, shown, dependencies, dropped) = match &value {
		Value::String(string) => {
			let dependencies = reporter.string(string, None, None, None);
			let dropped = reporter.dropped(string, None);
			(
				"string".to_owned(),
				shorten(&string.to_str_lossy()),
				Some(dependencies),
				dropped,
			)
		}
		Value::Attrs(attrs) => {
			let path = match attrs.select("drvPath").and_then(ready) {
				Some(Value::String(path)) => Some(path.to_str_lossy().into_owned()),
				_ => None,
			};
			let built = path.as_ref().and_then(|path| {
				let built = reporter.observer.built.get(path)?;
				let arguments = built.arguments.clone().or_else(|| {
					let (latest, arguments) = reporter.observer.latest.as_ref()?;
					(latest == path).then(|| arguments.clone())
				})?;
				Some((built.name.clone(), arguments))
			});
			match (path, built) {
				(_, Some((name, arguments))) => {
					let (dependencies, dropped) = reporter.derivation(&arguments);
					("derivation".to_owned(), name, Some(dependencies), dropped)
				}
				(Some(path), None) => {
					reporter.unknown.push(
						"this evaluation did not create the derivation, so the origins of its dependencies are not known"
							.into(),
					);
					("derivation".to_owned(), path, None, vec![])
				}
				(None, None) => ("set".to_owned(), String::new(), Some(vec![]), vec![]),
			}
		}
		value => (
			value.type_of().to_owned(),
			String::new(),
			Some(vec![]),
			vec![],
		),
	};
	if reporter.observer.full {
		reporter.unknown.push(format!(
			"the evaluation has more than {MAX_EVENTS} string operations, and those after them are not recorded, so store dependencies that were dropped later are not shown"
		));
	}
	if reporter.sampled.get() {
		reporter.unknown.push(format!(
			"strings with store dependencies longer than {SAMPLED_TEXT} bytes are recognised by their length, dependencies and {} of their bytes, so two that differ only elsewhere would be taken for one",
			3 * SAMPLE
		));
	}
	ContextReport {
		kind,
		value: shown,
		dependencies,
		dropped,
		unknown: reporter.unknown,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A string built piece by piece is identified at every step. That stays
	/// cheap only if the work does not grow with the text.
	#[test]
	fn reads_no_more_of_a_long_text_than_a_sample() {
		let length = 4 * SAMPLED_TEXT;
		let mut bytes = vec![b'a'; length];
		let whole = text_of(&NixString::from(bytes.as_slice()));
		let mut read = 0;
		for index in 0..length {
			bytes[index] = b'b';
			read += usize::from(text_of(&NixString::from(bytes.as_slice())) != whole);
			bytes[index] = b'a';
		}
		assert!(read > SAMPLE, "only {read} bytes tell texts apart");
		assert!(read <= 3 * SAMPLE + 1, "{read} bytes are read");
	}
}
