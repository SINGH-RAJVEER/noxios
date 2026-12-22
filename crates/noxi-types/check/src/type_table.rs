// ==============================================================================
// TypeTable — storage layer for type allocation, caching, and resolution
// ==============================================================================
//
// Isolates the core type storage operations (allocation, deduplication,
// concrete-type resolution) from the inference orchestration in CheckCtx.
// constrain() and its recursive helpers stay on CheckCtx because they
// interleave storage operations with current_expr tracking.

use std::cell::Cell;
use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

use super::TyId;
use crate::nf::Nf;
use crate::storage::{TypeEntry, TypeStorage, TypeVariable};
use lang_ty::{PrimitiveTy, Ty};
use smol_str::SmolStr;

pub(crate) use lang_ty::LitOrigin;

/// Storage layer for type allocation, caching, and resolution.
///
/// # Cache Invalidation Rules
///
/// All caches are scoped to the lifetime of a single `CheckCtx` (one per
/// file). None are cleared between SCC groups within a file. TypeStorage
/// is **mostly append-only** — entries are never removed, and concrete
/// entries are never mutated. The one exception is `replace_var_with_concrete`
/// used by bounds graph compaction, which overwrites a Variable slot with a
/// Concrete entry. Per-cache safety analysis:
///
/// | Cache               | Key                    | Invalidation          | Safety invariant                                          |
/// |---------------------|------------------------|-----------------------|-----------------------------------------------------------|
/// | `constrain_cache`   | `(TyId, TyId)`         | On failure (pair)    | Safe: all constraints already propagated through the pinned variable |
/// | `neg_cache`         | `TyId → TyId`          | Never (per-file life) | Unaffected: keys are inner TyIds, not compacted variables |
/// | `prim_cache`        | `PrimitiveTy → TyId`   | Never (per-file life) | Unaffected: keys are primitives, not variables             |
/// | `variable_free`     | `TyId`                 | Explicitly updated    | Updated during compaction via `try_mark_variable_free`    |
#[derive(Debug, Clone)]
pub(crate) struct TypeTable {
	pub(crate) storage: TypeStorage,

	/// Members set operations flattened: their share of the inference
	/// budget's work (see `Budget`). Most of the cost of huge unions.
	set_op_work: Cell<u64>,

	/// Cache (sub, sup) pairs already processed by constrain() to avoid cycles.
	/// Intentionally never cleared between SCC groups: extrusion creates fresh
	/// vars linked to old ones via constrain(), and re-processing those pairs
	/// would cause infinite loops across extrusion boundaries. The cache is
	/// scoped to the lifetime of the owning CheckCtx (one per file), so it
	/// doesn't grow across files.
	pub(crate) constrain_cache: FxHashSet<(TyId, TyId)>,

	/// Negation type cache for deduplication. Maps inner TyId → Neg(inner) TyId.
	/// Ensures that `alloc_concrete(Neg(x))` returns the same TyId for the same
	/// `x`.
	pub(crate) neg_cache: FxHashMap<TyId, TyId>,

	/// Primitive type cache for deduplication.
	pub(crate) prim_cache: FxHashMap<PrimitiveTy, TyId>,

	/// Literal string type cache, per origin (see `LitOrigin`).
	pub(crate) lit_cache: FxHashMap<(SmolStr, LitOrigin), TyId>,

	/// Nesting depth of default-value inference. While non-zero, primitives
	/// bypass `prim_cache` so each gets its own TyId that can be marked as a
	/// default value without marking every use of that primitive.
	pub(crate) default_depth: u32,

	/// TyIds whose entire reachable subtree contains no type variables —
	/// only concrete types and primitives. This is a structural property
	/// (level-independent) and never invalidated because TypeStorage is
	/// append-only. During extrusion, variable-free subtrees are returned
	/// as-is in O(1) — no clone, no recursion.
	pub(crate) variable_free: FxHashSet<TyId>,

	/// Normal forms by TyId (see `nf`). Entries are immutable once allocated;
	/// a variable later compacted into a concrete type keeps its variable
	/// normal form, which is equivalent.
	pub(crate) nf_cache: FxHashMap<TyId, Arc<Nf>>,

	/// Types built by `mk_union`/`mk_inter`, so equal member sets share ids.
	pub(crate) cons_cache: FxHashMap<Ty<TyId>, TyId>,

	/// Ids whose normal form is being computed.
	pub(crate) nf_active: FxHashSet<TyId>,

	/// Nesting of `mk_union`/`mk_inter`.
	pub(crate) mk_depth: u32,
}

impl TypeTable {
	pub fn new() -> Self {
		Self {
			storage: TypeStorage::new(),
			set_op_work: Cell::default(),
			constrain_cache: FxHashSet::default(),
			neg_cache: FxHashMap::default(),
			prim_cache: FxHashMap::default(),
			lit_cache: FxHashMap::default(),
			default_depth: 0,
			variable_free: FxHashSet::default(),
			nf_cache: FxHashMap::default(),
			cons_cache: FxHashMap::default(),
			nf_active: FxHashSet::default(),
			mk_depth: 0,
		}
	}

	/// Create a TypeTable with pre-sized storage. Avoids Vec doubling
	/// during the pre-allocation loop in `infer_prog_partial`.
	pub fn with_capacity(cap: usize) -> Self {
		Self {
			storage: TypeStorage::with_capacity(cap),
			constrain_cache: FxHashSet::with_capacity_and_hasher(cap, Default::default()),
			variable_free: FxHashSet::with_capacity_and_hasher(cap / 2, Default::default()),
			..Self::new()
		}
	}

	/// Work set operations did so far.
	pub(crate) fn work(&self) -> u64 {
		self.set_op_work.get()
	}

	pub(crate) fn count_work(&self) {
		self.set_op_work.set(self.set_op_work.get() + 1);
	}

	/// Allocate a fresh type variable at the current level.
	pub fn new_var(&mut self) -> TyId {
		self.storage.new_var()
	}

	/// Allocate a concrete type and return its TyId.
	///
	/// Normalizes negations via double-negation elimination and De Morgan:
	/// - `Neg(Neg(x))` → `x`
	/// - `Neg(Inter(a,b))` → `Union(Neg(a), Neg(b))`
	/// - `Neg(Union(a,b))` → `Inter(Neg(a), Neg(b))`
	pub fn alloc_concrete(&mut self, ty: Ty<TyId>) -> TyId {
		if matches!(ty, Ty::Top | Ty::Bottom) {
			return self.alloc_bound(ty);
		}
		if let Ty::Neg(inner) = &ty {
			// Deduplicate: return cached Neg if we've seen this inner before.
			if let Some(&cached) = self.neg_cache.get(inner) {
				return cached;
			}
			let inner_val = *inner;
			match self.storage.get(inner_val) {
				TypeEntry::Concrete(Ty::Neg(x)) => return *x, // ¬¬A → A
				TypeEntry::Concrete(Ty::Top) => return self.alloc_bound(Ty::Bottom),
				TypeEntry::Concrete(Ty::Bottom) => return self.alloc_bound(Ty::Top),
				TypeEntry::Concrete(Ty::Inter(a, b)) => {
					// ¬(A ∧ B) → ¬A ∨ ¬B
					let (a, b) = (*a, *b);
					let neg_a = self.alloc_concrete(Ty::Neg(a));
					let neg_b = self.alloc_concrete(Ty::Neg(b));
					let id = self.storage.new_concrete(Ty::Union(neg_a, neg_b));
					self.neg_cache.insert(inner_val, id);
					return id;
				}
				TypeEntry::Concrete(Ty::Union(a, b)) => {
					// ¬(A ∨ B) → ¬A ∧ ¬B
					let (a, b) = (*a, *b);
					let neg_a = self.alloc_concrete(Ty::Neg(a));
					let neg_b = self.alloc_concrete(Ty::Neg(b));
					let id = self.storage.new_concrete(Ty::Inter(neg_a, neg_b));
					self.neg_cache.insert(inner_val, id);
					return id;
				}
				_ => {}
			}
			let id = self.storage.new_concrete(ty);
			self.neg_cache.insert(inner_val, id);
			return id;
		}
		self.storage.new_concrete(ty)
	}

	/// `⊤` or `⊥`, interned once.
	fn alloc_bound(&mut self, ty: Ty<TyId>) -> TyId {
		if let Some(&id) = self.cons_cache.get(&ty) {
			return id;
		}
		let id = self.storage.new_concrete(ty.clone());
		self.variable_free.insert(id);
		self.cons_cache.insert(ty, id);
		id
	}

	pub fn is_top(&self, id: TyId) -> bool {
		matches!(self.storage.get(id), TypeEntry::Concrete(Ty::Top))
	}

	pub fn alloc_top(&mut self) -> TyId {
		self.alloc_bound(Ty::Top)
	}

	pub fn alloc_bottom(&mut self) -> TyId {
		self.alloc_bound(Ty::Bottom)
	}

	/// Allocate a primitive type, deduplicating via cache (except inside
	/// defaults, see `default_depth`).
	pub fn alloc_prim(&mut self, prim: PrimitiveTy) -> TyId {
		if self.default_depth > 0 {
			return self.alloc_concrete(Ty::Primitive(prim));
		}
		if let Some(&id) = self.prim_cache.get(&prim) {
			return id;
		}
		let id = self.alloc_concrete(Ty::Primitive(prim));
		self.prim_cache.insert(prim, id);
		id
	}

	/// Allocate a literal string type, deduplicating per origin (except
	/// inside defaults, see `default_depth`). A `Value` literal is marked so
	/// canonicalization widens it to `string`.
	pub fn alloc_str_lit(&mut self, text: SmolStr, origin: LitOrigin) -> TyId {
		let key = (text, origin);
		if self.default_depth == 0 {
			if let Some(&id) = self.lit_cache.get(&key) {
				return id;
			}
		}

		let (text, origin) = key;
		let id = self.alloc_concrete(Ty::StrLit(text.clone()));
		if origin == LitOrigin::Value {
			self.storage.mark_value_lit(id);
		}
		if self.default_depth == 0 {
			self.lit_cache.insert((text, origin), id);
		}
		id
	}

	/// Check if a TyId refers to a type variable (not a concrete type).
	pub fn is_var(&self, id: TyId) -> bool {
		matches!(self.storage.get(id), TypeEntry::Variable(_))
	}

	/// Get the concrete type for a TyId, panicking if it's a variable.
	/// Borrow the concrete entry for `id` — no clone. Callers copy out the
	/// TyIds they need before making `&mut self` calls.
	pub fn concrete_ref(&self, id: TyId) -> &Ty<TyId> {
		match self.storage.get(id) {
			TypeEntry::Concrete(t) => t,
			_ => unreachable!("expected concrete type for {id:?}"),
		}
	}

	/// If all children of the concrete type at `ty_id` are themselves
	/// variable-free, mark `ty_id` as variable-free too. No-op for variables.
	/// Called after extrusion short-circuits to populate the cache bottom-up.
	pub(crate) fn try_mark_variable_free(&mut self, ty_id: TyId) {
		let TypeEntry::Concrete(ty) = self.storage.get(ty_id) else {
			return;
		};
		// A frozen import's instance has variables, outside its children.
		if matches!(ty, Ty::Frozen(_)) {
			return;
		}
		let children_vf = ty.all_children(|child| self.variable_free.contains(&child));
		if children_vf {
			self.variable_free.insert(ty_id);
		}
	}

	/// Compact fully-determined variables in the range `[slots_before..len)`.
	///
	/// A variable is "pinned" when the same concrete TyId appears in both its
	/// lower_bounds and upper_bounds — meaning `ty <: var <: ty`, so `var = ty`.
	/// Such variables are effectively constants that extrusion would needlessly
	/// clone. Replacing them with the concrete type in-place eliminates the
	/// variable from the bounds graph without changing any TyId references.
	///
	/// Falls back to `find_pinned_concrete` for cases where different TyIds
	/// hold the same primitive value (e.g. two separately-allocated `Int`
	/// entries).
	///
	/// Returns `(pinned_count, deduped_count)` for logging.
	pub(crate) fn compact_pinned_variables(&mut self, slots_before: usize) -> (usize, usize) {
		let len = self.storage.len();
		let mut pinned_count = 0;
		let mut deduped_count = 0;

		for idx in slots_before..len {
			let id = TyId(idx as u32);

			let TypeEntry::Variable(v) = self.storage.get(id) else {
				continue;
			};

			// Fast path: if the exact same TyId appears in both lower and upper
			// bounds, the variable is pinned. Safe for all type constructors —
			// TyId equality means the same allocation, so the entire subtree is
			// structurally shared with no distinct polymorphic sub-components.
			// O(|lower| * |upper|) — bounds lists are typically 1-3 entries.
			let mut found_pin: Option<TyId> = None;
			for &lb in &v.lower_bounds {
				if matches!(self.storage.get(lb), TypeEntry::Concrete(_)) {
					for &ub in &v.upper_bounds {
						if lb == ub {
							found_pin = Some(lb);
							break;
						}
					}
					if found_pin.is_some() {
						break;
					}
				}
			}

			if let Some(concrete_id) = found_pin {
				let ty = match self.storage.get(concrete_id) {
					TypeEntry::Concrete(ty) => ty.clone(),
					_ => unreachable!(),
				};
				self.storage.replace_var_with_concrete(id, ty);
				self.storage.copy_value_lit_mark(concrete_id, id);
				self.try_mark_variable_free(id);
				pinned_count += 1;
				continue;
			}

			// Slow path: check for primitive-value matching via find_pinned_concrete.
			// Different TyIds may hold the same Primitive value if they were
			// allocated separately (before prim_cache deduplication was in place
			// or from different allocation paths).
			let v_clone = v.clone();
			if let Some(pinned_ty) = self.find_pinned_concrete(&v_clone) {
				self.storage.replace_var_with_concrete(id, pinned_ty);
				self.try_mark_variable_free(id);
				pinned_count += 1;
				continue;
			}

			// Not pinned — deduplicate bounds to reduce subsequent walk costs.
			let lb_before = v.lower_bounds.len();
			let ub_before = v.upper_bounds.len();
			self.storage.dedup_bounds(id);
			if let TypeEntry::Variable(v_after) = self.storage.get(id) {
				if v_after.lower_bounds.len() < lb_before || v_after.upper_bounds.len() < ub_before
				{
					deduped_count += 1;
				}
			}
		}

		(pinned_count, deduped_count)
	}

	/// Walk lower bounds transitively to find a Concrete entry and return its
	/// TyId. Used to resolve partial-application result variables (which point
	/// to a Lambda via lower bounds) so poly_type_env stores the structural type
	/// that extrude can traverse.
	pub fn resolve_to_concrete_id(&self, ty_id: TyId) -> Option<TyId> {
		let mut visited = FxHashSet::default();
		self.resolve_to_concrete_id_inner(ty_id, &mut visited)
	}

	fn resolve_to_concrete_id_inner(
		&self,
		ty_id: TyId,
		visited: &mut FxHashSet<TyId>,
	) -> Option<TyId> {
		if !visited.insert(ty_id) {
			return None; // Cycle detected.
		}
		lang_ast::stack::with_stack(|| match self.storage.get(ty_id) {
			TypeEntry::Concrete(_) => Some(ty_id),
			TypeEntry::Variable(v) => {
				let bounds = v.lower_bounds.clone();
				for lb in bounds {
					if let Some(id) = self.resolve_to_concrete_id_inner(lb, visited) {
						return Some(id);
					}
				}
				None
			}
		})
	}

	/// Every concrete type `ty_id` may be: all those reachable through lower
	/// bounds, with unions flattened into their members and narrowing
	/// intersections reduced as in `find_concrete_through_inter`.
	///
	/// Unlike `find_concrete`, the result does not depend on bound order.
	/// `None` when some member is unknown: a variable with no lower bounds,
	/// or a narrowing with no concrete part (`α ∧ ~null`).
	pub fn concrete_lower_bounds(&self, ty_id: TyId) -> Option<Vec<Ty<TyId>>> {
		let mut visited = FxHashSet::default();
		let mut members = Vec::new();
		self.collect_lower_bounds(ty_id, &mut visited, &mut members)
			.then_some(members)
	}

	/// Returns `false` if a member is unknown (see `concrete_lower_bounds`).
	fn collect_lower_bounds(
		&self,
		ty_id: TyId,
		visited: &mut FxHashSet<TyId>,
		members: &mut Vec<Ty<TyId>>,
	) -> bool {
		if !visited.insert(ty_id) {
			return true;
		}

		lang_ast::stack::with_stack(|| match self.storage.get(ty_id) {
			TypeEntry::Variable(var) if var.lower_bounds.is_empty() => false,
			TypeEntry::Variable(var) => var
				.lower_bounds
				.clone()
				.into_iter()
				.all(|lower| self.collect_lower_bounds(lower, visited, members)),
			TypeEntry::Concrete(Ty::Union(a, b)) => {
				let (a, b) = (*a, *b);
				self.collect_lower_bounds(a, visited, members)
					&& self.collect_lower_bounds(b, visited, members)
			}
			TypeEntry::Concrete(inter @ Ty::Inter(..)) => {
				let Some(member) = unwrap_inter_concrete(&self.storage, inter) else {
					return false;
				};
				members.push(member);
				true
			}
			TypeEntry::Concrete(ty) => {
				members.push(ty.clone());
				true
			}
		})
	}

	/// Like `resolve_to_concrete_id`, but `None` unless exactly one concrete
	/// type and no unbounded variable is reachable through lower bounds.
	/// Anything more is a union: `[int] | [string]`, `a | string`.
	pub fn resolve_to_single_concrete_id(&self, ty_id: TyId) -> Option<TyId> {
		let mut visited = FxHashSet::default();
		let mut found = None;
		match self.single_concrete_inner(ty_id, &mut visited, &mut found) {
			true => found,
			false => None,
		}
	}

	/// Returns `false` once a second concrete type or an unbounded variable
	/// is found.
	fn single_concrete_inner(
		&self,
		ty_id: TyId,
		visited: &mut FxHashSet<TyId>,
		found: &mut Option<TyId>,
	) -> bool {
		if !visited.insert(ty_id) {
			return true;
		}

		let TypeEntry::Variable(var) = self.storage.get(ty_id) else {
			return found.replace(ty_id).is_none();
		};
		if var.lower_bounds.is_empty() {
			return false;
		}

		var.lower_bounds
			.clone()
			.into_iter()
			.all(|lb| self.single_concrete_inner(lb, visited, found))
	}

	/// Walk lower bounds of a variable to find a concrete type, if one exists.
	/// Delegates to `resolve_to_concrete_id` to avoid duplicating the traversal
	/// and cycle-detection logic.
	pub fn find_concrete(&self, ty_id: TyId) -> Option<Ty<TyId>> {
		let concrete_id = self.resolve_to_concrete_id(ty_id)?;
		match self.storage.get(concrete_id) {
			TypeEntry::Concrete(ty) => Some(ty.clone()),
			_ => None,
		}
	}

	/// Like `find_concrete`, but if the result is an `Inter(α, C)` where
	/// exactly one member is a concrete non-Neg, non-variable type, return
	/// that member. This lets the overload resolver see through narrowing
	/// intersections: `Inter(α, Int)` → `Primitive(Int)`.
	///
	/// Returns None for Inter types where no useful concrete member can be
	/// extracted (e.g. `Inter(α, ¬Null)`), so the overload resolver treats
	/// the type as not yet resolved.
	pub fn find_concrete_through_inter(&self, ty_id: TyId) -> Option<Ty<TyId>> {
		let ty = self.find_concrete(ty_id)?;
		match &ty {
			Ty::Inter(..) => unwrap_inter_concrete(&self.storage, &ty),
			_ => Some(ty),
		}
	}

	/// Slow path for pinning: check if the same primitive *value* appears as both
	/// a direct lower and upper bound across *different* TyIds. Different TyIds may
	/// hold the same Primitive value if they were allocated separately (before
	/// prim_cache deduplication or from different allocation paths).
	///
	/// Only primitives are safe here — different allocations of structured types
	/// (Lambda, List, AttrSet) may contain distinct sub-allocations that need
	/// proper extrusion, even if the outer constructors match.
	pub fn find_pinned_concrete(&self, v: &TypeVariable) -> Option<Ty<TyId>> {
		self.pinned_prim(&v.lower_bounds, &v.upper_bounds)
	}

	/// [`Self::find_pinned_concrete`] over the given bound lists.
	pub fn pinned_prim(&self, lower: &[TyId], upper: &[TyId]) -> Option<Ty<TyId>> {
		// Collect primitive types from direct lower bounds.
		let lower_prims: Vec<_> = lower
			.iter()
			.filter_map(|&lb| {
				if let TypeEntry::Concrete(ty @ Ty::Primitive(_)) = self.storage.get(lb) {
					Some(ty.clone())
				} else {
					None
				}
			})
			.collect();
		if lower_prims.is_empty() {
			return None;
		}

		// Check if any of those also appear as a direct upper bound.
		for &ub in upper {
			if let TypeEntry::Concrete(ub_ty @ Ty::Primitive(_)) = self.storage.get(ub) {
				if lower_prims.contains(ub_ty) {
					return Some(ub_ty.clone());
				}
			}
		}
		None
	}
}

/// If `ty` is `Inter(a, b)`, extract the "useful" concrete member for
/// overload/merge/has_field resolution. Returns the non-Neg, non-variable
/// member (primitives, attrsets, lists, lambdas). Recurses into nested
/// Inter types. Returns None if no useful concrete member is found.
fn unwrap_inter_concrete(storage: &TypeStorage, ty: &Ty<TyId>) -> Option<Ty<TyId>> {
	let Ty::Inter(a, b) = ty else { return None };

	// Try to get a "useful" type from each side: something that is concrete
	// and not a Neg or Named wrapper (negations are constraints, not types you
	// can do overload resolution on; Named is transparent).
	let useful_from = |id: TyId| -> Option<Ty<TyId>> {
		match storage.get(id) {
			TypeEntry::Concrete(c @ Ty::Inter(..)) => unwrap_inter_concrete(storage, c),
			TypeEntry::Concrete(Ty::Named(_, inner)) => {
				// See through Named wrappers to find the useful concrete type.
				match storage.get(*inner) {
					TypeEntry::Concrete(c @ Ty::Inter(..)) => unwrap_inter_concrete(storage, c),
					TypeEntry::Concrete(Ty::Neg(_)) => None,
					TypeEntry::Concrete(c) => Some(c.clone()),
					TypeEntry::Variable(_) => None,
				}
			}
			// Negations are facts, not types to resolve on; a union is
			// resolved by `narrowed_prim` or not at all.
			TypeEntry::Concrete(Ty::Neg(_) | Ty::Union(..)) => None,
			TypeEntry::Concrete(c) => Some(c.clone()),
			TypeEntry::Variable(_) => None,
		}
	};

	useful_from(*a).or_else(|| useful_from(*b))
}
