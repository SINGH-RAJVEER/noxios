//! Whether evaluation reaches a place in the code.
//!
//! The search follows every way on which evaluation could get to the place:
//! outwards through the code around it, from a binding to each of its uses,
//! from an argument to the uses of the parameter, and from the body of a
//! function back to the call. These rules make its answers true:
//!
//! - A place is live if one way to it is open. An obstacle on one way says
//!   nothing about the others, so nothing is decided before every way that
//!   could be more open has been followed.
//! - A way is closed only by something certain: a condition whose value is
//!   known, or code that reads another part of the value. For that a way
//!   carries which part of the value at hand holds the place.
//! - A condition that the analysis cannot decide guards a way only if it
//!   tests the value the fault is about (see [`crate::guard`]). It guards the
//!   place only if every open way has such a condition, and not when the ways
//!   cover both of its results.
//! - A test in a neighbouring attribute counts only while the code that reads
//!   the set is unknown. Once a use reads the attribute, the conditions around
//!   that use decide.

use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use noxi_eval::syntax::ast::{self, AstNode, BinOpKind, HasEntry};

use crate::db::FileId;
use crate::diag::snippet;
use crate::eval::{EnvId, Eval, Value, short_circuit, strip_parens};
use crate::guard::{ALIASES, Envs, Frame, Names, Subjects, Test, bind};
use crate::scope::{DefId, DefKind, ScopeKind, Scopes, call, static_attr, whole_call};
use crate::walk::walk;

/// Evaluation steps for each condition.
const FUEL: u64 = 20_000;

/// How many calls to follow an argument through.
const CALLS: u32 = 8;

/// How many ways to follow from one place.
const WAYS: usize = 4096;

/// How many parts of nested values to tell apart.
const PARTS: usize = 12;

/// How many conditions to compare with each other.
const CONDITIONS: usize = 10;

/// How strongly something keeps code from being evaluated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
	/// Nothing does whenever the code around it is evaluated.
	Live,
	/// Something the analysis cannot decide may.
	Guarded,
	/// It is not evaluated as things are now.
	Off,
	/// A certain test of the value it is about rules it out.
	Dead,
}

/// Whether evaluation reaches a site.
#[derive(Clone, Debug)]
pub struct Reach {
	pub level: Level,
	/// What stands in the way.
	pub notes: Vec<String>,
}

impl Reach {
	fn new(level: Level, notes: Vec<String>) -> Self {
		Self { level, notes }
	}
}

/// Why a way is closed.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Closed {
	/// Nothing evaluates it, whatever the conditions are.
	Always(String),
	/// It is as long as this holds: "`c` has the value it has now".
	While(String),
}

/// What may close a way.
#[derive(Clone, Debug)]
enum Doubt {
	/// A condition, as [`Frame::canonical`] and [`Frame::quote`] give it, and
	/// its value on the way.
	Condition {
		key: (u32, String),
		value: bool,
		quoted: String,
	},
	Other {
		/// What tells it from other doubts.
		key: (u32, u32),
		note: String,
	},
}

impl Doubt {
	fn is(&self, other: &Doubt) -> bool {
		match (self, other) {
			(
				Doubt::Condition { key, value, .. },
				Doubt::Condition {
					key: other,
					value: result,
					..
				},
			) => key == other && value == result,
			(Doubt::Other { key, .. }, Doubt::Other { key: other, .. }) => key == other,
			_ => false,
		}
	}
}

/// What something in the way of evaluation does.
enum Obstacle {
	Dead,
	Closed(Closed),
	Doubt(Doubt),
}

/// A part of a value.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Part {
	/// This attribute of a set.
	Attribute(String),
	/// What a function returns.
	Result,
	/// An element of a list, or a part that is not known.
	Some,
}

/// A place where a set defines an attribute, which another attribute of the
/// set may say something about.
#[derive(Clone)]
struct Entry<'a> {
	frame: Frame<'a>,
	set: ast::AnyNode<'a>,
	binding: ast::AnyNode<'a>,
	/// The attribute, if the set is recursive.
	def: Option<DefId>,
}

/// A part of the value at hand that the place is in.
#[derive(Clone)]
struct Step<'a> {
	part: Part,
	/// Where it is defined; several if parts are not told apart.
	entries: Vec<Entry<'a>>,
}

/// A way outwards from the place.
#[derive(Clone)]
struct Way<'a> {
	frame: Frame<'a>,
	/// The code reached so far.
	node: ast::AnyNode<'a>,
	/// The part of the value of `node` that evaluates the place, outermost
	/// last. Empty if evaluating `node` itself does.
	parts: Vec<Step<'a>>,
	/// What may close it.
	doubts: Vec<Doubt>,
	/// What does.
	closed: Option<Closed>,
}

impl<'a> Way<'a> {
	/// Note an obstacle. Returns false if there is no need to go on.
	fn meet(&mut self, obstacle: Option<Obstacle>) -> bool {
		match obstacle {
			None => {}
			Some(Obstacle::Dead) => return false,
			// A reason that always holds says more than one that may change.
			Some(Obstacle::Closed(closed)) => {
				let better = match self.closed {
					None => true,
					Some(Closed::While(_)) => matches!(closed, Closed::Always(_)),
					Some(Closed::Always(_)) => false,
				};
				if better {
					self.closed = Some(closed);
				}
			}
			Some(Obstacle::Doubt(doubt)) if self.doubts.iter().any(|known| known.is(&doubt)) => {}
			Some(Obstacle::Doubt(doubt)) => self.doubts.push(doubt),
		}
		true
	}

	fn close(&mut self, why: String) {
		self.meet(Some(Obstacle::Closed(Closed::Always(why))));
	}

	fn push(&mut self, part: Part, entry: Option<Entry<'a>>) {
		if self.parts.len() >= PARTS {
			self.blur();
		}
		self.parts.push(Step {
			part,
			entries: entry.into_iter().collect(),
		});
	}

	/// Go on with parts that are no longer told apart.
	fn blur(&mut self) {
		if !self.parts.is_empty() {
			let entries = self.parts.drain(..).flat_map(|step| step.entries).collect();
			self.parts.push(Step {
				part: Part::Some,
				entries,
			});
		}
	}

	/// The outermost part, if it is an attribute.
	fn attribute(&self) -> Option<&str> {
		match &self.parts.last()?.part {
			Part::Attribute(name) => Some(name),
			_ => None,
		}
	}

	/// Whether everything that may close this way may close `other` too.
	fn is_as_open_as(&self, other: &Way<'a>) -> bool {
		fn entries<'w, 'a>(way: &'w Way<'a>) -> impl Iterator<Item = (u32, u32)> + 'w {
			let entries = way.parts.iter().flat_map(|step| &step.entries);
			entries.map(|entry| (entry.frame.id, entry.binding.id()))
		}
		let doubted = |doubt: &Doubt| other.doubts.iter().any(|known| known.is(doubt));
		self.doubts.iter().all(doubted)
			&& entries(self).all(|entry| entries(other).any(|known| known == entry))
	}
}

/// Functions whose usual definitions return nothing of their last argument
/// when the first is false.
fn is_conditional(function: Option<&str>) -> bool {
	matches!(
		function,
		Some("optionalString" | "optional" | "optionals" | "optionalAttrs" | "mkIf")
	)
}

/// What a builtin does with the parts of one of its arguments.
enum Passed {
	/// Its result is that argument, or a set with the same attributes.
	On,
	/// It evaluates all of them.
	Read,
	Unknown,
}

fn passed(builtin: &str, index: usize) -> Passed {
	match (builtin, index) {
		("seq" | "deepSeq" | "trace" | "traceVerbose" | "warn" | "addErrorContext", 1)
		| ("break" | "removeAttrs", 0)
		| ("intersectAttrs", 1) => Passed::On,
		("deepSeq" | "toJSON" | "toXML", 0) => Passed::Read,
		_ => Passed::Unknown,
	}
}

/// Join names as in "a, b or c".
fn listed(items: &[String], last: &str) -> String {
	match items {
		[] => String::new(),
		[one] => one.clone(),
		[rest @ .., end] => format!("{} {last} {end}", rest.join(", ")),
	}
}

/// Decides whether evaluation reaches places in the files of an analysis.
#[derive(Default)]
pub struct Reacher<'a> {
	/// The names of the files that define the functions called.
	files: RefCell<HashMap<FileId, Rc<Names<'a>>>>,
	frames: Cell<u32>,
}

impl<'a> Reacher<'a> {
	/// Use `names` for `file` rather than resolving its names again.
	pub fn add(&self, file: FileId, names: Rc<Names<'a>>) {
		self.files.borrow_mut().insert(file, names);
	}

	pub fn names(&self, eval: &Eval<'a, '_>, file: FileId) -> Option<Rc<Names<'a>>> {
		if let Some(names) = self.files.borrow().get(&file) {
			return Some(names.clone());
		}
		let names = Rc::new(Names::new(Scopes::new(eval.db.file(file).tree?)));
		self.add(file, names.clone());
		Some(names)
	}

	fn frame_id(&self) -> u32 {
		self.frames.replace(self.frames.get() + 1)
	}

	/// The frame of a whole file.
	pub fn file(&self, names: Rc<Names<'a>>, envs: Rc<Envs>) -> Frame<'a> {
		Frame {
			id: self.frame_id(),
			names,
			envs,
			root: None,
			arguments: Rc::default(),
			passed: Rc::default(),
			caller: None,
			call: None,
			depth: 0,
		}
	}

	/// The frame of a function's body for the arguments of a call.
	///
	/// `lambda` takes the first of `arguments`. The parameters of the
	/// functions it returns directly take the next ones, so the body is the
	/// one after the last parameter.
	pub fn enter(
		&self,
		eval: &mut Eval<'a, '_>,
		caller: &Frame<'a>,
		(mut lambda, mut env): (ast::Lambda<'a>, EnvId),
		arguments: &[(ast::Expr<'a>, u32)],
	) -> Option<Body<'a>> {
		let file = eval.db.file_of(lambda.tree())?;
		let names = self.names(eval, file)?;
		let mut bound = HashMap::new();
		let mut passed = HashMap::new();
		let mut defaults = Vec::new();
		for (at, (argument, thunk)) in arguments.iter().enumerate() {
			bound.extend(bind(&names, &lambda, *argument));
			env = eval.lambda_env(&lambda, env, *thunk);
			if let Some(ast::Param::Pattern(pattern)) = lambda.param() {
				eval.refuel(FUEL);
				let set = match eval.force(*thunk) {
					Value::Set(set) => Some(eval.set(set).clone()),
					_ => None,
				};
				for entry in pattern.pat_entries() {
					let (Some(ident), Some(default)) = (entry.ident(), entry.default()) else {
						continue;
					};
					let given =
						set.as_ref()
							.and_then(|set| match set.fields.contains_key(ident.text()) {
								true => Some(true),
								false => set.complete.then_some(false),
							});
					let def = names
						.parameters(&lambda)
						.into_iter()
						.find(|def| names.scopes.defs[*def].name == ident.text());
					if let (Some(given), Some(def)) = (given, def) {
						passed.insert(def, given);
					}
					if given != Some(true) {
						defaults.push((default, env));
					}
				}
			}
			let body = lambda.body()?;
			match strip_parens(body) {
				ast::Expr::Lambda(next) if at + 1 < arguments.len() => lambda = next,
				_ => {
					return Some(Body {
						expr: body,
						env,
						defaults,
						taken: at + 1,
						file,
						frame: Frame {
							id: self.frame_id(),
							names,
							envs: Rc::default(),
							root: Some(body.id()),
							arguments: Rc::new(bound),
							passed: Rc::new(passed),
							caller: Some(Rc::new(caller.clone())),
							call: None,
							depth: caller.depth + 1,
						},
					});
				}
			}
		}
		None
	}

	/// Whether evaluation reaches `site`, for a fault of the values named
	/// `subjects`.
	pub fn reach(
		&self,
		eval: &mut Eval<'a, '_>,
		frame: &Frame<'a>,
		site: ast::AnyNode<'a>,
		subjects: &Subjects,
	) -> Reach {
		Search::new(self, eval, subjects).run(vec![(frame.clone(), site)])
	}
}

/// One search for the ways to a place.
struct Search<'s, 'a, 'd> {
	reacher: &'s Reacher<'a>,
	eval: &'s mut Eval<'a, 'd>,
	subjects: &'s Subjects,
	/// The code to stay in: a search for the uses of an attribute in a set.
	within: Option<(u32, u32)>,
	/// The ways to follow: open ones first, and those with the fewest doubts
	/// first among them.
	queue: BTreeMap<(bool, usize, Reverse<usize>), Way<'a>>,
	serial: usize,
	/// The open ways that got to the uses of a binding, by the part of its
	/// value that they are about.
	followed: HashMap<(u32, DefId, Vec<Part>), Vec<Way<'a>>>,
	/// The bodies entered, by the frame, the application and the argument.
	entered: HashMap<(u32, u32, u32), Option<Callee<'a>>>,
	/// The open ways that arrived, by what may close them.
	arrived: Vec<Vec<Doubt>>,
	/// Why the closed ones are.
	closed: Vec<Closed>,
	dead: bool,
	/// Ways were left out.
	incomplete: bool,
}

/// A function that takes an argument.
#[derive(Clone)]
struct Callee<'a> {
	lambda: ast::Lambda<'a>,
	frame: Frame<'a>,
}

impl<'s, 'a, 'd> Search<'s, 'a, 'd> {
	fn new(reacher: &'s Reacher<'a>, eval: &'s mut Eval<'a, 'd>, subjects: &'s Subjects) -> Self {
		Self {
			reacher,
			eval,
			subjects,
			within: None,
			queue: BTreeMap::new(),
			serial: 0,
			followed: HashMap::new(),
			entered: HashMap::new(),
			arrived: Vec::new(),
			closed: Vec::new(),
			dead: false,
			incomplete: false,
		}
	}

	fn add(&mut self, way: Way<'a>) {
		self.serial += 1;
		let key = (way.closed.is_some(), way.doubts.len(), Reverse(self.serial));
		self.queue.insert(key, way);
	}

	fn run(mut self, sites: Vec<(Frame<'a>, ast::AnyNode<'a>)>) -> Reach {
		for (frame, node) in sites {
			self.add(Way {
				frame,
				node,
				parts: Vec::new(),
				doubts: Vec::new(),
				closed: None,
			});
		}
		let mut taken = 0;
		while let Some((_, way)) = self.queue.pop_first() {
			if way.closed.is_some() && !self.arrived.is_empty() {
				break;
			}
			taken += 1;
			if taken > WAYS || crate::interrupt::requested() {
				self.incomplete |= way.closed.is_none();
				self.closed.extend(way.closed);
				break;
			}
			self.follow(way);
			if self.arrived.iter().any(Vec::is_empty) {
				return Reach::new(Level::Live, Vec::new());
			}
		}
		self.result()
	}

	/// What the ways that arrived say together.
	fn result(self) -> Reach {
		if self.incomplete {
			let note = "the analysis stopped following the uses of this value, so something it did not see may keep it from being evaluated";
			return Reach::new(Level::Guarded, vec![note.to_owned()]);
		}
		if !self.arrived.is_empty() {
			if covers_everything(&self.arrived) {
				return Reach::new(Level::Live, Vec::new());
			}
			return Reach::new(Level::Guarded, doubts(&self.arrived));
		}
		if self.closed.is_empty() && self.dead {
			return Reach::new(Level::Dead, Vec::new());
		}
		let mut holds = Vec::new();
		let mut always = None;
		for closed in self.closed {
			match closed {
				Closed::While(what) if !holds.contains(&what) => holds.push(what),
				Closed::While(_) => {}
				Closed::Always(why) => always = always.or(Some(why)),
			}
		}
		let note = if holds.is_empty() {
			always.unwrap_or_else(|| {
				"it is not evaluated: the bindings it is in are used only by each other".to_owned()
			})
		} else {
			format!("it is not evaluated as long as {}", listed(&holds, "and"))
		};
		Reach::new(Level::Off, vec![note])
	}

	/// The way got to the end of the code.
	fn arrive(&mut self, mut way: Way<'a>) {
		// Inside a set, only the conditions around the uses count.
		if self.within.is_none() {
			self.settle(&mut way);
		}
		match way.closed {
			Some(closed) => self.closed.push(closed),
			None => self.arrived.push(way.doubts),
		}
	}

	/// Code that the analysis does not follow gets the value, so what a
	/// neighbouring attribute says about the part in question may count.
	fn settle(&mut self, way: &mut Way<'a>) {
		let entries: Vec<_> = way.parts.drain(..).flat_map(|step| step.entries).collect();
		if way.closed.is_some() {
			return;
		}
		for entry in entries {
			let doubt = self.neighbour(&entry);
			way.meet(doubt.map(Obstacle::Doubt));
		}
	}

	/// Follow a way outwards to the end, to the uses of a binding or to where
	/// it is known to be closed by a test of the value.
	fn follow(&mut self, mut way: Way<'a>) {
		loop {
			if self.within == Some((way.frame.id, way.node.id())) {
				return self.arrive(way);
			}
			if Some(way.node.id()) == way.frame.root {
				let (Some(call), Some(caller)) = (way.frame.call, way.frame.caller.clone()) else {
					return self.arrive(way);
				};
				way.frame = (*caller).clone();
				way.node = call.any();
				continue;
			}
			let Some(parent) = way.node.parent() else {
				return self.arrive(way);
			};
			if let Some(expr) = parent.cast::<ast::Expr>() {
				if let ast::Expr::Apply(apply) = expr
					&& apply.argument().is_some_and(|a| a.id() == way.node.id())
				{
					match self.argument(way, apply) {
						Some(next) => way = next,
						None => return,
					}
					continue;
				}
				if let ast::Expr::With(with) = expr
					&& with
						.namespace()
						.is_some_and(|set| set.id() == way.node.id())
					&& let Some(name) = way.attribute().map(str::to_owned)
				{
					let sites = way.frame.names.supplied_by(with, &name);
					way.parts.pop();
					if sites.is_empty() {
						way.close(format!(
							"it is not evaluated: no name in the body of the `with` reads the attribute `{name}`"
						));
						return self.arrive(way);
					}
					return self.branch(&way, sites);
				}
				if !self.outwards(&mut way, expr) {
					self.dead = true;
					return;
				}
				way.node = parent;
				continue;
			}
			if let Some(binding) = parent.cast::<ast::AttrpathValue>()
				&& way.node.cast::<ast::Attrpath>().is_none()
			{
				let obstacle = self.named(&way.frame, binding);
				if !way.meet(obstacle) {
					self.dead = true;
					return;
				}
				let path = binding
					.attrpath()
					.into_iter()
					.flat_map(|path| path.attrs())
					.map(|attr| static_attr(&attr))
					.collect();
				return self.bound(way, parent, path);
			}
			if let Some(inherit) = parent.cast::<ast::Inherit>() {
				return self.inherited(way, inherit);
			}
			if let Some(entry) = parent.cast::<ast::PatEntry>() {
				return self.default(way, entry);
			}
			if parent.cast::<ast::Interpol>().is_some()
				|| matches!(parent.cast::<ast::Attr>(), Some(ast::Attr::Dynamic(_)))
			{
				self.settle(&mut way);
			}
			way.node = parent;
		}
	}

	/// Go on at each of `sites`, which have the value at hand.
	fn branch(&mut self, way: &Way<'a>, sites: Vec<ast::AnyNode<'a>>) {
		for node in sites {
			self.add(Way {
				node,
				..way.clone()
			});
		}
	}

	/// Go on at the uses of a binding. `what` names it for a note.
	fn uses(&mut self, mut way: Way<'a>, def: DefId, what: &str) {
		let frame = &way.frame;
		let all = frame.names.uses_of(def);
		let attribute = way.attribute();
		let uses: Vec<_> = all
			.iter()
			.filter(|site| may_read(**site, attribute))
			.copied()
			.collect();
		if uses.is_empty() {
			let name = &frame.names.scopes.defs[def].name;
			let why = match attribute {
				Some(attribute) if !all.is_empty() => format!(
					"it is not evaluated: no use of the {what} `{name}` reads its attribute `{attribute}`"
				),
				_ => format!("it is not evaluated: the {what} `{name}` has no use"),
			};
			way.close(why);
			return self.arrive(way);
		}
		let parts = way.parts.iter().map(|step| step.part.clone()).collect();
		let before = self.followed.entry((frame.id, def, parts)).or_default();
		if way.closed.is_some() {
			// An open way goes on from here, or this one did before.
			if !before.is_empty() {
				self.closed.extend(way.closed);
				return;
			}
		} else if before
			.iter()
			.any(|other| other.closed.is_none() && other.is_as_open_as(&way))
		{
			return;
		}
		before.push(way.clone());
		self.branch(&way, uses);
	}

	/// The place is in the attribute `path` that `binding` defines, `None` for
	/// a name that is not known.
	fn bound(&mut self, mut way: Way<'a>, binding: ast::AnyNode<'a>, path: Vec<Option<String>>) {
		let Some(container) = binding.parent() else {
			return self.arrive(way);
		};
		let names = way.frame.names.clone();
		let merged = names.merged_into(binding);
		let scope = names.recursive_scope(container);
		for (at, name) in path.iter().enumerate().rev() {
			// Names that the attributes of a `rec` set are in scope with.
			let inside = match (merged, scope) {
				(Some((scope, outside)), _) if outside == at => Some(scope),
				(_, Some(scope)) if at == 0 => Some(scope),
				_ => None,
			};
			let def = inside.and_then(|scope| names.bound(scope, name.as_ref()?));
			if let (Some(scope), Some(def)) = (inside, def) {
				let is_let = names.scopes.scopes[scope].kind == ScopeKind::Let;
				if is_let {
					return self.uses(way, def, "`let` binding");
				}
				if !names.uses_of(def).is_empty() {
					self.uses(way.clone(), def, "attribute");
				}
			}
			// `__overrides` puts its attributes in the place of others.
			let overridden =
				inside.is_some_and(|scope| names.bound(scope, "__overrides").is_some());
			let entry = (at + 1 == path.len()).then(|| Entry {
				frame: way.frame.clone(),
				set: container,
				binding,
				def,
			});
			let part = match name {
				Some(name) if !overridden => Part::Attribute(name.clone()),
				_ => Part::Some,
			};
			way.push(part, entry);
		}
		if container.cast::<ast::LegacyLet>().is_some() {
			// The value is that of the attribute `body`.
			match way.attribute() {
				Some(name) if name != "body" => {
					way.close(
						"it is not evaluated: the value of `let { }` is its `body`".to_owned(),
					);
					self.settle(&mut way);
				}
				_ => {
					way.parts.pop();
				}
			}
		}
		way.node = container;
		self.add(way);
	}

	/// The place is a name in an `inherit`, or in the set it reads from.
	fn inherited(&mut self, mut way: Way<'a>, inherit: ast::Inherit<'a>) {
		let binding = inherit.any();
		let names = inherit.attrs().map(|attr| static_attr(&attr));
		if way.node.cast::<ast::InheritFrom>().is_none() {
			let own = inherit
				.attrs()
				.find(|attr| attr.text_range().contains_range(way.node.text_range()))
				.and_then(|attr| static_attr(&attr));
			return self.bound(way, binding, vec![own]);
		}
		let names: Vec<_> = names.collect();
		let read = way.attribute().map(str::to_owned);
		let outer = way.parts.pop();
		let mut found = false;
		for name in names {
			if let (Some(read), Some(name)) = (&read, &name)
				&& read != name
			{
				continue;
			}
			found = true;
			self.bound(way.clone(), binding, vec![name]);
		}
		if !found {
			way.parts.extend(outer);
			way.close(match read {
				Some(read) => {
					format!(
						"it is not evaluated: the `inherit` does not read the attribute `{read}`"
					)
				}
				None => "it is not evaluated: the `inherit` reads no attribute".to_owned(),
			});
			self.arrive(way);
		}
	}

	/// The place is in the default of a formal, which counts when the call
	/// does not pass the formal and something reads it.
	fn default(&mut self, mut way: Way<'a>, entry: ast::PatEntry<'a>) {
		let names = way.frame.names.clone();
		let lambda = entry
			.parent()
			.and_then(|pattern| pattern.parent())
			.and_then(|lambda| lambda.cast::<ast::Lambda>());
		let def = lambda.zip(entry.ident()).and_then(|(lambda, ident)| {
			names
				.parameters(&lambda)
				.into_iter()
				.find(|def| names.scopes.defs[*def].name == ident.text())
		});
		let Some(def) = def else {
			return self.arrive(way);
		};
		if way.frame.passed.get(&def) == Some(&true) {
			let name = &names.scopes.defs[def].name;
			way.close(format!(
				"it is not evaluated: the call passes the argument `{name}`, so its default is not used"
			));
			return self.arrive(way);
		}
		self.uses(way, def, "formal");
	}

	/// Take the way from `way.node` to the expression `parent` around it.
	/// Returns false if a test of the value rules it out.
	fn outwards(&mut self, way: &mut Way<'a>, parent: ast::Expr<'a>) -> bool {
		let node = way.node;
		let is = |expr: Option<ast::Expr<'a>>| expr.is_some_and(|e| e.id() == node.id());
		match parent {
			ast::Expr::Paren(_) | ast::Expr::AttrSet(_) => {}
			ast::Expr::LetIn(e) if is(e.body()) => {}
			ast::Expr::With(e) if is(e.body()) => {}
			ast::Expr::Lambda(_) => way.push(Part::Result, None),
			ast::Expr::List(_) => way.push(Part::Some, None),
			ast::Expr::Apply(_) => {
				// The function: the call evaluates it and then its result.
				match way.parts.last().map(|step| &step.part) {
					Some(Part::Result | Part::Some) => {
						way.parts.pop();
					}
					_ => self.settle(way),
				}
			}
			ast::Expr::IfElse(e) if is(e.body()) => {
				let obstacle = self.condition(&way.frame, parent, e.condition(), true);
				return way.meet(obstacle);
			}
			ast::Expr::IfElse(e) if is(e.else_body()) => {
				let obstacle = self.condition(&way.frame, parent, e.condition(), false);
				return way.meet(obstacle);
			}
			ast::Expr::Assert(e) if is(e.body()) => {
				let obstacle = self.condition(&way.frame, parent, e.condition(), true);
				return way.meet(obstacle);
			}
			ast::Expr::Select(select) if is(select.expr()) => self.selected(way, select),
			ast::Expr::Select(select) if is(select.default_expr()) => {
				let (Some(base), Some(path)) = (select.expr(), select.attrpath()) else {
					return true;
				};
				self.eval.refuel(FUEL);
				let env = way.frame.env(&parent);
				let exists = env.and_then(|env| self.eval.has_path(base, path, env));
				if exists == Some(true) {
					return way.meet(Some(Obstacle::Closed(Closed::While(format!(
						"`{}.{}` exists",
						snippet(base.text()),
						snippet(path.text())
					)))));
				}
			}
			ast::Expr::HasAttr(has) if is(has.expr()) => self.looked_for(way, has),
			ast::Expr::BinOp(op) => match op.operator() {
				Some(kind @ (BinOpKind::And | BinOpKind::Or | BinOpKind::Implication)) => {
					self.settle(way);
					if is(op.rhs()) {
						let obstacle =
							self.condition(&way.frame, parent, op.lhs(), !short_circuit(kind).0);
						return way.meet(obstacle);
					}
				}
				Some(BinOpKind::Concat) => {}
				Some(BinOpKind::Update) => {
					let env = way.frame.env(&parent);
					if is(op.lhs())
						&& let (Some(name), Some(rhs), Some(env)) =
							(way.attribute().map(str::to_owned), op.rhs(), env)
					{
						self.eval.refuel(FUEL);
						if let Value::Set(set) = self.eval.eval(rhs, env)
							&& self.eval.set(set).fields.contains_key(&name)
						{
							way.close(format!(
								"it is not evaluated: the right operand of `//` replaces the attribute `{name}`"
							));
						}
					}
				}
				_ => self.settle(way),
			},
			_ => self.settle(way),
		}
		true
	}

	/// The value at hand is the set that `select` reads from.
	fn selected(&mut self, way: &mut Way<'a>, select: ast::Select<'a>) {
		for attr in select.attrpath().into_iter().flat_map(|path| path.attrs()) {
			let Some(step) = way.parts.last() else {
				// The value itself is read.
				return;
			};
			if let (Part::Attribute(own), Some(read)) = (&step.part, static_attr(&attr))
				&& *own != read
			{
				way.close(format!(
					"it is not evaluated: only `{read}` is read from the set"
				));
				way.parts.clear();
				return;
			}
			way.parts.pop();
		}
	}

	/// The value at hand is the set in which `has` looks for a path. It
	/// evaluates the attributes on the way to the last one, but not that one.
	fn looked_for(&mut self, way: &mut Way<'a>, has: ast::HasAttr<'a>) {
		let attrs: Vec<_> = has
			.attrpath()
			.into_iter()
			.flat_map(|path| path.attrs())
			.collect();
		for (at, attr) in attrs.iter().enumerate() {
			let Some(step) = way.parts.last() else {
				return;
			};
			let Part::Attribute(own) = &step.part else {
				return self.settle(way);
			};
			let other = static_attr(attr).is_some_and(|name| name != *own);
			if other || at + 1 == attrs.len() {
				way.close(
					"it is not evaluated: `?` only looks whether the attribute exists".to_owned(),
				);
				way.parts.clear();
				return;
			}
			way.parts.pop();
		}
	}

	/// What a condition does to code that is evaluated only if it is
	/// `allowed`.
	fn condition(
		&mut self,
		frame: &Frame<'a>,
		parent: ast::Expr<'a>,
		condition: Option<ast::Expr<'a>>,
		allowed: bool,
	) -> Option<Obstacle> {
		let condition = condition?;
		self.eval.refuel(FUEL);
		let value = frame
			.env(&parent)
			.and_then(|env| self.eval.truth(condition, env));
		if value == Some(allowed) {
			return None;
		}
		let test = Test {
			argument: false,
			certain: value.is_some(),
		};
		let tested = frame.tests(condition, self.subjects, test, ALIASES);
		match (value, tested) {
			(Some(_), true) => Some(Obstacle::Dead),
			(Some(_), false) => Some(Obstacle::Closed(Closed::While(format!(
				"{} has the value it has now",
				frame.quote(condition)
			)))),
			(None, true) => {
				let (id, key, value) = frame.canonical(condition, allowed);
				Some(Obstacle::Doubt(Doubt::Condition {
					key: (id, key),
					value,
					quoted: frame.quote(condition),
				}))
			}
			(None, false) => None,
		}
	}

	/// What a `null` name does to the value of the attribute that has it: in
	/// `{ ${if c then "a" else null} = value; }` the value is not evaluated
	/// if `c` is false.
	fn named(&mut self, frame: &Frame<'a>, binding: ast::AttrpathValue<'a>) -> Option<Obstacle> {
		for attr in binding.attrpath()?.attrs() {
			let ast::Attr::Dynamic(dynamic) = attr else {
				continue;
			};
			let Some(name) = dynamic.expr() else { continue };
			if static_attr(&attr).is_some() {
				continue;
			}
			self.eval.refuel(FUEL);
			let value = match frame.env(&name) {
				Some(env) => self.eval.eval(name, env),
				None => Value::Unknown,
			};
			let absent = matches!(value, Value::Null);
			if !absent && !matches!(value, Value::Unknown) {
				continue;
			}
			let test = Test {
				argument: false,
				certain: absent,
			};
			let tested = frame.tests(name, self.subjects, test, ALIASES);
			let quoted = frame.quote(name);
			match (absent, tested) {
				(true, true) => return Some(Obstacle::Dead),
				(true, false) => {
					return Some(Obstacle::Closed(Closed::While(format!(
						"{quoted}, the name of the attribute, is null"
					))));
				}
				(false, true) => {
					return Some(Obstacle::Doubt(Doubt::Other {
						key: (frame.id, name.id()),
						note: format!(
							"it is not evaluated if {quoted}, the name of the attribute, is null, which the analysis cannot tell"
						),
					}));
				}
				(false, false) => {}
			}
		}
		None
	}

	/// What the attributes beside `entry` say about its value for code that
	/// reads both and that the analysis does not know: one tests the same
	/// value, as the `enable` of a service does, or they use this one only
	/// behind a condition.
	fn neighbour(&mut self, entry: &Entry<'a>) -> Option<Doubt> {
		let frame = &entry.frame;
		let mut candidates = Vec::new();
		let entries = entry
			.set
			.cast::<ast::AttrSet>()
			.into_iter()
			.flat_map(|set| set.entries());
		for other in entries {
			match other {
				ast::Entry::AttrpathValue(binding) if binding.id() != entry.binding.id() => {
					let name = binding.attrpath().map(|p| p.text());
					candidates.extend(name.zip(binding.value()));
				}
				ast::Entry::Inherit(inherit) if inherit.from().is_none() => {
					candidates.extend(inherit.attrs().filter_map(|attr| match attr {
						ast::Attr::Ident(ident) => Some((ident.text(), ast::Expr::Ident(ident))),
						_ => None,
					}));
				}
				_ => {}
			}
		}
		let key = (frame.id, entry.binding.id());
		for (name, value) in candidates {
			if !frame.is_test(value, ALIASES) {
				continue;
			}
			self.eval.refuel(FUEL);
			let truth = frame
				.env(&value)
				.and_then(|env| self.eval.truth(value, env));
			let test = Test {
				argument: false,
				certain: truth.is_some(),
			};
			// One that is always true keeps nothing from being evaluated.
			if truth != Some(true) && frame.tests(value, self.subjects, test, ALIASES) {
				return Some(Doubt::Other {
					key,
					note: format!(
						"the attribute `{}` beside it tests the same value, so code that uses the set may not evaluate this",
						snippet(name)
					),
				});
			}
		}
		let def = entry.def.filter(|_| self.within.is_none())?;
		let sites = frame.names.uses_of(def);
		if sites.is_empty() {
			return None;
		}
		let scope = frame.names.scopes.defs[def].scope;
		let set = frame.names.scopes.scopes[scope].node?;
		let sites = sites.iter().map(|site| (frame.clone(), *site)).collect();
		let mut search = Search::new(self.reacher, self.eval, self.subjects);
		search.within = Some((frame.id, set.id()));
		(search.run(sites).level > Level::Live).then(|| Doubt::Other {
			key,
			note: format!(
				"the set uses `{}` only behind a condition, but other code may read the attribute",
				frame.names.scopes.defs[def].name
			),
		})
	}

	/// The place is in the argument of `apply`: go on in the function, if the
	/// analysis knows it, or after the call.
	fn argument(&mut self, mut way: Way<'a>, apply: ast::Apply<'a>) -> Option<Way<'a>> {
		let argument = way.node;
		way.node = apply.any();
		let frame = way.frame.clone();
		let (function, arguments) = whole_call(apply);
		let index = arguments.iter().position(|a| a.id() == argument.id());
		let (Some(function), Some(index), Some(env)) = (function, index, frame.env(&apply)) else {
			self.settle(&mut way);
			return Some(way);
		};
		self.eval.refuel(FUEL);
		let mut callee = self.eval.eval(function, env);
		let arguments: Vec<_> = arguments
			.into_iter()
			.map(|argument| (argument, self.eval.expr_thunk(argument, env)))
			.collect();
		let mut before = Vec::new();
		for (_, thunk) in &arguments[..index] {
			before.push(callee.clone());
			callee = self.eval.apply(callee, *thunk);
		}
		match callee {
			Value::Lambda(lambda, inner) => {
				if frame.depth >= CALLS {
					self.settle(&mut way);
					way.meet(Some(Obstacle::Doubt(Doubt::Other {
						key: (frame.id, apply.id()),
						note: "the analysis does not follow it through this many calls, so a condition may keep it from being evaluated".to_owned(),
					})));
					return Some(way);
				}
				let key = (frame.id, apply.id(), argument.id());
				let entered = match self.entered.get(&key) {
					Some(entered) => entered.clone(),
					None => {
						let entered =
							self.enter(&frame, apply, (lambda, inner), &before, &arguments);
						self.entered.insert(key, entered.clone());
						entered
					}
				};
				let Some(entered) = entered else {
					self.settle(&mut way);
					return Some(way);
				};
				self.parameter(way, entered)
			}
			Value::Builtin(name, given) => {
				// The value is that of the call with all its arguments.
				let arity = crate::builtins::function(name).map_or(1, |(_, n)| n);
				for _ in given.len() + 1..arity {
					let Some(outer) = way.node.parent().filter(|outer| {
						outer.cast::<ast::Apply>().is_some_and(|apply| {
							apply.lambda().is_some_and(|f| f.id() == way.node.id())
						})
					}) else {
						break;
					};
					way.node = outer;
				}
				match passed(name, given.len()) {
					Passed::On => {}
					Passed::Read => way.parts.clear(),
					// What it returns may have parts of the argument in it.
					Passed::Unknown => way.blur(),
				}
				Some(way)
			}
			Value::Unknown => {
				self.settle(&mut way);
				let obstacle = self.unknown_callee(&frame, apply, argument, env);
				if !way.meet(obstacle) {
					self.dead = true;
					return None;
				}
				Some(way)
			}
			_ => {
				self.settle(&mut way);
				Some(way)
			}
		}
	}

	/// The body of the function that takes an argument of `apply`, with what
	/// the search needs to go on in it and after it.
	fn enter(
		&mut self,
		frame: &Frame<'a>,
		apply: ast::Apply<'a>,
		(lambda, env): (ast::Lambda<'a>, EnvId),
		before: &[Value<'a>],
		arguments: &[(ast::Expr<'a>, u32)],
	) -> Option<Callee<'a>> {
		let index = before.len();
		let mut body = self
			.reacher
			.enter(self.eval, frame, (lambda, env), &arguments[index..])?;
		// The call whose value is that of the body.
		let mut call = apply;
		for _ in 1..body.taken {
			call = call.parent()?.cast::<ast::Apply>()?;
		}
		body.frame.call = Some(call);
		// The arguments before this one, which functions directly around this
		// one take.
		let mut bound = (*body.frame.arguments).clone();
		let mut inner = lambda;
		for ((argument, _), function) in arguments[..index].iter().zip(before).rev() {
			let mut parent = inner.parent();
			while let Some(paren) = parent.and_then(|p| p.cast::<ast::Paren>()) {
				parent = paren.parent();
			}
			match (parent.and_then(|p| p.cast::<ast::Lambda>()), function) {
				(Some(outer), Value::Lambda(called, _)) if outer.id() == called.id() => {
					bound.extend(bind(&body.frame.names, &outer, *argument));
					inner = outer;
				}
				_ => break,
			}
		}
		body.frame.arguments = Rc::new(bound);
		body.record(self.eval);
		Some(Callee {
			lambda,
			frame: body.frame,
		})
	}

	/// Go on at the uses of the parameter that takes the value at hand, or
	/// after the call if calling the function already evaluates it.
	fn parameter(&mut self, mut way: Way<'a>, callee: Callee<'a>) -> Option<Way<'a>> {
		let names = callee.frame.names.clone();
		let parameters = names.parameters(&callee.lambda);
		let pattern = matches!(callee.lambda.param(), Some(ast::Param::Pattern(_)));
		let attribute = way.attribute().map(str::to_owned);
		if pattern && attribute.is_none() {
			// The set as a whole is evaluated for its formals.
			self.settle(&mut way);
			return Some(way);
		}
		let mut found = false;
		for def in parameters {
			let definition = &names.scopes.defs[def];
			let mut inside = way.clone();
			if definition.kind == DefKind::Formal {
				if Some(&definition.name) != attribute.as_ref() {
					continue;
				}
				inside.parts.pop();
			}
			let part = inside.attribute();
			if names.uses_of(def).iter().any(|site| may_read(*site, part)) {
				found = true;
				inside.frame = callee.frame.clone();
				self.uses(inside, def, "argument");
			}
		}
		if found {
			return None;
		}
		way.close(match attribute {
			Some(name) => format!(
				"it is not evaluated: the function it is passed to does not use the argument `{name}`"
			),
			None => "it is not evaluated: the function it is passed to does not use this argument"
				.to_owned(),
		});
		way.parts.clear();
		Some(way)
	}

	/// What a function that the analysis does not know may do.
	fn unknown_callee(
		&mut self,
		frame: &Frame<'a>,
		apply: ast::Apply<'a>,
		child: ast::AnyNode<'a>,
		env: EnvId,
	) -> Option<Obstacle> {
		let (name, arguments) = call(apply);
		let function = whole_call(apply)
			.0
			.map(|function| format!("`{}`", snippet(strip_parens(function).text())))
			.unwrap_or_default();
		for (at, argument) in arguments.into_iter().enumerate() {
			if argument.id() == child.id() {
				continue;
			}
			self.eval.refuel(FUEL);
			let value = self.eval.truth(argument, env);
			let test = Test {
				argument: true,
				certain: value.is_some(),
			};
			let tested = frame.tests(argument, self.subjects, test, ALIASES);
			let quoted = frame.quote(argument);
			let note = match value {
				Some(false) if at == 0 && is_conditional(name) => {
					if tested {
						return Some(Obstacle::Dead);
					}
					format!(
						"the analysis does not know {function}; the usual function of that name does not evaluate this as long as {quoted} is false"
					)
				}
				Some(false) => format!(
					"the analysis does not know {function}, which gets {quoted} too and may not evaluate this while that is false"
				),
				None if tested => format!(
					"the analysis does not know {function}, which may evaluate this only if {quoted} allows it"
				),
				_ => continue,
			};
			return Some(Obstacle::Doubt(Doubt::Other {
				key: (frame.id, apply.id()),
				note,
			}));
		}
		None
	}
}

/// Whether one of the ways is open whatever the conditions on them are. Each
/// is a list of what must hold.
fn covers_everything(ways: &[Vec<Doubt>]) -> bool {
	let mut conditions: Vec<&(u32, String)> = Vec::new();
	let mut wanted = Vec::new();
	'ways: for way in ways {
		let (mut mask, mut values) = (0_u32, 0_u32);
		for doubt in way {
			let Doubt::Condition { key, value, .. } = doubt else {
				continue 'ways;
			};
			let at = conditions
				.iter()
				.position(|known| *known == key)
				.unwrap_or_else(|| {
					conditions.push(key);
					conditions.len() - 1
				});
			if at >= CONDITIONS {
				return false;
			}
			let bit = 1 << at;
			if mask & bit != 0 && (values & bit != 0) != *value {
				// It needs both results of one condition.
				continue 'ways;
			}
			mask |= bit;
			values |= if *value { bit } else { 0 };
		}
		wanted.push((mask, values));
	}
	!wanted.is_empty()
		&& (0..1_u32 << conditions.len())
			.all(|case| wanted.iter().any(|(mask, values)| case & mask == *values))
}

/// What the ways depend on, each way by the first of its doubts.
fn doubts(ways: &[Vec<Doubt>]) -> Vec<String> {
	let mut conditions: Vec<String> = Vec::new();
	let mut notes: Vec<String> = Vec::new();
	for way in ways {
		match way.first() {
			Some(Doubt::Condition { quoted, .. }) if !conditions.contains(quoted) => {
				conditions.push(quoted.clone());
			}
			Some(Doubt::Other { note, .. }) if !notes.contains(note) => notes.push(note.clone()),
			_ => {}
		}
	}
	if !conditions.is_empty() {
		let listed = listed(&conditions, "or");
		notes.push(if notes.is_empty() {
			format!(
				"it fails only if {listed} lets evaluation get here, which the analysis cannot tell"
			)
		} else {
			format!("another use evaluates it only if {listed} allows that")
		});
	}
	notes
}

impl<'a> Reacher<'a> {
	/// Whether evaluating the frame's body always evaluates `node`.
	pub fn is_forced(
		&self,
		eval: &mut Eval<'a, '_>,
		frame: &Frame<'a>,
		node: ast::AnyNode<'a>,
	) -> bool {
		let mut open = vec![node];
		let mut followed = HashSet::new();
		while let Some(mut child) = open.pop() {
			loop {
				if Some(child.id()) == frame.root {
					return true;
				}
				let Some(parent) = child.parent() else {
					break;
				};
				if let Some(expr) = parent.cast::<ast::Expr>() {
					if !self.forces(eval, frame, expr, child) {
						break;
					}
				} else if let Some(binding) = parent.cast::<ast::AttrpathValue>() {
					let def = bound_by(frame, binding);
					if let Some(def) = def
						&& followed.insert(def)
					{
						open.extend_from_slice(frame.names.uses_of(def));
					}
					break;
				} else if let Some(entry) = parent.cast::<ast::PatEntry>() {
					let def = frame
						.passed
						.iter()
						.filter(|(_, passed)| !**passed)
						.map(|(def, _)| *def)
						.find(|def| frame.names.scopes.defs[*def].entry.id() == entry.id());
					if let Some(def) = def
						&& followed.insert(def)
					{
						open.extend_from_slice(frame.names.uses_of(def));
					}
					break;
				} else if parent.cast::<ast::Interpol>().is_none() {
					break;
				}
				child = parent;
			}
		}
		false
	}

	/// Whether evaluating `parent` always evaluates `child`.
	fn forces(
		&self,
		eval: &mut Eval<'a, '_>,
		frame: &Frame<'a>,
		parent: ast::Expr<'a>,
		child: ast::AnyNode<'a>,
	) -> bool {
		let is = |expr: Option<ast::Expr<'a>>| expr.is_some_and(|e| e.id() == child.id());
		let mut truth = |condition: Option<ast::Expr<'a>>| {
			eval.refuel(FUEL);
			eval.truth(condition?, frame.env(&parent)?)
		};
		match parent {
			ast::Expr::Paren(_)
			| ast::Expr::Assert(_)
			| ast::Expr::Str(_)
			| ast::Expr::PathAbs(_)
			| ast::Expr::PathRel(_)
			| ast::Expr::PathHome(_)
			| ast::Expr::UnaryOp(_) => true,
			ast::Expr::LetIn(e) => is(e.body()),
			ast::Expr::With(e) => is(e.body()),
			ast::Expr::Select(e) => is(e.expr()),
			ast::Expr::HasAttr(e) => is(e.expr()),
			ast::Expr::IfElse(e) => {
				is(e.condition())
					|| is(e.body()) && truth(e.condition()) == Some(true)
					|| is(e.else_body()) && truth(e.condition()) == Some(false)
			}
			ast::Expr::BinOp(op) => match op.operator() {
				Some(kind @ (BinOpKind::And | BinOpKind::Or | BinOpKind::Implication)) => {
					is(op.lhs()) || truth(op.lhs()) == Some(!short_circuit(kind).0)
				}
				Some(_) => true,
				None => false,
			},
			ast::Expr::Apply(apply) => {
				if is(apply.lambda()) {
					return true;
				}
				let (function, arguments) = whole_call(apply);
				let index = arguments.iter().position(|a| a.id() == child.id());
				let (Some(function), Some(index), Some(env)) = (function, index, frame.env(&apply))
				else {
					return false;
				};
				eval.refuel(FUEL);
				match eval.eval(function, env) {
					Value::Builtin(name, given) => {
						let arity = crate::builtins::function(name).map_or(0, |(_, n)| n);
						given.is_empty()
							&& arguments.len() >= arity
							&& crate::builtins::evaluates(name, index)
					}
					_ => false,
				}
			}
			_ => false,
		}
	}
}

/// The `let` binding whose whole value `binding` gives.
fn bound_by<'a>(frame: &Frame<'a>, binding: ast::AttrpathValue<'a>) -> Option<DefId> {
	let scope = frame.names.recursive_scope(binding.parent()?)?;
	let mut attrs = binding.attrpath()?.attrs();
	let name = static_attr(&attrs.next()?)?;
	let is_let = frame.names.scopes.scopes[scope].kind == ScopeKind::Let;
	(is_let && attrs.next().is_none()).then(|| frame.names.bound(scope, &name))?
}

/// The body of a function with the arguments of one call.
pub struct Body<'a> {
	pub expr: ast::Expr<'a>,
	pub env: EnvId,
	/// The defaults of formals that the call may leave out.
	pub defaults: Vec<(ast::Expr<'a>, EnvId)>,
	/// How many of the arguments the functions around the body take.
	pub taken: usize,
	pub file: FileId,
	pub frame: Frame<'a>,
}

impl<'a> Body<'a> {
	/// Note the environments in the body for a search of the frame.
	fn record(&mut self, eval: &mut Eval<'a, '_>) {
		let mut envs = Envs::default();
		let parts = [(self.expr, self.env)];
		for (expr, env) in parts.into_iter().chain(self.defaults.iter().copied()) {
			walk(eval, expr, env, &mut |_, node, env| {
				envs.visit(node, env);
				true
			});
		}
		self.frame.envs = Rc::new(envs);
	}
}

/// Whether a use of a value may read attribute `name` of it, or the value
/// itself if there is no name.
fn may_read(site: ast::AnyNode<'_>, name: Option<&str>) -> bool {
	let (Some(parent), Some(name)) = (site.parent(), name) else {
		return true;
	};
	let is_site = |base: Option<ast::Expr<'_>>| base.is_some_and(|base| base.id() == site.id());
	let path = if let Some(has) = parent
		.cast::<ast::HasAttr>()
		.filter(|has| is_site(has.expr()))
	{
		// `s ? a` does not evaluate `s.a`, but `s ? a.b` does.
		if has.attrpath().is_none_or(|path| path.attrs().count() == 1) {
			return false;
		}
		has.attrpath()
	} else if let Some(select) = parent
		.cast::<ast::Select>()
		.filter(|select| is_site(select.expr()))
	{
		select.attrpath()
	} else {
		return true;
	};
	path.and_then(|path| path.attrs().next())
		.and_then(|attr| static_attr(&attr))
		.is_none_or(|first| first == name)
}
