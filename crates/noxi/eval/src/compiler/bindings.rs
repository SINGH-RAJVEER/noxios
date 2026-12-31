//! This module implements compiler logic related to name/value binding
//! definitions (that is, attribute sets and let-expressions).
//!
//! In the case of recursive scopes these cases share almost all of their
//! (fairly complex) logic.

use std::iter::Peekable;

use crate::syntax::ast::HasEntry;
use rustc_hash::FxHashSet;

use crate::spans::{EntireFile, OrEntireFile};

use super::{scope::ScopeGuard, *};

type PeekableAttrs<'a> = Peekable<ast::AstChildren<'a, ast::Attr<'a>>>;

/// The attribute through which a recursive set overrides its own values.
const OVERRIDES: &str = "__overrides";

/// What kind of bindings scope is being compiled?
#[derive(Clone, Copy, PartialEq)]
enum BindingsKind {
	/// Standard `let ... in ...`-expression.
	LetIn,

	/// Non-recursive attribute set.
	Attrs,

	/// Recursive attribute set.
	RecAttrs,
}

impl BindingsKind {
	fn is_attrs(&self) -> bool {
		matches!(self, BindingsKind::Attrs | BindingsKind::RecAttrs)
	}
}

// Internal representation of an attribute set used for merging sets, or
// inserting nested keys.
#[derive(Clone)]
struct AttributeSet<'a> {
	/// Original span at which this set was first encountered.
	span: Span,

	/// Tracks the kind of set (rec or not).
	kind: BindingsKind,

	/// All inherited entries
	inherits: Vec<ast::Inherit<'a>>,

	/// All internal entries
	entries: Vec<AttributeEntry<'a>>,
}

#[derive(Clone)]
struct AttributeEntry<'a> {
	span: Span,
	lowered_from: Option<Span>,
	remaining_path: PeekableAttrs<'a>,
	expr: ast::Expr<'a>,
}

impl ToSpan for AttributeSet<'_> {
	fn span_for(&self, _: &codemap::File) -> Span {
		self.span
	}
}

impl<'a> AttributeSet<'a> {
	fn from_ast(c: &Compiler, node: &ast::AttrSet<'a>) -> Self {
		AttributeSet {
			span: c.span_for(node),

			// Kind of the attrs depends on the first time it is
			// encountered. We actually believe this to be a Nix
			// bug: https://github.com/NixOS/nix/issues/7111
			kind: if node.rec_token().is_some() {
				BindingsKind::RecAttrs
			} else {
				BindingsKind::Attrs
			},

			inherits: ast::HasEntry::inherits(node).collect(),

			entries: ast::HasEntry::attrpath_values(node)
				.map(|entry| AttributeEntry {
					span: c.span_for(&entry),
					lowered_from: None,
					remaining_path: entry.attrpath().unwrap().attrs().peekable(),
					expr: entry.value().unwrap(),
				})
				.collect(),
		}
	}
}

// Data structures to track the bindings observed in the second pass, and
// forward the information needed to compile their value.
enum Binding<'a> {
	InheritFrom {
		namespace: ast::Expr<'a>,
		name: SmolStr,
		span: Span,
		/// Index into [`TrackedBindings::namespaces`] when the namespace
		/// is shared with other names of the same `inherit`.
		shared: Option<usize>,
	},

	Plain {
		expr: ast::Expr<'a>,
	},

	Set(AttributeSet<'a>),
}

impl<'a> Binding<'a> {
	/// Merge the provided value into the current binding, or emit an
	/// error if this turns out to be impossible.
	fn merge(&mut self, c: &mut Compiler, mut entry: AttributeEntry<'a>) {
		match self {
			Binding::InheritFrom { name, span, .. } => {
				c.emit_error(span, ErrorKind::UnmergeableInherit { name: name.clone() })
			}

			// If the value is not yet a nested binding, flip the representation
			// and recurse.
			Binding::Plain { expr } => match expr {
				ast::Expr::AttrSet(existing) => {
					let nested = AttributeSet::from_ast(c, existing);
					*self = Binding::Set(nested);
					self.merge(c, entry);
				}

				_ => c.emit_error(&entry.expr, ErrorKind::UnmergeableValue),
			},

			// If the value is nested further, it is simply inserted into the
			// bindings with its full path and resolved recursively further
			// down.
			Binding::Set(existing) if entry.remaining_path.peek().is_some() => {
				existing.entries.push(entry)
			}

			Binding::Set(existing) => {
				if let ast::Expr::AttrSet(new) = entry.expr {
					// CppNix merges two attribute set literals only if the new
					// one defines none of the existing keys.
					let mut existing_keys: FxHashSet<SmolStr> = existing
						.entries
						.iter()
						.filter_map(|entry| {
							entry
								.remaining_path
								.clone()
								.peek()
								.and_then(expr_static_attr_str)
						})
						.collect();
					existing_keys.extend(
						existing
							.inherits
							.iter()
							.flat_map(|inherit| inherit.attrs())
							.filter_map(|attr| expr_static_attr_str(&attr)),
					);
					let new_keys = ast::HasEntry::attrpath_values(&new)
						.filter_map(|entry| entry.attrpath()?.attrs().next())
						.chain(ast::HasEntry::inherits(&new).flat_map(|inherit| inherit.attrs()));
					for attr in new_keys {
						if let Some(name) = expr_static_attr_str(&attr)
							&& existing_keys.contains(&name)
						{
							c.emit_error(
								&attr,
								ErrorKind::DuplicateAttrsKey {
									key: name.to_string(),
								},
							);
						}
					}
					existing.inherits.extend(ast::HasEntry::inherits(&new));
					existing
						.entries
						.extend(
							ast::HasEntry::attrpath_values(&new).map(|entry| AttributeEntry {
								span: c.span_for(&entry),
								lowered_from: None,
								remaining_path: entry.attrpath().unwrap().attrs().peekable(),
								expr: entry.value().unwrap(),
							}),
						);
				} else {
					// This branch is unreachable because in cases where the
					// path is empty (i.e. there is no further nesting), the
					// previous try_merge function already verified that the
					// expression is an attribute set.

					// TODO(tazjin): Consider making this branch live by
					// shuffling that check around and emitting a static error
					// here instead of a runtime error.
					unreachable!()
				}
			}
		}
	}
}

enum KeySlot<'a> {
	/// There is no key slot (`let`-expressions do not emit their key).
	None { name: SmolStr },

	/// The key is statically known and has a slot.
	Static { slot: LocalIdx, name: SmolStr },

	/// The key is dynamic, i.e. only known at runtime, and must be compiled
	/// into its slot.
	Dynamic { slot: LocalIdx, attr: ast::Attr<'a> },
}

struct TrackedBinding<'a> {
	key_slot: KeySlot<'a>,
	value_slot: LocalIdx,
	binding: Binding<'a>,
}

impl TrackedBinding<'_> {
	/// Does this binding match the given key?
	///
	/// Used to determine which binding to merge another one into.
	fn matches(&self, key: &str) -> bool {
		match &self.key_slot {
			KeySlot::None { name } => name == key,
			KeySlot::Static { name, .. } => name == key,
			KeySlot::Dynamic { .. } => false,
		}
	}
}

struct TrackedBindings<'a> {
	bindings: Vec<TrackedBinding<'a>>,

	/// Namespaces of `inherit (e) a b ...` with several names. As in
	/// CppNix, each is evaluated once, through a phantom local bound after
	/// all other values; its slot is recorded once declared.
	namespaces: Vec<(ast::Expr<'a>, Option<LocalIdx>)>,
}

impl<'a> TrackedBindings<'a> {
	fn new() -> Self {
		TrackedBindings {
			bindings: vec![],
			namespaces: vec![],
		}
	}

	/// Attempt to merge an entry into an existing matching binding, assuming
	/// that the provided binding is mergable (i.e. either a nested key or an
	/// attribute set literal).
	///
	/// Returns `Ok` if the binding was merged, `Err` if it needs to be compiled
	/// separately as a new binding.
	fn try_merge(
		&mut self,
		c: &mut Compiler,
		name: &ast::Attr<'a>,
		mut entry: AttributeEntry<'a>,
	) -> Result<(), AttributeEntry<'a>> {
		// If the path has no more entries, and if the entry is not an
		// attribute set literal, the entry can not be merged.
		if entry.remaining_path.peek().is_none() && !matches!(&entry.expr, ast::Expr::AttrSet(_)) {
			return Err(entry);
		}

		// If the first element of the path is not statically known, the entry
		// can not be merged.
		let name_str = match expr_static_attr_str(name) {
			Some(name) => name,
			None => return Err(entry),
		};

		// If there is no existing binding with this key, the entry can not be
		// merged.
		// TODO: benchmark whether using a map or something is useful over the
		// `find` here
		let binding = match self.bindings.iter_mut().find(|b| b.matches(&name_str)) {
			Some(b) => b,
			None => return Err(entry),
		};

		// To comply with Nix's unsafeGetAttrPos behaviour, lowered attrpath's
		// position should refer to the first segment of the path.
		//
		// example:
		//   foo.bar.baz = 1
		//
		// After consuming `foo`, `remaining_path` is `bar.baz`. Any attrset
		// generated from this attrpath should refer to position of `foo`.
		//
		// If we are recursively compiling an already-lowered attrpath,
		// preserver the first segment's span.
		if entry.lowered_from.is_none() && entry.remaining_path.peek().is_some() {
			entry.lowered_from = Some(c.span_for(name));
		}

		// No more excuses ... the binding can be merged!
		binding.binding.merge(c, entry);

		Ok(())
	}

	/// Add a completely new binding to the tracked bindings.
	fn track_new(&mut self, key_slot: KeySlot<'a>, value_slot: LocalIdx, binding: Binding<'a>) {
		self.bindings.push(TrackedBinding {
			key_slot,
			value_slot,
			binding,
		});
	}
}

/// Wrapper around the `ast::HasEntry` trait as that trait can not be
/// implemented for custom types.
trait HasEntryProxy<'t> {
	fn inherits(&self) -> Box<dyn Iterator<Item = ast::Inherit<'t>> + 't>;

	fn attributes<'f>(
		&self,
		file: &'f codemap::File,
	) -> Box<dyn Iterator<Item = AttributeEntry<'t>> + 'f>
	where
		't: 'f;
}

impl<'t, N: HasEntry<'t>> HasEntryProxy<'t> for N {
	fn inherits(&self) -> Box<dyn Iterator<Item = ast::Inherit<'t>> + 't> {
		Box::new(ast::HasEntry::inherits(self))
	}

	fn attributes<'f>(
		&self,
		file: &'f codemap::File,
	) -> Box<dyn Iterator<Item = AttributeEntry<'t>> + 'f>
	where
		't: 'f,
	{
		Box::new(
			ast::HasEntry::attrpath_values(self).map(move |entry| AttributeEntry {
				span: entry.span_for(file),
				lowered_from: None,
				remaining_path: entry.attrpath().unwrap().attrs().peekable(),
				expr: entry.value().unwrap(),
			}),
		)
	}
}

impl<'t> HasEntryProxy<'t> for AttributeSet<'t> {
	fn inherits(&self) -> Box<dyn Iterator<Item = ast::Inherit<'t>> + 't> {
		Box::new(self.inherits.clone().into_iter())
	}

	fn attributes<'f>(
		&self,
		_: &'f codemap::File,
	) -> Box<dyn Iterator<Item = AttributeEntry<'t>> + 'f>
	where
		't: 'f,
	{
		Box::new(self.entries.clone().into_iter())
	}
}

/// AST-traversing functions related to bindings.
impl Compiler<'_, '_> {
	/// Compile all inherits of a node with entries that do *not* have a
	/// namespace to inherit from, and return the remaining ones that do.
	fn compile_plain_inherits<'t, N>(
		&mut self,
		slot: LocalIdx,
		kind: BindingsKind,
		count: &mut usize,
		declared: &mut FxHashSet<SmolStr>,
		node: &N,
	) -> Vec<(ast::Expr<'t>, SmolStr, Span)>
	where
		N: ToSpan + HasEntryProxy<'t>,
	{
		// Pass over all inherits, resolving only those without namespaces.
		// Since they always resolve in a higher scope, we can just compile and
		// declare them immediately.
		//
		// Inherits with namespaces are returned to the caller.
		let mut inherit_froms: Vec<(ast::Expr<'t>, SmolStr, Span)> = vec![];

		for inherit in node.inherits() {
			if inherit.attrs().peekable().peek().is_none() {
				self.emit_warning(&inherit, WarningKind::EmptyInherit);
				continue;
			}

			for attr in inherit.attrs() {
				if let Some(name) = expr_static_attr_str(&attr)
					&& !declared.insert(name.clone())
				{
					self.emit_error(
						&attr,
						ErrorKind::DuplicateAttrsKey {
							key: name.to_string(),
						},
					);
				}
			}

			match inherit.from() {
				// Within a `let` binding, inheriting from the outer scope is a
				// no-op *if* there are no dynamic bindings.
				None if !kind.is_attrs() && !self.has_dynamic_ancestor() => {
					self.emit_warning(&inherit, WarningKind::UselessInherit);
					continue;
				}

				None => {
					for attr in inherit.attrs() {
						let name = match expr_static_attr_str(&attr) {
							Some(name) => name,
							None => {
								self.emit_error(&attr, ErrorKind::DynamicKeyInScope("inherit"));
								continue;
							}
						};

						// If the identifier resolves statically in a `let`, it
						// has precedence over dynamic bindings, and the inherit
						// is useless.
						if kind == BindingsKind::LetIn
							&& matches!(
								self.scope_mut().resolve_local(&name),
								LocalPosition::Known(_)
							) {
							self.emit_warning(&attr, WarningKind::UselessInherit);
							continue;
						}

						*count += 1;

						// Place key on the stack when compiling attribute sets.
						if kind.is_attrs() {
							let span = self.span_for(&attr);
							self.push_attrset_pos(span);
							self.emit_constant(self.source_string(name.as_str()), &attr);
							let span = self.span_for(&attr);
							self.scope_mut().declare_phantom(span, true);
						}

						// Place the value on the stack. Note that because plain
						// inherits are always in the outer scope, the slot of
						// *this* scope itself is used.
						self.compile_identifier_access(slot, &name, &attr);

						// In non-recursive attribute sets, the key slot must be
						// a phantom (i.e. the identifier can not be resolved in
						// this scope).
						let idx = if kind == BindingsKind::Attrs {
							let span = self.span_for(&attr);
							self.scope_mut().declare_phantom(span, false)
						} else {
							self.declare_local(&attr, name)
						};

						self.scope_mut().mark_initialised(idx);
					}
				}

				Some(from) => {
					for attr in inherit.attrs() {
						let name = match expr_static_attr_str(&attr) {
							Some(name) => name,
							None => {
								self.emit_error(&attr, ErrorKind::DynamicKeyInScope("inherit"));
								continue;
							}
						};

						*count += 1;
						inherit_froms.push((from.expr().unwrap(), name, self.span_for(&attr)));
					}
				}
			}
		}

		inherit_froms
	}

	/// Declare all namespaced inherits, that is inherits which are inheriting
	/// values from an attribute set.
	///
	/// This only ensures that the locals stack is aware of the inherits, it
	/// does not yet emit bytecode that places them on the stack. This is up to
	/// the owner of the `bindings` vector, which this function will populate.
	fn declare_namespaced_inherits<'t>(
		&mut self,
		kind: BindingsKind,
		inherit_froms: Vec<(ast::Expr<'t>, SmolStr, Span)>,
		bindings: &mut TrackedBindings<'t>,
	) {
		for (from, name, span) in inherit_froms {
			let names = inherit_froms_count(&from);
			let shared = (names > 1).then(|| {
				match bindings.namespaces.iter().position(|(e, _)| *e == from) {
					Some(idx) => idx,
					None => {
						bindings.namespaces.push((from, None));
						bindings.namespaces.len() - 1
					}
				}
			});

			let key_slot = if kind.is_attrs() {
				self.push_attrset_pos(span);
				// In an attribute set, the keys themselves are placed on the
				// stack but their stack slot is inaccessible (it is only
				// consumed by `OpAttrs`).
				KeySlot::Static {
					slot: self.scope_mut().declare_phantom(span, false),
					name: name.clone(),
				}
			} else {
				KeySlot::None { name: name.clone() }
			};

			let value_slot = match kind {
				// In recursive scopes, the value needs to be accessible on the
				// stack.
				BindingsKind::LetIn | BindingsKind::RecAttrs => {
					self.declare_local(&span, name.clone())
				}

				// In non-recursive attribute sets, the value is inaccessible
				// (only consumed by `OpAttrs`).
				BindingsKind::Attrs => self.scope_mut().declare_phantom(span, false),
			};

			bindings.track_new(
				key_slot,
				value_slot,
				Binding::InheritFrom {
					namespace: from,
					name,
					span,
					shared,
				},
			);
		}
	}

	/// Declare the phantom locals holding shared `inherit` namespaces and
	/// track their values, after all other bindings so that the stack holds
	/// them above every value.
	fn declare_shared_namespaces(&mut self, bindings: &mut TrackedBindings) {
		for idx in 0..bindings.namespaces.len() {
			let expr = bindings.namespaces[idx].0;
			let span = self.span_for(&expr);
			let slot = self.scope_mut().declare_phantom(span, false);
			bindings.namespaces[idx].1 = Some(slot);
			bindings.track_new(
				KeySlot::None {
					name: SmolStr::default(),
				},
				slot,
				Binding::Plain { expr },
			);
		}
	}

	/// Push an `inherit` namespace: the expression itself, or the shared
	/// phantom local holding it in the scope enclosing the current thunk.
	fn compile_inherit_namespace(
		&mut self,
		slot: LocalIdx,
		namespace: &ast::Expr,
		shared: Option<LocalIdx>,
	) {
		match shared {
			Some(local) => {
				let parent = self.contexts.len() - 2;
				self.contexts[parent].scope.mark_used(local);
				let upvalue = self.add_upvalue(self.contexts.len() - 1, UpvalueKind::Local(local));
				self.push_op(Op::GetUpvalue, namespace);
				self.push_uvarint(upvalue.0 as u64);
			}
			None => self.compile(slot, *namespace),
		}
	}

	/// Declare all regular bindings (i.e. `key = value;`) in a bindings scope,
	/// but do not yet compile their values.
	fn declare_bindings<'t, N>(
		&mut self,
		kind: BindingsKind,
		count: &mut usize,
		bindings: &mut TrackedBindings<'t>,
		declared: &mut FxHashSet<SmolStr>,
		node: &N,
	) where
		N: ToSpan + HasEntryProxy<'t>,
	{
		for mut entry in node.attributes(self.file) {
			let key = entry.remaining_path.next().unwrap();

			let mut entry = match bindings.try_merge(self, &key, entry) {
				// Binding is nested, or already exists and was merged, move on.
				Ok(()) => continue,
				Err(entry) => entry,
			};

			if let Some(name) = expr_static_attr_str(&key)
				&& !declared.insert(name.clone())
			{
				self.emit_error(
					&key,
					ErrorKind::DuplicateAttrsKey {
						key: name.to_string(),
					},
				);
				continue;
			}

			*count += 1;

			let key_span = self.span_for(&key);

			let pos_span = entry.lowered_from.unwrap_or(key_span);
			// Only attribute sets have positions. The body of a `let` can
			// construct one in the same chunk.
			if kind.is_attrs() {
				self.push_attrset_pos(pos_span);
			}

			let key_slot = match expr_static_attr_str(&key) {
				Some(name) if kind.is_attrs() => KeySlot::Static {
					name,
					slot: self.scope_mut().declare_phantom(key_span, false),
				},

				Some(name) => KeySlot::None { name },

				None if kind.is_attrs() => KeySlot::Dynamic {
					attr: key,
					slot: self.scope_mut().declare_phantom(key_span, false),
				},

				None => {
					// CppNix reports the `let` expression.
					self.emit_error(node, ErrorKind::DynamicKeyInScope("let-expression"));
					continue;
				}
			};

			let value_slot = match kind {
				BindingsKind::LetIn | BindingsKind::RecAttrs => match &key_slot {
					// In recursive scopes, the value needs to be accessible on the
					// stack if it is statically known
					KeySlot::None { name } | KeySlot::Static { name, .. } => {
						self.declare_local(&key_span, name.as_str())
					}

					// Dynamic values are never resolvable (as their names are
					// of course only known at runtime).
					//
					// Note: This branch is unreachable in `let`-expressions.
					KeySlot::Dynamic { .. } => self.scope_mut().declare_phantom(key_span, false),
				},

				// In non-recursive attribute sets, the value is inaccessible
				// (only consumed by `OpAttrs`).
				BindingsKind::Attrs => {
					let idx = self.scope_mut().declare_phantom(key_span, false);
					if let KeySlot::Static { name, .. } = &key_slot {
						self.scope_mut().name_phantom(idx, name.clone());
					}
					idx
				}
			};

			let binding = if entry.remaining_path.peek().is_some() {
				let span = entry.span;
				entry.lowered_from = Some(pos_span);

				Binding::Set(AttributeSet {
					span,
					kind: BindingsKind::Attrs,
					inherits: vec![],
					entries: vec![entry],
				})
			} else {
				Binding::Plain { expr: entry.expr }
			};

			bindings.track_new(key_slot, value_slot, binding);
		}
	}

	/// Compile attribute set literals into equivalent bytecode.
	///
	/// This is complicated by a number of features specific to Nix attribute
	/// sets, most importantly:
	///
	/// 1. Keys can be dynamically constructed through interpolation.
	/// 2. Keys can refer to nested attribute sets.
	/// 3. Attribute sets can (optionally) be recursive.
	pub(super) fn compile_attr_set(&mut self, slot: LocalIdx, node: &ast::AttrSet) {
		let kind = if node.rec_token().is_some() {
			BindingsKind::RecAttrs
		} else {
			BindingsKind::Attrs
		};

		self.chunk().constructs_attrset = true;
		let guard = self.compile_bindings(slot, kind, node);
		self.scope_mut().end_scope(guard);
	}

	/// Whether the current frame can construct this set itself where its value
	/// is demanded, instead of entering a thunk for it.
	///
	/// A chunk records the positions of one set only. Recursive sets and shared
	/// `inherit` namespaces declare locals, whose stack indices would be wrong
	/// above values the scope does not track. Computed names can fail, and would
	/// do so in another frame. What remains cannot fail at all.
	pub(super) fn constructs_in_place(&mut self, node: &ast::AttrSet) -> bool {
		!self.chunk().constructs_attrset
			&& node.rec_token().is_none()
			&& HasEntry::inherits(node).all(|inherit| inherit.from().is_none())
			&& HasEntry::attrpath_values(node).all(|entry| {
				entry
					.attrpath()
					.and_then(|path| path.attrs().next())
					.is_some_and(|name| expr_static_attr_str(&name).is_some())
			})
	}

	/// Emit definitions for all variables in the top-level global env passed to the evaluation (eg
	/// local variables in the REPL)
	pub(super) fn compile_env(&mut self, env: &FxHashMap<SmolStr, Value>) {
		for (name, value) in env {
			self.scope_mut().declare_constant(name.to_string());
			self.emit_constant(value.clone(), &EntireFile);
		}
	}

	/// Actually binds all tracked bindings by emitting the bytecode that places
	/// them in their stack slots.
	///
	/// With `overrides`, every statically named value other than
	/// `__overrides` itself is bound as `__overrides.<name> or <value>`, so
	/// recursive references see the overriding value as in CppNix.
	fn bind_values(&mut self, bindings: TrackedBindings, overrides: bool) {
		let mut value_indices: Vec<LocalIdx> = vec![];
		let namespaces: Vec<Option<LocalIdx>> =
			bindings.namespaces.iter().map(|(_, slot)| *slot).collect();
		let shared_slot = |shared: Option<usize>| shared.and_then(|idx| namespaces[idx]);

		for binding in bindings.bindings.into_iter() {
			value_indices.push(binding.value_slot);

			let overridable = match &binding.key_slot {
				KeySlot::Static { name, .. } if overrides && name != OVERRIDES => {
					Some(name.clone())
				}
				_ => None,
			};

			match binding.key_slot {
				KeySlot::None { .. } => {} // nothing to do here

				KeySlot::Static { slot, name } => {
					let span = self.scope()[slot].span;
					self.emit_constant(self.source_string(name.as_str()), &OrEntireFile(span));
					self.scope_mut().mark_initialised(slot);
				}

				KeySlot::Dynamic { slot, attr } => {
					self.compile_attr(slot, &attr);
					self.scope_mut().mark_initialised(slot);
				}
			}

			if let Some(name) = overridable {
				let span = OrEntireFile(self.scope()[binding.value_slot].span);
				let value = binding.binding;
				self.thunk(binding.value_slot, &span, |c, s| {
					c.compile_identifier_access(s, OVERRIDES, &span);
					c.emit_force(&span);
					c.emit_constant(c.source_string(name.as_str()), &span);
					c.push_op(Op::AttrsTrySelect, &span);
					let not_found = c.push_op(Op::JumpIfNotFound, &span);
					c.push_u32(0);
					let found = c.push_op(Op::Jump, &span);
					c.push_u32(0);
					c.patch_jump(not_found);

					match value {
						Binding::InheritFrom {
							namespace,
							name,
							span,
							shared,
						} => {
							c.compile_inherit_namespace(s, &namespace, shared_slot(shared));
							c.emit_force(&namespace);
							c.emit_constant(c.source_string(name.as_str()), &span);
							c.push_op(Op::AttrsSelect, &span);
						}
						Binding::Plain { expr } => c.compile(s, expr),
						Binding::Set(set) => {
							let g = c.compile_bindings(s, set.kind, &set);
							c.scope_mut().end_scope(g);
						}
					}

					c.patch_jump(found);
				});
				self.scope_mut().mark_initialised(binding.value_slot);
				continue;
			}

			match binding.binding {
				// This entry is an inherit (from) expr. The value is placed on
				// the stack by selecting an attribute.
				Binding::InheritFrom {
					namespace,
					name,
					span,
					shared,
				} => {
					// Create a thunk wrapping value (which may be one as well)
					// to avoid forcing the from expr too early.
					let shared = shared_slot(shared);
					self.thunk(binding.value_slot, &namespace, |c, s| {
						c.compile_inherit_namespace(s, &namespace, shared);
						c.emit_force(&namespace);

						c.emit_constant(c.source_string(name.as_str()), &span);
						c.push_op(Op::AttrsSelect, &span);
					})
				}

				// Binding is "just" a plain expression that needs to be
				// compiled.
				Binding::Plain { expr } => self.compile(binding.value_slot, expr),

				// Binding is a merged or nested attribute set, and needs to be
				// recursively compiled as another binding.
				Binding::Set(set) => self.thunk(binding.value_slot, &set, |c, _| {
					let g = c.compile_bindings(binding.value_slot, set.kind, &set);
					c.scope_mut().end_scope(g);
				}),
			}

			// Any code after this point will observe the value in the right
			// stack slot, so mark it as initialised.
			self.scope_mut().mark_initialised(binding.value_slot);
		}

		// Final pass to emit finaliser instructions if necessary.
		for idx in value_indices {
			if self.scope()[idx].needs_finaliser {
				let stack_idx = self.scope().stack_index(idx);
				let span = self.scope()[idx].span;
				self.push_op(Op::Finalise, &OrEntireFile(span));
				self.push_uvarint(stack_idx.0 as u64)
			}
		}
	}

	fn compile_bindings<'t, N>(
		&mut self,
		slot: LocalIdx,
		kind: BindingsKind,
		node: &N,
	) -> ScopeGuard
	where
		N: ToSpan + HasEntryProxy<'t>,
	{
		let mut count = 0;
		let scope_guard = self.scope_mut().begin_scope("compile_bindings");

		// Vector to track all observed bindings.
		let mut bindings = TrackedBindings::new();

		// Statically known names defined so far, which CppNix's parser
		// rejects defining again.
		let mut declared = FxHashSet::default();
		let inherit_froms =
			self.compile_plain_inherits(slot, kind, &mut count, &mut declared, node);
		self.declare_namespaced_inherits(kind, inherit_froms, &mut bindings);
		self.declare_bindings(kind, &mut count, &mut bindings, &mut declared, node);

		// Check if we can bail out on empty bindings
		if count == 0 {
			// still need an attrset to exist, but it is empty.
			if kind.is_attrs() {
				self.emit_constant(Value::Attrs(NixAttrs::empty()), node);
				return scope_guard;
			}

			self.emit_warning(node, WarningKind::EmptyLet);
			return scope_guard;
		}

		// A recursive set with a statically named `__overrides` attribute
		// forces it while the set is built and updates the set with it. Plain
		// inherits are bound before this is known, so sibling references to
		// them still see the inherited value.
		let overrides = kind == BindingsKind::RecAttrs && declared.contains(OVERRIDES);

		self.declare_shared_namespaces(&mut bindings);
		let shared_namespaces = bindings.namespaces.len();

		// Actually bind values and ensure they are on the stack.
		self.bind_values(bindings, overrides);

		if kind.is_attrs() {
			// The shared namespaces have been captured by the values that
			// use them and are not attributes.
			for _ in 0..shared_namespaces {
				self.push_op(Op::Pop, node);
			}
			self.push_op(Op::Attrs, node);
			self.push_uvarint(count as u64);
		}

		if overrides {
			self.push_op(Op::Dup, node);
			self.emit_constant(OVERRIDES.into(), node);
			self.push_op(Op::AttrsSelect, node);
			self.emit_force(node);
			self.context_mut()
				.lambda
				.begin_context(&"while evaluating the `__overrides` attribute", None);
			self.push_op(Op::AssertAttrs, node);
			self.end_context();
			self.push_op(Op::AttrsUpdate, node);
		}

		scope_guard
	}

	/// Compile a standard `let ...; in ...` expression.
	///
	/// Unless in a non-standard scope, the encountered values are simply pushed
	/// on the stack and their indices noted in the entries vector.
	pub(super) fn compile_let_in(&mut self, slot: LocalIdx, node: &ast::LetIn, tail: bool) {
		let guard = self.compile_bindings(slot, BindingsKind::LetIn, node);

		// Deal with the body, then clean up the locals afterwards.
		self.compile_body(slot, node.body().unwrap(), tail);
		self.cleanup_scope(node, guard);
	}

	pub(super) fn compile_legacy_let(&mut self, slot: LocalIdx, node: &ast::LegacyLet) {
		self.emit_warning(node, WarningKind::DeprecatedLegacyLet);
		let g = self.compile_bindings(slot, BindingsKind::RecAttrs, node);

		// Remove the scope, but do not emit any additional cleanup
		// (OpAttrs consumes all of these locals).
		self.scope_mut().end_scope(g);

		let span = self.context().lambda.selection_span();
		self.context_mut().lambda.set_selection("body".into(), span);
		self.emit_constant("body".into(), node);
		self.push_op(Op::AttrsSelect, node);
		self.emit_force(node);
	}

	/// Is the given identifier defined *by the user* in any current scope?
	pub(super) fn is_user_defined(&self, ident: &str) -> bool {
		// Functions and thunks see the names of every context around them.
		self.contexts
			.iter()
			.any(|context| !matches!(context.scope.resolve_local(ident), LocalPosition::Unknown))
	}

	/// Resolve and compile access to an identifier in the scope.
	pub(super) fn compile_identifier_access<N: ToSpan + Clone>(
		&mut self,
		slot: LocalIdx,
		ident: &str,
		node: &N,
	) {
		match self.scope_mut().resolve_local(ident) {
			LocalPosition::Unknown => {
				// Are we possibly dealing with an upvalue?
				if let Some(idx) = self.resolve_upvalue_for_use(self.contexts.len() - 1, ident) {
					self.push_op(Op::GetUpvalue, node);
					self.push_uvarint(idx.0 as u64);
					return;
				}

				// Globals are the "upmost upvalues": they behave
				// exactly like a `let ... in` prepended to the
				// program's text, and the global scope is nothing
				// more than the parent scope of the root scope.
				if let Some(global) = self.globals.get(ident) {
					self.emit_constant(global.clone(), &self.span_for(node));
					return;
				}

				// If there is a non-empty `with`-stack (or a parent context
				// with one), emit a runtime dynamic resolution instruction.
				//
				// Since it is possible for users to e.g. assign a variable to a
				// dynamic resolution without actually using it, this operation
				// is wrapped in an extra thunk.
				if self.has_dynamic_ancestor() {
					self.thunk(slot, node, |c, _| {
						c.context_mut().captures_with_stack = true;
						c.emit_constant(ident.into(), node);
						c.push_op(Op::ResolveWith, node);
					});
					return;
				}

				// Otherwise, this variable is missing.
				self.emit_error(node, ErrorKind::UnknownStaticVariable(ident.to_string()));
			}

			LocalPosition::Known(idx) => {
				self.scope_mut().mark_used(idx);

				let stack_idx = self.scope().stack_index(idx);
				self.push_op(Op::GetLocal, node);
				self.push_uvarint(stack_idx.0 as u64);
			}

			// This identifier is referring to a value from the same scope which
			// is not yet defined. This identifier access must be thunked.
			LocalPosition::Recursive(idx) => {
				self.scope_mut().mark_used(idx);
				self.thunk(slot, node, move |compiler, _| {
					let upvalue_idx =
						compiler.add_upvalue(compiler.contexts.len() - 1, UpvalueKind::Local(idx));
					compiler.push_op(Op::GetUpvalue, node);
					compiler.push_uvarint(upvalue_idx.0 as u64);
				})
			}
		};
	}

	pub(super) fn compile_ident(&mut self, slot: LocalIdx, node: &ast::Ident) {
		let ident = node.ident_token().unwrap();
		self.compile_identifier_access(slot, ident.text(), node);
	}
}

/// Private compiler helpers related to bindings.
impl Compiler<'_, '_> {
	// ATTN: Also marks local backing the upvalue as used if any
	fn resolve_upvalue_for_use(&mut self, ctx_idx: usize, name: &str) -> Option<UpvalueIdx> {
		if ctx_idx == 0 {
			// There can not be any upvalue at the outermost context.
			return None;
		}

		// Determine whether the upvalue is a local in the enclosing context.
		match self.contexts[ctx_idx - 1].scope.resolve_local(name) {
			// recursive upvalues are dealt with the same way as standard known
			// ones, as thunks and closures are guaranteed to be placed on the
			// stack (i.e. in the right position) *during* their runtime
			// construction
			LocalPosition::Known(idx) | LocalPosition::Recursive(idx) => {
				self.contexts[ctx_idx - 1].scope.mark_used(idx);
				return Some(self.add_upvalue(ctx_idx, UpvalueKind::Local(idx)));
			}

			LocalPosition::Unknown => { /* continue below */ }
		};

		// If the upvalue comes from even further up, we need to recurse to make
		// sure that the upvalues are created at each level.
		if let Some(idx) = self.resolve_upvalue_for_use(ctx_idx - 1, name) {
			return Some(self.add_upvalue(ctx_idx, UpvalueKind::Upvalue(idx)));
		}

		None
	}

	fn add_upvalue(&mut self, ctx_idx: usize, kind: UpvalueKind) -> UpvalueIdx {
		// If there is already an upvalue closing over the specified index,
		// retrieve that instead.
		for (idx, existing) in self.contexts[ctx_idx].scope.upvalues.iter().enumerate() {
			if existing.kind == kind {
				return UpvalueIdx(idx);
			}
		}

		self.contexts[ctx_idx].scope.upvalues.push(Upvalue { kind });

		let idx = UpvalueIdx(self.contexts[ctx_idx].lambda.upvalue_count as usize);
		self.contexts[ctx_idx].lambda.upvalue_count += 1;
		idx
	}
}

/// The number of names an `inherit (e) ...` clause with namespace `node`
/// inherits.
fn inherit_froms_count(node: &ast::Expr) -> usize {
	// The namespace expression is inside the `(e)` node of the clause.
	node.parent()
		.and_then(|from| from.parent())
		.and_then(|inherit| inherit.cast::<ast::Inherit>())
		.map_or(1, |inherit| inherit.attrs().count())
}

/// Whether the names that the bindings of a set or `let` start with differ, as
/// far as they are known. Paths can only meet in a set where they start with
/// the same name, so nothing is defined twice if this holds for every set.
fn has_distinct_names<'a>(node: ast::AnyNode<'a>, names: &mut SmallNames<'a>) -> bool {
	names.clear();
	node.child_nodes().all(|child| {
		let mut attrs = match child.kind() {
			SyntaxKind::NODE_ATTRPATH_VALUE => {
				let attrpath = child.cast::<ast::AttrpathValue>().unwrap().attrpath();
				let first = attrpath.unwrap().attrs().next();
				return first.is_none_or(|attr| names.insert(attr));
			}
			SyntaxKind::NODE_INHERIT => child.cast::<ast::Inherit>().unwrap().attrs(),
			_ => return true,
		};
		attrs.all(|attr| names.insert(attr))
	})
}

/// A set of names that compares the first few without hashing them.
#[derive(Default)]
struct SmallNames<'a> {
	/// The [`mark`](Self::mark) of each of `few`.
	marks: Vec<u64>,
	few: Vec<Cow<'a, str>>,
	many: FxHashSet<Cow<'a, str>>,
}

impl<'a> SmallNames<'a> {
	const FEW: usize = 24;

	fn clear(&mut self) {
		self.marks.clear();
		self.few.clear();
		self.many.clear();
	}

	/// The length and both ends of a name, which tell most names apart.
	fn mark(name: &str) -> u64 {
		let bytes = name.as_bytes();
		let ends = match (bytes.first_chunk::<4>(), bytes.last_chunk::<4>()) {
			(Some(first), Some(last)) => {
				u64::from(u32::from_le_bytes(*first)) | u64::from(u32::from_le_bytes(*last)) << 32
			}
			_ => bytes
				.iter()
				.fold(0, |ends, &byte| ends << 8 | u64::from(byte)),
		};
		ends ^ (bytes.len() as u64).rotate_right(8)
	}

	/// Add the name of `attr`, if it is known. Returns whether it is new.
	fn insert(&mut self, attr: ast::Attr<'a>) -> bool {
		let name = match attr {
			ast::Attr::Ident(ident) => Cow::Borrowed(ident.text()),
			ast::Attr::Str(string) if let Some(text) = string.plain_text() => Cow::Borrowed(text),
			_ => match expr_static_attr_str(&attr) {
				Some(name) => Cow::Owned(name.into()),
				None => return true,
			},
		};
		if self.many.is_empty() {
			let mark = Self::mark(&name);
			if self.marks.contains(&mark) && self.few.contains(&name) {
				return false;
			}
			if self.few.len() < Self::FEW {
				self.marks.push(mark);
				self.few.push(name);
				return true;
			}
			self.many.extend(self.few.drain(..));
		}
		self.many.insert(name)
	}
}

/// Check duplicate definitions before lowering attribute paths into nested sets.
pub(super) fn check_duplicates(
	expr: &ast::Expr,
	file: &codemap::File,
	source: &SourceCode,
) -> EvalResult<()> {
	#[derive(Default)]
	struct Node {
		defined: Option<Span>,
		children: FxHashMap<SmolStr, Node>,
	}
	struct Prefix<'a> {
		parent: Option<&'a Prefix<'a>>,
		first: &'a str,
		rest: &'a [SmolStr],
	}
	impl Prefix<'_> {
		fn append(&self, key: &mut String) {
			if let Some(parent) = self.parent {
				parent.append(key);
				key.push('.');
			}
			key.push_str(self.first);
			for name in self.rest {
				key.push('.');
				key.push_str(name);
			}
		}
	}
	fn entries(
		syntax: ast::AnyNode<'_>,
		tree: &mut Node,
		prefix: Option<&Prefix<'_>>,
		visited: &mut FxHashSet<u32>,
		file: &codemap::File,
		source: &SourceCode,
	) -> EvalResult<()> {
		for child in syntax.child_nodes() {
			let mut binding = |mut attrs: &mut dyn Iterator<Item = ast::Attr>,
			                   value: Option<ast::Expr>| {
				let Some(first_attr) = attrs.next() else {
					return Ok(());
				};
				let Some(first_name) = expr_static_attr_str(&first_attr) else {
					return Ok(());
				};
				let mut rest = Vec::new();
				for attr in &mut attrs {
					let Some(name) = expr_static_attr_str(&attr) else {
						return Ok(());
					};
					rest.push(name);
				}
				let mut node = tree.children.entry(first_name.clone()).or_default();
				for name in &rest {
					node = node.children.entry(name.clone()).or_default();
				}
				let pos = first_attr.span_for(file);
				let full = Prefix {
					parent: prefix,
					first: &first_name,
					rest: &rest,
				};
				if let Some(original) = node.defined {
					let mut key = String::new();
					full.append(&mut key);
					return Err(Error::new(
						ErrorKind::DuplicateDefinition {
							key,
							original,
							duplicate: pos,
							dynamic: false,
						},
						pos,
						source.clone(),
					));
				}
				if let Some(ast::Expr::AttrSet(set)) = value {
					visited.insert(set.id());
					let next_prefix = (!node.children.is_empty()
						&& (prefix.is_some() || !first_name.is_empty() || !rest.is_empty()))
					.then_some(&full);
					entries(set.any(), node, next_prefix, visited, file, source)?;
				} else {
					node.defined = Some(pos);
				}
				Ok(())
			};
			match child.kind() {
				SyntaxKind::NODE_ATTRPATH_VALUE => {
					let entry = child.cast::<ast::AttrpathValue>().unwrap();
					binding(&mut entry.attrpath().unwrap().attrs(), entry.value())?;
				}
				SyntaxKind::NODE_INHERIT => {
					for attr in child.cast::<ast::Inherit>().unwrap().attrs() {
						binding(&mut std::iter::once(attr), None)?;
					}
				}
				_ => {}
			}
		}
		Ok(())
	}
	let tree = expr.tree();
	let (first, last) = (expr.first_token_index(), expr.last_token_index());
	let nodes = tree.facts.binding_nodes.iter().filter_map(|&id| {
		let node = tree.node(id);
		(first <= node.first && node.last <= last).then(|| expr.any().at(id))
	});
	let mut names = SmallNames::default();
	if nodes
		.clone()
		.all(|node| has_distinct_names(node, &mut names))
	{
		return Ok(());
	}
	let mut visited = FxHashSet::default();
	for syntax in nodes {
		if !visited.remove(&syntax.id()) {
			entries(
				syntax,
				&mut Node::default(),
				None,
				&mut visited,
				file,
				source,
			)?;
		}
	}
	Ok(())
}
