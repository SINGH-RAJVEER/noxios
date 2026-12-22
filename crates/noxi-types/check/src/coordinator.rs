// ==============================================================================
// InferenceCoordinator: demand-driven cross-file type inference
// ==============================================================================
//
// Manages a concurrent cache of inferred file signatures (root types) and
// provides demand-driven inference: when file A imports file B, B is inferred
// first and A gets B's real type instead of ⊤.
//
// Two modes of operation:
//   - Active: `demand_file()` recursively infers a file and its transitive
//     imports. Used by `tix inspect`.
//   - Passive: `set_signature()` / `get_signature()` for `tix check`, which
//     schedules files itself and caches each result.
//
// The coordinator does NOT own syntax data. Syntax extraction is
// delegated to a `SyntaxProvider` trait.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dashmap::DashMap;
use parking_lot::{Condvar, Mutex};

use crate::imports::{
	import_errors_to_diagnostics, resolve_import_types, ImportError, ImportErrorKind, ImportTable,
};
use crate::{
	run_inference, CheckResult, FileSignature, InferOutcome, InferenceInputs, SyntaxBundle,
};
use lang_ty::Scheme;

// ==============================================================================
// SyntaxProvider trait
// ==============================================================================

/// Provides syntax-phase data for a file. The coordinator calls this to get
/// the prerequisites for inference. Implementations handle file I/O,
/// file I/O, and context resolution.
///
/// Must be `Send + Sync` because demand-driven inference may run on rayon
/// threads concurrently.
pub trait SyntaxProvider: Send + Sync {
	/// Extract all syntax data needed for inference from a file path.
	/// Returns `None` if the file cannot be read or parsed.
	fn syntax_for_file(&self, path: &Path) -> Option<SyntaxBundle>;
}

// ==============================================================================
// FileSlot: concurrent computation tracking
// ==============================================================================

/// State of a file in the coordinator cache. Tracks whether inference is
/// in-progress (so other threads can wait) or complete.
enum FileSlot {
	/// Inference is in-progress on some thread. Other threads wait on the
	/// condvar and reuse the result when it's ready.
	Computing {
		/// Signaled when inference completes and the slot transitions to Ready.
		notify: Arc<(Mutex<bool>, Condvar)>,
	},
	/// Inference completed. The signature is `None` if inference failed or
	/// the file has no meaningful root type.
	Ready(Option<FileSignature>),
}

// ==============================================================================
// CoordinatedResult
// ==============================================================================

/// Result of a demand-driven inference for a single file.
pub struct CoordinatedResult {
	pub check_result: CheckResult,
	pub signature: Option<FileSignature>,
}

// ==============================================================================
// InferenceCoordinator
// ==============================================================================

pub struct InferenceCoordinator {
	/// Concurrent cache of file inference state.
	cache: DashMap<PathBuf, FileSlot>,

	/// Concurrent cache of resolved type exports per file.
	type_export_cache: DashMap<PathBuf, TypeExportSlot>,

	/// RSS limit (MB) for demand-driven inference. `None` disables it.
	rss_limit_mb: Option<f64>,

	limits: crate::InferenceLimits,
}

/// State of a file's type exports in the coordinator cache.
enum TypeExportSlot {
	/// Type export resolution in-progress — other threads wait on condvar.
	Computing { notify: Arc<(Mutex<bool>, Condvar)> },
	/// Type exports resolved.
	Ready(HashMap<smol_str::SmolStr, comment_parser::ParsedTy>),
}

// Thread-local set of files currently being inferred on this thread.
// Used to detect import cycles (A imports B imports A) and break them
// by returning ⊤ for the back-edge.
thread_local! {
	static IN_PROGRESS: RefCell<HashSet<PathBuf>> = RefCell::new(HashSet::default());
	/// Files whose type exports are being resolved via partial inference on
	/// this thread. Re-entry would wait on our own `Computing` slot forever.
	static TYPE_EXPORTS_IN_PROGRESS: RefCell<HashSet<PathBuf>> = RefCell::new(HashSet::default());
	/// Files whose in-progress work was re-entered from a dependency on this
	/// thread. Consumed by `resolve_type_imports` of that file to report the
	/// cycle where the user can see it.
	static CYCLE_HITS: RefCell<HashSet<PathBuf>> = RefCell::new(HashSet::default());
}

fn note_cycle_hit(path: &Path) {
	CYCLE_HITS.with(|s| s.borrow_mut().insert(path.to_path_buf()));
}

fn take_cycle_hit(path: &Path) -> bool {
	CYCLE_HITS.with(|s| s.borrow_mut().remove(path))
}

/// Where cross-file type references find their dependencies.
#[derive(Clone, Copy)]
pub enum Deps<'a> {
	/// Infer dependencies on demand.
	Demand(&'a dyn SyntaxProvider),
	/// Use only what is already cached: the caller schedules dependencies
	/// first (`tix check`).
	Cached,
}

/// Resolved cross-file type references for one file.
#[derive(Default)]
pub struct TypeImportResolution {
	pub imported_type_exports: crate::ImportedTypeExports,
	pub typeof_import_types: crate::TypeofImportTypes,
	/// Cyclic type imports, one per offending path.
	pub errors: Vec<ImportError>,
}

impl InferenceCoordinator {
	pub fn new() -> Self {
		Self::with_rss_limit(None)
	}

	/// Coordinator whose demand-driven inferences bail out once process RSS
	/// exceeds `rss_limit_mb`.
	pub fn with_rss_limit(rss_limit_mb: Option<f64>) -> Self {
		Self {
			cache: DashMap::new(),
			type_export_cache: DashMap::new(),
			rss_limit_mb,
			limits: crate::InferenceLimits::default(),
		}
	}

	pub fn with_limits(mut self, limits: crate::InferenceLimits) -> Self {
		self.limits = limits;
		self
	}

	pub fn limits(&self) -> crate::InferenceLimits {
		self.limits
	}

	/// Build a cache-hit result: no inference was run, just returning the
	/// previously computed signature.
	fn cached_result(sig: &Option<FileSignature>) -> CoordinatedResult {
		CoordinatedResult {
			check_result: CheckResult {
				inference: None,
				diagnostics: vec![],
				outcome: InferOutcome::Complete,
			},
			signature: sig.clone(),
		}
	}

	// =========================================================================
	// Active mode: demand-driven inference
	// =========================================================================

	/// Infer a file and all its transitive imports on demand.
	///
	/// If the file is already cached, returns the cached signature immediately.
	/// If another thread is computing the same file, blocks and waits for the
	/// result. Import cycles on the same thread are detected and broken with ⊤.
	///
	/// **Blocking behavior:** When waiting for another thread, this blocks the
	/// current rayon worker on a Condvar. Deep import chains (A→B→C→D→...)
	/// serialize inference for those files, and each blocked worker is
	/// unavailable for other rayon work items. The thread pool must be larger
	/// than the maximum import chain depth to avoid starvation. In batch mode
	/// this is mitigated by the typically flat structure of most Nix projects.
	pub fn demand_file(
		&self,
		path: &Path,
		syntax_provider: &dyn SyntaxProvider,
	) -> Option<CoordinatedResult> {
		// Fast path: already computed.
		if let Some(entry) = self.cache.get(path) {
			if let FileSlot::Ready(ref sig) = *entry {
				return Some(Self::cached_result(sig));
			}
		}

		// Cycle detection: if this thread is already inferring this file,
		// we have an import cycle. Return None (maps to ⊤ in the importer).
		let is_cycle = IN_PROGRESS.with(|s| !s.borrow_mut().insert(path.to_path_buf()));
		if is_cycle {
			note_cycle_hit(path);
			return None;
		}

		// Try to claim this file for computation. If another thread is
		// already computing it, wait for the result.
		let notify = Arc::new((Mutex::new(false), Condvar::new()));
		let should_compute = {
			let entry =
				self.cache
					.entry(path.to_path_buf())
					.or_insert_with(|| FileSlot::Computing {
						notify: Arc::clone(&notify),
					});

			match &*entry {
				FileSlot::Ready(sig) => {
					// Another thread finished between our check and entry.
					let result = Self::cached_result(sig);
					IN_PROGRESS.with(|s| s.borrow_mut().remove(path));
					return Some(result);
				}
				FileSlot::Computing {
					notify: existing_notify,
				} => {
					// Check if this is our own notify (we just inserted it)
					// or another thread's.
					if Arc::ptr_eq(existing_notify, &notify) {
						// We inserted it — we should compute.
						true
					} else {
						// Another thread is computing. Wait on their notify.
						let their_notify = Arc::clone(existing_notify);
						drop(entry);
						let (lock, cvar) = &*their_notify;
						let mut done = lock.lock();
						while !*done {
							cvar.wait(&mut done);
						}
						// Now the result should be in the cache.
						IN_PROGRESS.with(|s| s.borrow_mut().remove(path));
						if let Some(entry) = self.cache.get(path) {
							if let FileSlot::Ready(ref sig) = *entry {
								return Some(Self::cached_result(sig));
							}
						}
						return None;
					}
				}
			}
		};

		if !should_compute {
			IN_PROGRESS.with(|s| s.borrow_mut().remove(path));
			return None;
		}

		// Actually compute: extract syntax, resolve imports, run inference.
		let result = self.compute_file(path, syntax_provider);

		// Store result and notify waiters.
		// Only cache successful results — failed files (provider returned None)
		// should not be cached permanently, since the file may become available
		// later (e.g. created on disk, or temporarily unreadable).
		match &result {
			Some(r) => {
				self.cache
					.insert(path.to_path_buf(), FileSlot::Ready(r.signature.clone()));
			}
			None => {
				self.cache.remove(path);
			}
		}
		let (lock, cvar) = &*notify;
		*lock.lock() = true;
		cvar.notify_all();

		IN_PROGRESS.with(|s| s.borrow_mut().remove(path));
		result
	}

	// =========================================================================
	// Type export resolution
	// =========================================================================

	/// Demand resolved type exports for a file. Returns the fully resolved
	/// exports where `TypeOf(name)` has been substituted with the actual
	/// inferred type via partial inference. Results are cached.
	pub fn demand_type_exports(
		&self,
		path: &Path,
		syntax_provider: &dyn SyntaxProvider,
	) -> Option<HashMap<smol_str::SmolStr, comment_parser::ParsedTy>> {
		// 0. Re-entry from our own partial inference (this file's typeof
		// export value-imports a file whose annotations import this file's
		// types). Waiting on the Computing slot below would deadlock.
		let is_cycle = TYPE_EXPORTS_IN_PROGRESS.with(|s| s.borrow().contains(path));
		if is_cycle {
			note_cycle_hit(path);
			return None;
		}

		// 1. Check cache
		if let Some(entry) = self.type_export_cache.get(path) {
			match &*entry {
				TypeExportSlot::Ready(exports) => return Some(exports.clone()),
				TypeExportSlot::Computing { notify } => {
					let notify = notify.clone();
					drop(entry);
					let (lock, cvar) = &*notify;
					let mut done = lock.lock();
					while !*done {
						cvar.wait(&mut done);
					}
					drop(done);
					return self.type_export_cache.get(path).and_then(|e| match &*e {
						TypeExportSlot::Ready(exports) => Some(exports.clone()),
						_ => None,
					});
				}
			}
		}

		// 2. Parse file, extract raw type exports
		let bundle = syntax_provider.syntax_for_file(path)?;
		let raw_exports = crate::extract_type_exports(&bundle.module);

		if raw_exports.is_empty() {
			self.type_export_cache.insert(
				path.to_path_buf(),
				TypeExportSlot::Ready(HashMap::default()),
			);
			return Some(HashMap::default());
		}

		// 3. Check if any exports contain typeof
		let typeof_targets = crate::find_typeof_targets(&raw_exports);

		if typeof_targets.is_empty() {
			// Pure parse-level types — no inference needed
			self.type_export_cache.insert(
				path.to_path_buf(),
				TypeExportSlot::Ready(raw_exports.clone()),
			);
			return Some(raw_exports);
		}

		// 4. Partial inference needed — claim the Computing slot
		let notify = Arc::new((Mutex::new(false), Condvar::new()));
		self.type_export_cache.insert(
			path.to_path_buf(),
			TypeExportSlot::Computing {
				notify: notify.clone(),
			},
		);
		TYPE_EXPORTS_IN_PROGRESS.with(|s| s.borrow_mut().insert(path.to_path_buf()));

		// Find max SCC group index needed
		let max_group = typeof_targets
			.iter()
			.filter_map(|name| {
				crate::find_scc_group_for_name(&bundle.module, &bundle.grouped_defs, name)
			})
			.max()
			.unwrap_or(0);

		// Resolve value-level imports for the partial inference
		let import_resolution = resolve_import_types(
			&bundle.imports,
			|dep_path| {
				if let Some(sig) = self.get_signature(dep_path) {
					return Some(sig);
				}
				let dep_result = self.demand_file(dep_path, syntax_provider)?;
				dep_result.signature.map(|s| s.scheme)
			},
			Some(&bundle.registry),
		);

		let inputs = InferenceInputs {
			module: Arc::new(bundle.module),
			module_indices: Arc::new(bundle.module_indices),
			name_res: Arc::new(bundle.name_res),
			grouped_defs: Arc::new(bundle.grouped_defs),
			registry: bundle.registry,
			import_types: import_resolution.types,
			import_diagnostics: vec![],
			context_args: bundle.context_args,
			rss_limit_mb: self.rss_limit_mb,
			cancel_check: None,
			file_path: Some(path.to_path_buf()),
			imported_type_exports: HashMap::default(),
			typeof_import_types: HashMap::default(),
			mode: crate::InferenceMode::Full,
			limits: self.limits,
		};

		let binding_types =
			crate::run_partial_inference(&inputs, max_group, &typeof_targets).binding_types;
		TYPE_EXPORTS_IN_PROGRESS.with(|s| s.borrow_mut().remove(path));

		// 5. Resolve typeof references in exports
		let resolved_exports = crate::resolve_export_typeof(&raw_exports, &binding_types);

		// Signal completion
		let (lock, cvar) = &*notify;
		*lock.lock() = true;
		cvar.notify_all();
		self.type_export_cache.insert(
			path.to_path_buf(),
			TypeExportSlot::Ready(resolved_exports.clone()),
		);

		Some(resolved_exports)
	}

	/// Resolve the cross-file type references (`import("x").T`,
	/// `typeof import("x")`) of the file at `path`.
	///
	/// With `Deps::Demand`, the caller holds `path` in progress, so a
	/// dependency whose inference leads back here is reported as a cycle in
	/// `errors` rather than silently degrading in the dependency (whose
	/// diagnostics the user never sees). With `Deps::Cached`, only what is
	/// already cached is used.
	pub fn resolve_type_imports(
		&self,
		path: &Path,
		module: &lang_ast::Module,
		binding_exprs: &HashMap<lang_ast::NameId, lang_ast::ExprId>,
		table: &ImportTable,
		deps: Deps,
	) -> TypeImportResolution {
		let mut res = TypeImportResolution::default();

		// Hits recorded during value-import resolution are not ours to report.
		take_cycle_hit(path);

		for import in &table.types {
			let target = &import.target;
			let exports = match deps {
				Deps::Demand(provider) => self.demand_type_exports(target, provider),
				Deps::Cached => self.cached_type_exports(target),
			};
			if let Some(exports) = exports.filter(|e| !e.is_empty()) {
				res.imported_type_exports
					.insert(import.written.clone(), Arc::new(exports));
			}

			// Demanded even without `typeof`: inferring the target is what
			// finds a cycle through its own type imports.
			let sig = self.get_signature(target).or_else(|| match deps {
				Deps::Demand(provider) => self
					.demand_file(target, provider)?
					.signature
					.map(|s| s.scheme),
				Deps::Cached => None,
			});
			if let Some(sig) = sig {
				res.typeof_import_types.insert(import.written.clone(), sig);
			}

			if take_cycle_hit(path) {
				res.errors.push(ImportError {
					kind: ImportErrorKind::CyclicTypeImport(target.clone()),
					at_expr: import.at_expr(module, binding_exprs),
				});
			}
		}

		res
	}

	/// Cached type exports of `path`, if resolved.
	fn cached_type_exports(
		&self,
		path: &Path,
	) -> Option<HashMap<smol_str::SmolStr, comment_parser::ParsedTy>> {
		match &*self.type_export_cache.get(path)? {
			TypeExportSlot::Ready(exports) => Some(exports.clone()),
			TypeExportSlot::Computing { .. } => None,
		}
	}

	/// Cache the resolved type exports of `path` (passive mode).
	pub fn set_type_exports(
		&self,
		path: &Path,
		exports: HashMap<smol_str::SmolStr, comment_parser::ParsedTy>,
	) {
		self.type_export_cache
			.insert(path.to_path_buf(), TypeExportSlot::Ready(exports));
	}

	// =========================================================================
	// Active mode: file inference
	// =========================================================================

	/// The core computation: extract syntax, scan imports, demand dependencies,
	/// build InferenceInputs, run inference, extract signature.
	fn compute_file(
		&self,
		path: &Path,
		syntax_provider: &dyn SyntaxProvider,
	) -> Option<CoordinatedResult> {
		let bundle = syntax_provider.syntax_for_file(path)?;

		// Demand each dependency's type from the cache. Dependencies that
		// aren't cached yet are inferred recursively.
		let import_resolution = resolve_import_types(
			&bundle.imports,
			|dep_path| {
				// Try the cache first (fast path).
				if let Some(sig) = self.get_signature(dep_path) {
					return Some(sig);
				}
				// Demand-driven: infer the dependency.
				let dep_result = self.demand_file(dep_path, syntax_provider)?;
				dep_result.signature.map(|s| s.scheme)
			},
			Some(&bundle.registry),
		);

		let mut import_diagnostics = import_errors_to_diagnostics(&import_resolution.errors);

		// Scan doc comments for cross-file type references and resolve them.
		let type_imports = self.resolve_type_imports(
			path,
			&bundle.module,
			&bundle.module_indices.binding_expr,
			&bundle.imports,
			Deps::Demand(syntax_provider),
		);
		import_diagnostics.extend(import_errors_to_diagnostics(&type_imports.errors));
		let imported_type_exports = type_imports.imported_type_exports;
		let typeof_import_types = type_imports.typeof_import_types;

		// Build InferenceInputs and run inference.
		let inputs = InferenceInputs {
			module: Arc::new(bundle.module),
			module_indices: Arc::new(bundle.module_indices),
			name_res: Arc::new(bundle.name_res),
			grouped_defs: Arc::new(bundle.grouped_defs),
			registry: bundle.registry,
			import_types: import_resolution.types,
			import_diagnostics,
			context_args: bundle.context_args,
			rss_limit_mb: self.rss_limit_mb,
			cancel_check: None,
			file_path: Some(path.to_path_buf()),
			imported_type_exports,
			typeof_import_types,
			mode: crate::InferenceMode::SignatureOnly,
			limits: self.limits,
		};

		let check_result = run_inference(&inputs);

		// Extract root type as the file's signature.
		let signature = crate::extract_file_signature(&check_result);

		Some(CoordinatedResult {
			check_result,
			signature,
		})
	}

	// =========================================================================
	// Passive mode: cache read/write for `tix check`
	// =========================================================================

	/// Get the cached root type for a file, if available.
	pub fn get_signature(&self, path: &Path) -> Option<Arc<Scheme>> {
		self.cache.get(path).and_then(|entry| match &*entry {
			FileSlot::Ready(Some(sig)) => Some(Arc::clone(&sig.scheme)),
			_ => None,
		})
	}

	/// Store a file's signature in the cache (passive mode).
	/// Returns `true` if the signature changed (callers use this to decide
	/// whether to trigger dependent re-analysis).
	///
	/// Uses structural equality (not identity) so that re-inferring a file
	/// with the same result doesn't trigger cascading re-analysis.
	pub fn set_signature(&self, path: &Path, sig: FileSignature) -> bool {
		let changed = self
			.cache
			.get(path)
			.map(|entry| match &*entry {
				FileSlot::Ready(Some(existing)) => existing.scheme != sig.scheme,
				_ => true,
			})
			.unwrap_or(true);

		if changed {
			self.cache
				.insert(path.to_path_buf(), FileSlot::Ready(Some(sig)));
		}
		changed
	}

	/// Resolve value import types from the coordinator's cache.
	pub fn resolve_imports(
		&self,
		table: &ImportTable,
		registry: Option<&crate::aliases::TypeAliasRegistry>,
	) -> crate::imports::ImportResolution {
		resolve_import_types(table, |p| self.get_signature(p), registry)
	}

	/// Remove signatures for a batch of files. Used by the CLI's
	/// reference-counted eviction to drop signatures whose importers
	/// have all been processed.
	pub fn remove_signatures_batch(&self, paths: &[PathBuf]) {
		for path in paths {
			self.cache.remove(path.as_path());
		}
	}
}

impl Default for InferenceCoordinator {
	fn default() -> Self {
		Self::new()
	}
}
