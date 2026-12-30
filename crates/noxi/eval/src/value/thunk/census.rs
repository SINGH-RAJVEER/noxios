//! Read-only ownership census over values reachable from sampled surviving thunks.
//!
//! Each reference-counted allocation the census can enumerate becomes one
//! node: thunk cells, attribute sets, lists, closures (with their captures),
//! `with` stacks, lambdas and partially applied builtins. The
//! census compares each strong count with the number of references found
//! inside the explored graph. Any unexplained reference
//! belongs to an owner outside the graph, such as the VM, an evaluator cache,
//! a native thunk, a builtin's Rust body, or a node the census did
//! not expand. Such nodes, and everything they reach, are live. The remaining
//! nodes are owned only by one another.
//!
//! A lambda owns the values in its constants: nested blueprints, constant
//! thunks and closures, and the callee of a generated mapping lambda. Many
//! thunks share one lambda, so it is a node of its own and each constant
//! counts as one reference however many thunks run the code. The same rule
//! applies to a partially applied builtin and its arguments.
//!
//! Every opaque owner can only make a node look live, never collectible, so
//! truncation and unsupported value kinds keep the result conservative. The
//! census never forces, mutates or frees anything. It holds one temporary
//! strong reference per discovered but unexpanded node and corrects for it.

use std::{
	collections::{BTreeMap, VecDeque},
	mem::{size_of, size_of_val},
	rc::Rc,
	time::Instant,
};

use rustc_hash::FxHashMap;
use serde::Serialize;

use crate::{
	opcode::UpvalueIdx,
	value::{Builtin, Closure, Lambda, NixString, attrs::AttrsRep},
};

use super::{RcCell, ThunkRepr, Upvalues, Value};

type Cell = RcCell<ThunkRepr>;

/// Thunk node budget of the bounded trial in `cycles.rs`.
const TRIAL_THUNK_LIMIT: u64 = 32;
/// Value slot budget of the same trial. Each census edge is one slot, but the
/// trial also counts slots without reference-counted values, so census edges
/// are a lower bound on the slots it would visit. The trial never looks at
/// code, so edges from or to lambdas and partials are not slots.
const TRIAL_SLOT_LIMIT: u64 = 256;
/// Stays below the 2^25-bucket capacity of the pointer index, so the index
/// never doubles to about 1.1 GiB. Override with
/// `NOXI_EVAL_OWNERSHIP_CENSUS_MAX_NODES`.
const DEFAULT_MAX_NODES: usize = 28_000_000;
/// Four outgoing references per node on average; 448 MB of edge storage.
/// Override with `NOXI_EVAL_OWNERSHIP_CENSUS_MAX_EDGES`.
const DEFAULT_MAX_EDGES: usize = 112_000_000;

const SUSPENDED: u8 = 0;
const EVALUATED: u8 = 1;
const NATIVE: u8 = 2;
const BLACKHOLE: u8 = 3;
const BORROWED: u8 = 4;
const ATTRS: u8 = 5;
const LIST: u8 = 6;
const CLOSURE: u8 = 7;
const WITH_STACK: u8 = 8;
const LAMBDA: u8 = 9;
const PARTIAL: u8 = 10;
const KINDS: [&str; 11] = [
	"thunk_suspended",
	"thunk_evaluated",
	"thunk_native",
	"thunk_blackhole",
	"thunk_borrowed",
	"attrs",
	"list",
	"closure",
	"with_stack",
	"lambda",
	"builtin_partial",
];

const STRONG_BUCKETS: [&str; 6] = ["1", "2", "3-4", "5-8", "9-64", "65+"];
const SIZE_BUCKETS: [&str; 6] = ["0", "1", "2-32", "33-256", "257-4096", "4097+"];

#[derive(Clone, Copy, Debug)]
pub(super) struct Limits {
	pub max_nodes: usize,
	pub max_edges: usize,
}

impl Limits {
	/// Enabled by a non-empty `NOXI_EVAL_OWNERSHIP_CENSUS` other than `0`.
	pub(super) fn from_env() -> Option<Self> {
		let enabled = std::env::var_os("NOXI_EVAL_OWNERSHIP_CENSUS")?;
		if enabled.is_empty() || enabled == "0" {
			return None;
		}
		let read = |name: &str, default: usize| {
			std::env::var(name)
				.ok()
				.and_then(|value| value.parse::<usize>().ok())
				.unwrap_or(default)
				.min(u32::MAX as usize - 1)
		};
		Some(Self {
			max_nodes: read("NOXI_EVAL_OWNERSHIP_CENSUS_MAX_NODES", DEFAULT_MAX_NODES),
			max_edges: read("NOXI_EVAL_OWNERSHIP_CENSUS_MAX_EDGES", DEFAULT_MAX_EDGES),
		})
	}
}

#[derive(Debug, Default, Serialize)]
struct RootCensus {
	/// Sampled thunks alive when the census started.
	roots: u64,
	/// Sampled thunks owned only by other explored nodes.
	collectible: u64,
	/// `collectible` scaled by the sampling rate.
	estimated_collectible: u64,
	collectible_by_state: BTreeMap<&'static str, u64>,
}

#[derive(Debug, Default, Serialize)]
struct TypeCensus {
	nodes: u64,
	expanded: u64,
	/// Strong count above one.
	shared: u64,
	/// Shared, with every strong reference found inside the explored graph.
	shared_explained: u64,
	/// Strong references not found inside the explored graph.
	external_references: u64,
	/// Counts per `strong_count_bucket_labels` entry.
	strong_count_buckets: [u64; 6],
	collectible: u64,
	/// Collectible despite a strong count above one; the bounded trial
	/// treats these containers as opaque. It ignores lambdas and builtin partials.
	collectible_shared: u64,
}

#[derive(Debug, Default, Serialize)]
struct Components {
	/// Weakly connected components containing a thunk. Exclude lambdas and
	/// partial applications so sharing code cannot join unrelated cycles.
	/// Cycles through code can therefore span several components.
	count: u64,
	/// Component counts per `size_bucket_labels` entry, by thunk nodes.
	components_by_thunks: [u64; 6],
	/// Thunk nodes per `size_bucket_labels` entry of their component.
	thunks_by_component_thunks: [u64; 6],
	largest_nodes: u64,
	largest_thunks: u64,
	/// Collectible thunks in components with more than 32 thunk nodes.
	thunks_over_thunk_limit: u64,
	/// Collectible thunks in components with more than 256 internal references.
	thunks_over_slot_limit: u64,
	/// Collectible thunks in components that contain a shared container.
	thunks_with_shared_container: u64,
	/// Thunks in components referenced by collectible lambda constants or
	/// partial arguments. These may close a cycle or simply be released with
	/// the code. Unless over a known limit, leave their trial status unknown.
	thunks_held_by_code: u64,
	/// Collectible thunks in components over any of those three limits.
	/// The trial also stops at 128 thunk-to-thunk edges, which is not modelled,
	/// so this count is a lower bound.
	thunks_beyond_trial: u64,
	/// Collectible thunks in the remaining components without references from
	/// lambda constants or partial arguments.
	thunks_within_trial: u64,
}

#[derive(Debug, Serialize)]
pub(super) struct Report {
	max_nodes: u64,
	max_edges: u64,
	/// The first limit reached, if any. Results remain conservative.
	truncated: Option<&'static str>,
	nodes: u64,
	expanded: u64,
	edges: u64,
	explore_ms: u64,
	analyze_ms: u64,
	/// Census data structures only, from container capacities.
	estimated_peak_bytes: u64,
	sample_rate_inverse: u64,
	/// Nodes with more internal than strong references; nonzero indicates a census defect.
	count_mismatches: u64,
	roots: BTreeMap<&'static str, RootCensus>,
	strong_count_bucket_labels: [&'static str; 6],
	types: BTreeMap<&'static str, TypeCensus>,
	/// References into values the census does not traverse, plus dropped edges.
	opaque: BTreeMap<&'static str, u64>,
	/// References between collectible nodes, by source and target kind.
	collectible_edges: BTreeMap<String, u64>,
	size_bucket_labels: [&'static str; 6],
	components: Components,
	/// Requested bytes in production layouts, by kind and then by allocation
	/// size: how many there are, and how many only collectible nodes own.
	storage: BTreeMap<&'static str, BTreeMap<usize, [u64; 2]>>,
	/// Sets by width: sets, bindings, distinct name lists, and the names in
	/// those.
	name_lists: BTreeMap<&'static str, [u64; 4]>,
	/// Sets of at least 4096 bindings by origin: sets, bindings, and how many
	/// of the sets are collectible.
	wide_sets: BTreeMap<String, [u64; 3]>,
	/// Memoized thunks by the type of their value: all, and those with one
	/// owner.
	evaluated: BTreeMap<&'static str, [u64; 2]>,
	/// Strings never freed, their bytes, and those of the interner's table.
	interned: [usize; 3],
}

/// The allocations of the explored nodes.
#[derive(Default)]
struct Storage {
	kinds: Vec<&'static str>,
	/// Allocations of one node: the node, the kind and the size.
	owned: Vec<(u32, u8, u32)>,
	/// Allocations nodes can share, by address: the kind and the size.
	shared: Vec<(u8, u32)>,
	shared_index: FxHashMap<usize, u32>,
	/// Owners of shared allocations, except for repeated ones.
	owners: Vec<(u32, u32)>,
	name_lists: FxHashMap<(u64, usize), u64>,
	/// Sets of at least 4096 bindings, with their number and origin.
	wide: Vec<(u32, usize, String)>,
	evaluated: BTreeMap<&'static str, [u64; 2]>,
}

impl Storage {
	fn kind(&mut self, kind: &'static str) -> u8 {
		let index = self.kinds.iter().position(|known| *known == kind);
		index.unwrap_or_else(|| {
			self.kinds.push(kind);
			self.kinds.len() - 1
		}) as u8
	}

	fn own(&mut self, node: u32, kind: &'static str, bytes: usize) {
		if bytes != 0 {
			let kind = self.kind(kind);
			self.owned.push((node, kind, bytes as u32));
		}
	}

	fn share(&mut self, node: u32, address: usize, kind: &'static str, bytes: usize) {
		if bytes == 0 {
			return;
		}
		let kind = self.kind(kind);
		let next = self.shared.len() as u32;
		let id = *self.shared_index.entry(address).or_insert(next);
		if id == next {
			self.shared.push((kind, bytes as u32));
		}
		if self.owners.last() != Some(&(node, id)) {
			self.owners.push((node, id));
		}
	}

	fn string(&mut self, node: u32, string: &NixString) {
		string.storage(&mut |address, kind, bytes| self.share(node, address, kind, bytes));
	}

	fn value(&mut self, node: u32, value: &Value) {
		match value {
			Value::String(string) => self.string(node, string),
			Value::Path(path) | Value::UnresolvedPath(path) => {
				self.own(node, "path", size_of::<std::path::PathBuf>());
				self.own(node, "path", path.capacity());
			}
			_ => {}
		}
	}

	fn captures(&mut self, node: u32, upvalues: &Upvalues) {
		let values = upvalues.static_upvalues();
		if upvalues.shared_with_stack().is_some() {
			self.own(
				node,
				"captures_with",
				size_of::<(Box<[Value]>, Rc<[Value]>)>(),
			);
		}
		// One capture without a `with` stack is stored inline.
		if values.len() > 1 || upvalues.shared_with_stack().is_some() {
			self.own(node, "captures", size_of_val(values));
		}
		for value in values {
			self.value(node, value);
		}
	}

	fn report(self, live: &[bool], report: &mut Report) {
		let mut add = |kind: u8, bytes: u32, collectible: bool| {
			let sizes = report.storage.entry(self.kinds[kind as usize]).or_default();
			let counts = sizes.entry(bytes as usize).or_default();
			counts[0] += 1;
			counts[1] += u64::from(collectible);
		};
		for &(node, kind, bytes) in &self.owned {
			add(kind, bytes, !live[node as usize]);
		}
		let mut shared_live = vec![false; self.shared.len()];
		for &(node, id) in &self.owners {
			shared_live[id as usize] |= live[node as usize];
		}
		for (&(kind, bytes), live) in self.shared.iter().zip(shared_live) {
			add(kind, bytes, !live);
		}
		for (&(_, width), &sets) in &self.name_lists {
			let label = match width {
				0..=1 => "0-1",
				2..=4 => "2-4",
				5..=16 => "5-16",
				17..=64 => "17-64",
				65..=4095 => "65-4095",
				_ => "4096+",
			};
			let totals = report.name_lists.entry(label).or_default();
			totals[0] += sets;
			totals[1] += sets * width as u64;
			totals[2] += 1;
			totals[3] += width as u64;
		}
		for (node, width, origin) in self.wide {
			let totals = report.wide_sets.entry(origin).or_default();
			totals[0] += 1;
			totals[1] += width as u64;
			totals[2] += u64::from(!live[node as usize]);
		}
		report.evaluated = self.evaluated;
	}
}

/// A discovered node awaiting expansion. The clone keeps it alive while the
/// census runs and is excluded from the recorded strong count.
enum Pending {
	Thunk(Cell),
	Attrs(Rc<AttrsRep>),
	List(Rc<Vec<Value>>),
	Closure(Rc<Closure>),
	WithStack(Rc<[Value]>),
	Lambda(Rc<Lambda>),
	Partial(Builtin),
}

struct Graph {
	limits: Limits,
	index: FxHashMap<usize, u32>,
	strong: Vec<u32>,
	internal: Vec<u32>,
	kind: Vec<u8>,
	/// Nodes are expanded in index order, so edges form compressed rows.
	offsets: Vec<u32>,
	edges: Vec<u32>,
	pending: VecDeque<Pending>,
	peak_pending_capacity: usize,
	truncated: Option<&'static str>,
	opaque: BTreeMap<&'static str, u64>,
	storage: Storage,
}

/// A reference-counted node: thunk cells and `Rc`s.
trait Counted {
	/// The node identity.
	fn key(&self) -> usize;
	fn strong_count(&self) -> usize;
}

impl<T: ?Sized> Counted for Rc<T> {
	fn key(&self) -> usize {
		Rc::as_ptr(self).cast::<()>() as usize
	}

	fn strong_count(&self) -> usize {
		Rc::strong_count(self)
	}
}

impl Counted for Cell {
	fn key(&self) -> usize {
		RcCell::as_ptr(self).cast::<()>() as usize
	}

	fn strong_count(&self) -> usize {
		RcCell::strong_count(self)
	}
}

fn key(rc: &impl Counted) -> usize {
	rc.key()
}

fn thunk_kind(cell: &Cell) -> u8 {
	match cell.try_borrow().as_deref() {
		Ok(ThunkRepr::Suspended { .. }) => SUSPENDED,
		Ok(ThunkRepr::Evaluated(_)) => EVALUATED,
		Ok(ThunkRepr::Native(_)) => NATIVE,
		Ok(ThunkRepr::Blackhole { .. }) => BLACKHOLE,
		Err(_) => BORROWED,
	}
}

/// The bounded trial cannot visit lambda constants or partial arguments.
fn is_code(kind: u8) -> bool {
	matches!(kind, LAMBDA | PARTIAL)
}

fn is_thunk(kind: u8) -> bool {
	kind <= BORROWED
}

fn strong_bucket(strong: u32) -> usize {
	match strong {
		0..=1 => 0,
		2 => 1,
		3..=4 => 2,
		5..=8 => 3,
		9..=64 => 4,
		_ => 5,
	}
}

fn size_bucket(size: u64) -> usize {
	match size {
		0 => 0,
		1 => 1,
		2..=32 => 2,
		33..=256 => 3,
		257..=4096 => 4,
		_ => 5,
	}
}

impl Graph {
	fn new(limits: Limits) -> Self {
		Self {
			limits,
			index: FxHashMap::default(),
			strong: Vec::new(),
			internal: Vec::new(),
			kind: Vec::new(),
			offsets: Vec::new(),
			edges: Vec::new(),
			pending: VecDeque::new(),
			peak_pending_capacity: 0,
			truncated: None,
			opaque: BTreeMap::new(),
			storage: Storage::default(),
		}
	}

	fn note(&mut self, label: &'static str) {
		let count = self.opaque.entry(label).or_default();
		*count = count.saturating_add(1);
	}

	/// Register an absent node. `strong` must exclude the census's own clone.
	fn add(&mut self, key: usize, strong: usize, kind: u8, pending: Pending) -> Option<u32> {
		if self.strong.len() >= self.limits.max_nodes {
			self.truncated.get_or_insert("nodes");
			self.note("edges_beyond_node_limit");
			return None;
		}
		let id = self.strong.len() as u32;
		self.index.insert(key, id);
		self.strong.push(u32::try_from(strong).unwrap_or(u32::MAX));
		self.internal.push(0);
		self.kind.push(kind);
		self.pending.push_back(pending);
		self.peak_pending_capacity = self.peak_pending_capacity.max(self.pending.capacity());
		Some(id)
	}

	/// Record one strong reference held by the node being expanded.
	fn link(
		&mut self,
		rc: &impl Counted,
		kind: impl FnOnce() -> u8,
		pending: impl FnOnce() -> Pending,
	) {
		if self.edges.len() >= self.limits.max_edges {
			self.truncated.get_or_insert("edges");
			self.note("edges_beyond_edge_limit");
			return;
		}
		let key = key(rc);
		let id = match self.index.get(&key) {
			Some(&id) => id,
			None => {
				// Read the count before the census clones the reference.
				let strong = rc.strong_count();
				match self.add(key, strong, kind(), pending()) {
					Some(id) => id,
					None => return,
				}
			}
		};
		let internal = &mut self.internal[id as usize];
		*internal = internal.saturating_add(1);
		self.edges.push(id);
	}

	fn value(&mut self, value: &Value) {
		match value {
			Value::Thunk(thunk) => self.link(
				&thunk.0,
				|| thunk_kind(&thunk.0),
				|| Pending::Thunk(thunk.0.clone()),
			),
			Value::Attrs(attrs) => {
				self.link(&*attrs.0, || ATTRS, || Pending::Attrs(Rc::clone(&attrs.0)))
			}
			Value::List(list) => {
				let storage = list.shared_storage();
				self.link(storage, || LIST, || Pending::List(Rc::clone(storage)))
			}
			Value::Closure(closure) => {
				self.link(closure, || CLOSURE, || Pending::Closure(Rc::clone(closure)))
			}
			Value::Builtin(builtin) if !builtin.partials().is_empty() => {
				self.link(
					builtin.allocation(),
					|| PARTIAL,
					|| Pending::Partial(builtin.clone()),
				);
			}
			Value::Builtin(_) => self.note("builtin_values"),
			Value::Blueprint(lambda) => self.lambda(lambda),
			Value::Catchable(_) => self.note("catchable_values"),
			Value::DeferredUpvalue(_) => self.note("deferred_upvalues"),
			_ => {}
		}
	}

	fn lambda(&mut self, lambda: &Rc<Lambda>) {
		self.link(lambda, || LAMBDA, || Pending::Lambda(Rc::clone(lambda)));
	}

	fn captures(&mut self, upvalues: &Upvalues) {
		for i in 0..upvalues.len() {
			self.value(&upvalues[UpvalueIdx(i)]);
		}
		if let Some(stack) = upvalues.shared_with_stack() {
			self.link(
				stack,
				|| WITH_STACK,
				|| Pending::WithStack(Rc::clone(stack)),
			);
		}
	}

	fn expand(&mut self, pending: Pending) {
		self.offsets.push(self.edges.len() as u32);
		self.store(self.offsets.len() as u32 - 1, &pending);
		match &pending {
			Pending::Thunk(cell) => {
				// Borrowed and blackholed cells are live owners whose
				// references stay unexplained.
				let Ok(repr) = cell.try_borrow() else { return };
				match &*repr {
					ThunkRepr::Suspended { lambda, upvalues } => {
						self.captures(upvalues);
						self.lambda(lambda);
					}
					ThunkRepr::Evaluated(value) => self.value(value),
					ThunkRepr::Native(_) => self.note("native_thunks"),
					ThunkRepr::Blackhole { .. } => {}
				}
			}
			Pending::Attrs(rep) => match &**rep {
				AttrsRep::Empty => {}
				AttrsRep::KV { name, value } => {
					self.value(name);
					self.value(value);
				}
				AttrsRep::Map { values, .. } => {
					for value in values {
						self.value(value);
					}
				}
				AttrsRep::Layered { base, top, .. } => {
					for attrs in [base, top] {
						self.link(&*attrs.0, || ATTRS, || Pending::Attrs(Rc::clone(&attrs.0)));
					}
				}
			},
			Pending::List(list) => {
				for value in list.iter() {
					self.value(value);
				}
			}
			Pending::Closure(closure) => {
				self.captures(&closure.upvalues);
				self.lambda(&closure.lambda);
			}
			Pending::WithStack(stack) => {
				for value in stack.iter() {
					self.value(value);
				}
			}
			Pending::Partial(builtin) => {
				for argument in builtin.partials() {
					self.value(argument);
				}
			}
			// The constants are the only values a lambda holds.
			Pending::Lambda(lambda) => {
				for value in &lambda.chunk.constants {
					self.value(value);
				}
			}
		}
	}

	/// Record the allocations of a node in their production layouts.
	fn store(&mut self, node: u32, pending: &Pending) {
		let storage = &mut self.storage;
		match pending {
			Pending::Thunk(cell) => {
				let word = size_of::<usize>();
				let kind = KINDS[self.kind[node as usize] as usize];
				storage.own(node, kind, word + size_of::<ThunkRepr>());
				match cell.try_borrow().as_deref() {
					Ok(ThunkRepr::Suspended { upvalues, .. }) => storage.captures(node, upvalues),
					Ok(ThunkRepr::Evaluated(value)) => {
						storage.value(node, value);
						let counts = storage.evaluated.entry(value.type_of()).or_default();
						counts[0] += 1;
						counts[1] += u64::from(self.strong[node as usize] == 1);
					}
					_ => {}
				}
			}
			Pending::Attrs(rep) => {
				let kind = match &**rep {
					AttrsRep::Map { .. } => "set_map",
					AttrsRep::KV { .. } => "set_name_value",
					AttrsRep::Layered { .. } => "set_layered",
					AttrsRep::Empty => "set_empty",
				};
				storage.own(node, kind, 2 * size_of::<usize>() + size_of::<AttrsRep>());
				match &**rep {
					AttrsRep::Map { values, .. } => {
						for (name, value) in rep.bindings() {
							storage.string(node, name);
							storage.value(node, value);
						}
						let census = rep.census(&mut |address, kind, bytes| match address {
							Some(address) => storage.share(node, address, kind, bytes),
							None => storage.own(node, kind, bytes),
						});
						if let Some(census) = census {
							let list = (census.names, values.len());
							*storage.name_lists.entry(list).or_default() += 1;
							if let Some(origin) = census.wide {
								storage.wide.push((node, values.len(), origin));
							}
						}
					}
					AttrsRep::KV { name, value } => {
						storage.value(node, name);
						storage.value(node, value);
					}
					_ => {}
				}
			}
			Pending::List(list) => {
				storage.own(node, "list_header", 16 + size_of::<Vec<Value>>());
				storage.own(node, "list_elements", list.capacity() * size_of::<Value>());
				list.iter().for_each(|value| storage.value(node, value));
			}
			Pending::Closure(closure) => {
				storage.own(node, "closure", 16 + size_of::<Closure>());
				storage.captures(node, &closure.upvalues);
			}
			Pending::WithStack(stack) => {
				storage.own(node, "with_stack", 16 + size_of_val::<[Value]>(stack));
				stack.iter().for_each(|value| storage.value(node, value));
			}
			Pending::Lambda(lambda) => {
				for (kind, bytes) in lambda.storage().into_iter().chain(lambda.chunk.storage()) {
					storage.own(node, kind, bytes);
				}
				for value in &lambda.chunk.constants {
					storage.value(node, value);
				}
			}
			Pending::Partial(builtin) => {
				let partials = builtin.partials();
				storage.own(node, "builtin_partial", size_of_val(partials));
				partials.iter().for_each(|value| storage.value(node, value));
			}
		}
	}

	fn bytes(&self) -> usize {
		self.index.capacity() * (size_of::<(usize, u32)>() + 1)
			+ self.strong.capacity() * size_of::<u32>()
			+ self.internal.capacity() * size_of::<u32>()
			+ self.kind.capacity()
			+ self.offsets.capacity() * size_of::<u32>()
			+ self.edges.capacity() * size_of::<u32>()
			+ self.peak_pending_capacity * size_of::<Pending>()
	}
}

#[derive(Default)]
struct Group {
	nodes: u64,
	thunks: u64,
	/// References between collectible nodes other than code, attributed to
	/// the source.
	edges: u64,
	/// Contains a container with a strong count above one.
	shared: bool,
	/// Referred to by a collectible lambda or partial application.
	held_by_code: bool,
}

/// Outgoing references of `node`; empty for unexpanded nodes.
fn row<'a>(edges: &'a [u32], offsets: &[u32], expanded: usize, node: usize) -> &'a [u32] {
	if node < expanded {
		&edges[offsets[node] as usize..offsets[node + 1] as usize]
	} else {
		&[]
	}
}

fn find(parent: &mut [u32], mut node: u32) -> u32 {
	while parent[node as usize] != node {
		let grandparent = parent[parent[node as usize] as usize];
		parent[node as usize] = grandparent;
		node = grandparent;
	}
	node
}

/// Explore everything reachable from `roots`, within `limits`, and classify it.
pub(super) fn run(
	roots: Vec<(&'static str, Cell)>,
	limits: Limits,
	sample_rate_inverse: u64,
) -> Report {
	let started = Instant::now();
	let mut graph = Graph::new(limits);
	let mut root_ids = Vec::with_capacity(roots.len());
	for (label, cell) in roots {
		let key = key(&cell);
		if graph.index.contains_key(&key) {
			continue;
		}
		// Exclude the upgraded sample reference held by this function.
		let strong = RcCell::strong_count(&cell) - 1;
		let kind = thunk_kind(&cell);
		if let Some(id) = graph.add(key, strong, kind, Pending::Thunk(cell)) {
			root_ids.push((label, id));
		}
	}

	while let Some(pending) = graph.pending.pop_front() {
		if graph.edges.len() >= graph.limits.max_edges {
			graph.truncated.get_or_insert("edges");
			break;
		}
		graph.expand(pending);
	}
	// Release every census clone before classification.
	graph.pending = VecDeque::new();
	graph.offsets.push(graph.edges.len() as u32);
	let explore_bytes = graph.bytes();
	graph.index = FxHashMap::default();
	let explore_ms = started.elapsed().as_millis() as u64;

	let started = Instant::now();
	let mut report = analyze(graph, &root_ids, sample_rate_inverse);
	report.explore_ms = explore_ms;
	report.analyze_ms = started.elapsed().as_millis() as u64;
	report.estimated_peak_bytes = report.estimated_peak_bytes.max(explore_bytes as u64);
	report
}

fn analyze(graph: Graph, root_ids: &[(&'static str, u32)], sample_rate_inverse: u64) -> Report {
	let Graph {
		limits,
		strong,
		internal,
		kind,
		offsets,
		edges,
		truncated,
		opaque,
		storage,
		..
	} = graph;
	let nodes = strong.len();
	let expanded = offsets.len() - 1;
	let targets = |node: usize| row(&edges, &offsets, expanded, node);

	// Unexplained owners and active cells root the live set.
	let mut live = vec![false; nodes];
	let mut stack = Vec::new();
	let mut count_mismatches = 0;
	for node in 0..nodes {
		if internal[node] > strong[node] {
			count_mismatches += 1;
		}
		if strong[node] != internal[node] || matches!(kind[node], BLACKHOLE | BORROWED) {
			live[node] = true;
			stack.push(node as u32);
		}
	}
	while let Some(node) = stack.pop() {
		for &target in targets(node as usize) {
			if !live[target as usize] {
				live[target as usize] = true;
				stack.push(target);
			}
		}
	}

	let mut types: BTreeMap<&'static str, TypeCensus> = BTreeMap::new();
	for node in 0..nodes {
		let census = types.entry(KINDS[kind[node] as usize]).or_default();
		let external = strong[node].saturating_sub(internal[node]);
		census.nodes += 1;
		census.expanded += u64::from(node < expanded);
		census.external_references += u64::from(external);
		census.strong_count_buckets[strong_bucket(strong[node])] += 1;
		if strong[node] > 1 {
			census.shared += 1;
			census.shared_explained += u64::from(external == 0);
		}
		if !live[node] {
			census.collectible += 1;
			census.collectible_shared += u64::from(strong[node] > 1);
		}
	}

	let mut roots: BTreeMap<&'static str, RootCensus> = BTreeMap::new();
	for &(label, id) in root_ids {
		let census = roots.entry(label).or_default();
		census.roots += 1;
		if !live[id as usize] {
			census.collectible += 1;
			census.estimated_collectible += sample_rate_inverse;
			*census
				.collectible_by_state
				.entry(KINDS[kind[id as usize] as usize])
				.or_default() += 1;
		}
	}

	let mut parent: Vec<u32> = (0..nodes as u32).collect();
	let mut families = [[0u64; KINDS.len()]; KINDS.len()];
	for from in 0..expanded {
		if live[from] {
			continue;
		}
		for &to in targets(from) {
			if live[to as usize] {
				continue;
			}
			families[kind[from] as usize][kind[to as usize] as usize] += 1;
			if is_code(kind[from]) || is_code(kind[to as usize]) {
				continue;
			}
			let (a, b) = (find(&mut parent, from as u32), find(&mut parent, to));
			if a != b {
				parent[a.max(b) as usize] = a.min(b);
			}
		}
	}
	let mut collectible_edges = BTreeMap::new();
	for (from, row) in families.iter().enumerate() {
		for (to, &count) in row.iter().enumerate() {
			if count != 0 {
				collectible_edges.insert(format!("{}->{}", KINDS[from], KINDS[to]), count);
			}
		}
	}

	let mut groups: FxHashMap<u32, Group> = FxHashMap::default();
	for node in 0..nodes {
		if live[node] || is_code(kind[node]) {
			continue;
		}
		let group = groups.entry(find(&mut parent, node as u32)).or_default();
		group.nodes += 1;
		if is_thunk(kind[node]) {
			group.thunks += 1;
		} else if strong[node] > 1 {
			group.shared = true;
		}
	}
	for from in 0..expanded {
		if live[from] {
			continue;
		}
		if is_code(kind[from]) {
			for &to in targets(from) {
				if !live[to as usize] && !is_code(kind[to as usize]) {
					let root = find(&mut parent, to);
					groups
						.get_mut(&root)
						.expect("collectible node has a group")
						.held_by_code = true;
				}
			}
			continue;
		}
		let inside = targets(from)
			.iter()
			.filter(|&&to| !live[to as usize] && !is_code(kind[to as usize]))
			.count() as u64;
		if inside != 0 {
			let root = find(&mut parent, from as u32);
			groups
				.get_mut(&root)
				.expect("collectible node has a group")
				.edges += inside;
		}
	}
	// Constants without thunks, such as a function that captures nothing, are
	// part of the code that owns them.
	groups.retain(|_, group| group.thunks != 0);
	let mut components = Components {
		count: groups.len() as u64,
		..Components::default()
	};
	for group in groups.values() {
		let thunks = group.thunks;
		components.components_by_thunks[size_bucket(thunks)] += 1;
		components.thunks_by_component_thunks[size_bucket(thunks)] += thunks;
		components.largest_nodes = components.largest_nodes.max(group.nodes);
		components.largest_thunks = components.largest_thunks.max(thunks);
		if thunks > TRIAL_THUNK_LIMIT {
			components.thunks_over_thunk_limit += thunks;
		}
		if group.edges > TRIAL_SLOT_LIMIT {
			components.thunks_over_slot_limit += thunks;
		}
		if group.shared {
			components.thunks_with_shared_container += thunks;
		}
		if group.held_by_code {
			components.thunks_held_by_code += thunks;
		}
		if thunks > TRIAL_THUNK_LIMIT || group.edges > TRIAL_SLOT_LIMIT || group.shared {
			components.thunks_beyond_trial += thunks;
		} else if !group.held_by_code {
			components.thunks_within_trial += thunks;
		}
	}

	let analyze_bytes = strong.capacity() * size_of::<u32>()
		+ internal.capacity() * size_of::<u32>()
		+ kind.capacity()
		+ offsets.capacity() * size_of::<u32>()
		+ edges.capacity() * size_of::<u32>()
		+ live.capacity()
		+ parent.capacity() * size_of::<u32>()
		+ groups.capacity() * (size_of::<(u32, Group)>() + 1);

	let mut report = Report {
		max_nodes: limits.max_nodes as u64,
		max_edges: limits.max_edges as u64,
		truncated,
		nodes: nodes as u64,
		expanded: expanded as u64,
		edges: edges.len() as u64,
		explore_ms: 0,
		analyze_ms: 0,
		estimated_peak_bytes: analyze_bytes as u64,
		sample_rate_inverse,
		count_mismatches,
		roots,
		strong_count_bucket_labels: STRONG_BUCKETS,
		types,
		opaque,
		collectible_edges,
		size_bucket_labels: SIZE_BUCKETS,
		components,
		storage: BTreeMap::new(),
		name_lists: BTreeMap::new(),
		wide_sets: BTreeMap::new(),
		evaluated: BTreeMap::new(),
		interned: NixString::interner_storage(),
	};
	storage.report(&live, &mut report);
	report
}

#[cfg(test)]
mod tests {
	use super::super::cell::Weak;

	use super::*;
	use crate::{
		SourceCode,
		value::{Builtin, Thunk},
	};

	const LIMITS: Limits = Limits {
		max_nodes: 1024,
		max_edges: 4096,
	};

	fn thunk() -> Thunk {
		let source = SourceCode::default();
		let file = source.add_file("census-test".into(), "".into());
		Thunk::new_suspended(Rc::new(Lambda::default()), file.span)
	}

	fn capture(from: &Thunk, to: &[&Thunk]) {
		*from.upvalues_mut() = Upvalues::from_raw_parts(
			to.iter()
				.map(|thunk| Value::Thunk((*thunk).clone()))
				.collect(),
			None,
		);
	}

	fn census(root: &Weak<ThunkRepr>, limits: Limits) -> Report {
		run(vec![("test", root.upgrade().unwrap())], limits, 1024)
	}

	/// Break the test cycle so the test does not leak it.
	fn release(root: &Weak<ThunkRepr>) {
		if let Some(cell) = root.upgrade() {
			*cell.borrow_mut() = ThunkRepr::Evaluated(Value::Null);
		}
	}

	#[test]
	fn mutual_cycle_is_collectible_only_after_external_alias_drops() {
		let a = thunk();
		let b = thunk();
		capture(&a, &[&b]);
		capture(&b, &[&a]);
		let a_weak = RcCell::downgrade(&a.0);
		drop(a);
		assert_eq!(census(&a_weak, LIMITS).roots["test"].collectible, 0);

		drop(b);
		let report = census(&a_weak, LIMITS);
		assert_eq!(report.truncated, None);
		assert_eq!(report.count_mismatches, 0);
		assert_eq!(report.roots["test"].collectible, 1);
		assert_eq!(report.types["thunk_suspended"].collectible, 2);
		assert_eq!(report.components.count, 1);
		assert_eq!(report.components.largest_thunks, 2);
		assert_eq!(report.components.thunks_within_trial, 2);
		// The census released nothing.
		assert_eq!(a_weak.strong_count(), 1);
		release(&a_weak);
		assert_eq!(a_weak.strong_count(), 0);
	}

	#[test]
	fn shared_container_owned_inside_the_cycle_is_collectible() {
		let root = thunk();
		let list = Value::List(vec![Value::Thunk(root.clone())].into());
		let attrs = Value::Attrs(
			[("x", list.clone()), ("y", list.clone())]
				.into_iter()
				.collect(),
		);
		*root.0.borrow_mut() = ThunkRepr::Evaluated(attrs);
		let weak = RcCell::downgrade(&root.0);
		drop(root);
		assert_eq!(census(&weak, LIMITS).roots["test"].collectible, 0);

		drop(list);
		let report = census(&weak, LIMITS);
		assert_eq!(report.roots["test"].collectible, 1);
		let lists = &report.types["list"];
		assert_eq!(
			(
				lists.shared,
				lists.shared_explained,
				lists.collectible_shared
			),
			(1, 1, 1)
		);
		assert_eq!(report.components.thunks_with_shared_container, 1);
		assert_eq!(report.components.thunks_beyond_trial, 1);
		release(&weak);
		assert_eq!(weak.strong_count(), 0);
	}

	#[test]
	fn node_limit_keeps_the_census_conservative() {
		let a = thunk();
		let b = thunk();
		capture(&a, &[&b]);
		capture(&b, &[&a]);
		let a_weak = RcCell::downgrade(&a.0);
		drop((a, b));
		let report = census(
			&a_weak,
			Limits {
				max_nodes: 1,
				max_edges: 16,
			},
		);
		assert_eq!(report.truncated, Some("nodes"));
		assert_eq!(report.roots["test"].collectible, 0);
		release(&a_weak);
		assert_eq!(a_weak.strong_count(), 0);
	}

	fn span() -> codemap::Span {
		SourceCode::default()
			.add_file("census-test".into(), "".into())
			.span
	}

	/// A function value that captures `thunk`.
	fn function(thunk: &Thunk) -> Value {
		Value::Closure(Rc::new(Closure::new_with_upvalues(
			Upvalues::from_single(Value::Thunk(thunk.clone())),
			Rc::new(Lambda::default()),
		)))
	}

	fn lambda_with_constants(constants: Vec<Value>) -> Rc<Lambda> {
		let mut lambda = Lambda::default();
		lambda.chunk.constants = constants;
		Rc::new(lambda)
	}

	/// Suspend `thunk` on `lambda`, capturing `values`.
	fn suspend(thunk: &Thunk, lambda: Rc<Lambda>, values: Vec<Value>) {
		*thunk.0.borrow_mut() = ThunkRepr::Suspended {
			lambda,
			upvalues: Upvalues::from_raw_parts(values, None),
		};
	}

	#[test]
	fn mapped_callee_cycle_is_collectible_only_after_the_lambda_alias_drops() {
		// The list holds two applications of a function that captures the list.
		let root = thunk();
		let lambda = Thunk::map_lambda(function(&root), span());
		let elements: Vec<Value> = (0..2)
			.map(|i| Value::Thunk(Thunk::mapped_value(lambda.clone(), Value::Integer(i))))
			.collect();
		*root.0.borrow_mut() = ThunkRepr::Evaluated(Value::List(elements.into()));
		let weak = RcCell::downgrade(&root.0);
		drop(root);

		let report = census(&weak, LIMITS);
		assert_eq!(report.roots["test"].collectible, 0);
		// The callee's own lambda is a node too.
		assert_eq!(report.types["lambda"].nodes, 2);
		assert_eq!(report.types["lambda"].external_references, 1);
		assert_eq!(Rc::strong_count(&lambda), 3);

		drop(lambda);
		let report = census(&weak, LIMITS);
		assert_eq!(report.truncated, None);
		assert_eq!(report.count_mismatches, 0);
		assert_eq!(report.roots["test"].collectible, 1);
		assert_eq!(report.types["lambda"].collectible, 2);
		assert_eq!(report.types["lambda"].collectible_shared, 1);
		// Both elements run the code, but it holds the callee once.
		assert_eq!(report.collectible_edges["thunk_suspended->lambda"], 2);
		assert_eq!(report.collectible_edges["lambda->closure"], 1);
		assert_eq!(report.components.count, 1);
		assert_eq!(report.components.largest_thunks, 3);
		assert_eq!(report.components.thunks_with_shared_container, 0);
		assert_eq!(report.components.thunks_held_by_code, 3);
		assert_eq!(report.components.thunks_beyond_trial, 0);
		assert_eq!(report.components.thunks_within_trial, 0);
		assert_eq!(weak.strong_count(), 1);
		release(&weak);
		assert_eq!(weak.strong_count(), 0);
	}

	#[test]
	fn nested_blueprint_constants_are_traversed() {
		let root = thunk();
		let inner = lambda_with_constants(vec![Value::Thunk(root.clone())]);
		let outer = lambda_with_constants(vec![Value::Blueprint(inner)]);
		suspend(&root, outer, vec![]);
		let weak = RcCell::downgrade(&root.0);
		assert_eq!(census(&weak, LIMITS).roots["test"].collectible, 0);

		drop(root);
		let report = census(&weak, LIMITS);
		assert_eq!(report.count_mismatches, 0);
		assert_eq!(report.roots["test"].collectible, 1);
		assert_eq!(report.collectible_edges["lambda->lambda"], 1);
		assert_eq!(report.collectible_edges["lambda->thunk_suspended"], 1);
		release(&weak);
		assert_eq!(weak.strong_count(), 0);
	}

	#[test]
	fn constant_thunk_released_with_its_code_is_not_beyond_the_trial() {
		let root = thunk();
		let lambda = lambda_with_constants(vec![Value::Thunk(thunk())]);
		suspend(&root, lambda, vec![Value::Thunk(root.clone())]);
		let weak = RcCell::downgrade(&root.0);
		drop(root);
		let report = census(&weak, LIMITS);
		assert_eq!(report.count_mismatches, 0);
		assert_eq!(report.types["thunk_suspended"].collectible, 2);
		assert_eq!(report.components.count, 2);
		assert_eq!(report.components.thunks_within_trial, 1);
		assert_eq!(report.components.thunks_held_by_code, 1);
		assert_eq!(report.components.thunks_beyond_trial, 0);
		release(&weak);
		assert_eq!(weak.strong_count(), 0);
	}

	#[test]
	fn cycles_that_only_share_code_stay_separate_components() {
		// The constant holds no thunk, so it leaves the cycles independent.
		let lambda = lambda_with_constants(vec![Value::List(vec![Value::Null].into())]);
		let cells: Vec<_> = (0..2)
			.map(|_| {
				let root = thunk();
				suspend(&root, lambda.clone(), vec![Value::Thunk(root.clone())]);
				RcCell::downgrade(&root.0)
			})
			.collect();
		drop(lambda);

		// One cycle alone leaves the other's reference to the code unexplained.
		let report = census(&cells[0], LIMITS);
		assert_eq!(report.roots["test"].collectible, 1);
		assert_eq!(report.types["lambda"].collectible, 0);

		let roots = cells
			.iter()
			.map(|weak| ("test", weak.upgrade().unwrap()))
			.collect();
		let report = run(roots, LIMITS, 1);
		assert_eq!(report.count_mismatches, 0);
		assert_eq!(report.roots["test"].collectible, 2);
		assert_eq!(report.types["lambda"].collectible_shared, 1);
		assert_eq!(report.components.count, 2);
		assert_eq!(report.components.largest_nodes, 1);
		assert_eq!(report.components.thunks_with_shared_container, 0);
		assert_eq!(report.components.thunks_held_by_code, 0);
		assert_eq!(report.components.thunks_within_trial, 2);
		for weak in &cells {
			release(weak);
			assert_eq!(weak.strong_count(), 0);
		}
	}

	#[test]
	fn active_thunk_keeps_a_cycle_through_constants_live() {
		for borrowed in [false, true] {
			let root = thunk();
			let active = thunk();
			if !borrowed {
				*active.0.borrow_mut() = ThunkRepr::Blackhole {
					forced_at: span(),
					origin: None,
				};
			}
			// The active thunk's only owner is the cycle's own code. Its
			// representation refers to the cycle when it is merely borrowed.
			let constants = vec![Value::Thunk(root.clone()), Value::Thunk(active.clone())];
			suspend(&root, lambda_with_constants(constants), vec![]);
			if borrowed {
				capture(&active, &[&root]);
			}
			let root_weak = RcCell::downgrade(&root.0);
			let active_weak = RcCell::downgrade(&active.0);
			drop((root, active));

			// Upgrade only to borrow: a second owner would itself keep the
			// blackhole live.
			let cell = borrowed.then(|| active_weak.upgrade().unwrap());
			let guard = cell.as_ref().map(|cell| cell.borrow_mut());
			let report = census(&root_weak, LIMITS);
			drop(guard);
			drop(cell);
			let kind = if borrowed {
				"thunk_borrowed"
			} else {
				"thunk_blackhole"
			};
			assert_eq!(report.types[kind].nodes, 1);
			assert_eq!(report.types[kind].collectible, 0);
			// The borrowed thunk's hidden reference keeps the root live. A
			// blackhole holds no references of its own.
			assert_eq!(report.roots["test"].collectible, u64::from(!borrowed));
			release(&root_weak);
			assert_eq!(root_weak.strong_count(), 0);
			assert_eq!(active_weak.strong_count(), 0);
		}
	}

	#[test]
	fn builtin_partial_shared_by_constants_counts_its_argument_once() {
		let root = thunk();
		let mut builtin = Builtin::new("census-test", None, 2, |_| unreachable!());
		builtin.apply_arg(Value::Thunk(root.clone()));
		let alias = builtin.clone();
		let lambda = lambda_with_constants(vec![
			Value::Builtin(builtin.clone()),
			Value::Builtin(builtin),
		]);
		suspend(&root, lambda, vec![]);
		let weak = RcCell::downgrade(&root.0);
		drop(root);
		let report = census(&weak, LIMITS);
		assert_eq!(report.count_mismatches, 0);
		assert_eq!(report.roots["test"].collectible, 0);
		drop(alias);
		let report = census(&weak, LIMITS);
		assert_eq!(report.count_mismatches, 0);
		assert_eq!(report.types["builtin_partial"].collectible_shared, 1);
		assert_eq!(report.roots["test"].collectible, 1);
		assert_eq!(report.components.thunks_held_by_code, 1);
		assert_eq!(report.components.thunks_within_trial, 0);
		release(&weak);
		assert_eq!(weak.strong_count(), 0);
	}

	#[test]
	fn edge_limit_within_constants_keeps_the_census_conservative() {
		let root = thunk();
		let constants = vec![Value::Thunk(root.clone()), Value::Thunk(root.clone())];
		suspend(&root, lambda_with_constants(constants), vec![]);
		let weak = RcCell::downgrade(&root.0);
		drop(root);
		// One edge to the lambda and the first of its two constants.
		let report = census(
			&weak,
			Limits {
				max_nodes: 16,
				max_edges: 2,
			},
		);
		assert_eq!(report.truncated, Some("edges"));
		assert_eq!(report.opaque["edges_beyond_edge_limit"], 1);
		assert_eq!(report.roots["test"].collectible, 0);

		assert_eq!(census(&weak, LIMITS).roots["test"].collectible, 1);
		release(&weak);
		assert_eq!(weak.strong_count(), 0);
	}
}
