// ==============================================================================
// Caller-supplied cancellation for inference (hook type: `lang_ast`)
// ==============================================================================
//
// Inference polls the hook in `constrain` (every `RSS_CHECK_INTERVAL` ops),
// between SCC groups and bindings, and during canonicalization. A hook may
// return `true` to stop inference cooperatively (result: `Cancelled`) or
// panic to unwind (e.g. salsa's `unwind_if_revision_cancelled`). Inference
// holds no locks across poll points, so unwinding is safe.

use std::sync::Arc;

pub use lang_ast::CancelCheck;

/// How an inference run ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InferOutcome {
	#[default]
	Complete,
	/// Aborted under memory pressure (RSS limit). Partial results are usable.
	BailedOut,
	/// Stopped by the cancel hook. Results are incomplete; callers discard them.
	Cancelled,
}

impl crate::InferenceResult {
	/// Result with no types. Returned for cancelled runs.
	pub(crate) fn empty() -> Self {
		Self {
			arena: Arc::new(lang_ty::TypeArena::new()),
			name_ty_map: la_arena::ArenaMap::default(),
			exprs: crate::ExprTypes::default(),
			declared_ty_map: la_arena::ArenaMap::default(),
			signature: None,
			type_slots: 0,
		}
	}
}
