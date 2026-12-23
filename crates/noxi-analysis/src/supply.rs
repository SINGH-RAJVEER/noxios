//! Which `with` supplies a name, where the sets are written out so that the
//! abstract evaluator knows their attributes.

use std::collections::{HashMap, HashSet};

use noxi_eval::syntax::ast::{self, AstNode};

use crate::db::Db;
use crate::eval::{EnvId, Eval, ROOT, Value};
use crate::scope::{Resolution, ScopeId, ScopeKind, Scopes};
use crate::walk::walk;

/// Evaluation steps for each set.
const FUEL: u64 = 20_000;

/// What supplies a name that only a `with` can supply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Supplier {
	/// This scope: its set has the attribute, and no inner one does.
	Decided(ScopeId),
	/// The first of these scopes, innermost first, whose set has the
	/// attribute, which is not known without evaluating them.
	OneOf(Vec<ScopeId>),
	/// Nothing: every set is known and none has the attribute.
	Missing,
}

struct Attributes {
	names: HashSet<String>,
	/// The set has no others.
	complete: bool,
}

/// The attributes of the sets of a file's `with` scopes, as far as they are
/// the same in every evaluation.
pub struct Supply {
	scope_of: HashMap<u32, ScopeId>,
	sets: HashMap<ScopeId, Attributes>,
}

impl Supply {
	/// Knows no set yet; [`Supply::visit`] adds them.
	pub fn empty(scopes: &Scopes<'_>) -> Self {
		let scope_of = scopes
			.scopes
			.iter()
			.enumerate()
			.filter(|(_, scope)| scope.kind == ScopeKind::With)
			.filter_map(|(id, scope)| Some((scope.node?.id(), id)))
			.collect();
		Self {
			scope_of,
			sets: HashMap::new(),
		}
	}

	/// Find the attributes of every `with` set of the file.
	pub fn new<'a>(db: &Db<'a>, scopes: &Scopes<'a>) -> Self {
		let mut supply = Self::empty(scopes);
		if !supply.scope_of.is_empty() {
			let mut eval = Eval::new(db, false);
			walk(
				&mut eval,
				scopes.tree.expr(),
				ROOT,
				&mut |eval, node, env| {
					supply.visit(eval, node, env);
					true
				},
			);
		}
		supply
	}

	/// Note the attributes of the set if `node` is a `with` in `env`.
	pub fn visit<'a>(&mut self, eval: &mut Eval<'a, '_>, node: ast::AnyNode<'a>, env: EnvId) {
		let Some(namespace) = node.cast::<ast::With>().and_then(|with| with.namespace()) else {
			return;
		};
		let Some(&scope) = self.scope_of.get(&node.id()) else {
			return;
		};
		eval.refuel(FUEL);
		if let Value::Set(set) = eval.eval(namespace, env) {
			let set = eval.set(set);
			self.sets.insert(
				scope,
				Attributes {
					names: set.fields.keys().cloned().collect(),
					complete: set.complete,
				},
			);
		}
	}

	/// Whether the set of a `with` certainly has no attribute `name`.
	pub fn lacks(&self, name: &str, scope: ScopeId) -> bool {
		self.sets
			.get(&scope)
			.is_some_and(|set| set.complete && !set.names.contains(name))
	}

	/// What supplies `name`, given the `with` scopes around it.
	pub fn of(&self, name: &str, candidates: &[ScopeId]) -> Supplier {
		let mut possible = Vec::new();
		for &scope in candidates {
			match self.sets.get(&scope) {
				Some(set) if set.names.contains(name) => {
					if possible.is_empty() {
						return Supplier::Decided(scope);
					}
					possible.push(scope);
					break;
				}
				Some(set) if set.complete => {}
				_ => possible.push(scope),
			}
		}
		if possible.is_empty() {
			Supplier::Missing
		} else {
			Supplier::OneOf(possible)
		}
	}

	/// What supplies a name with this resolution, if only a `with` can.
	pub fn of_resolution(&self, name: &str, resolution: &Resolution) -> Option<Supplier> {
		match resolution {
			Resolution::With(candidates) => Some(self.of(name, candidates)),
			_ => None,
		}
	}
}
