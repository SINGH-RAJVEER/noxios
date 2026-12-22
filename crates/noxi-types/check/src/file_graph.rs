// ==============================================================================
// File-Level Dependency Graph & Layered Ordering
// ==============================================================================
//
// Builds a file-level dependency graph from import scanning results, computes
// SCCs via Tarjan's algorithm, and topologically sorts them into layers.
// Files in the same layer have no dependencies on each other (or are in the
// same SCC) and can be inferred in parallel. Dependencies from prior layers
// are guaranteed to already have cached signatures.
//
// This enables cross-file type flow in batch mode (`tix check`) without the
// OOM risk of caching all signatures simultaneously — a reference-counted
// eviction strategy keeps only the "frontier" of needed signatures alive.

use rustc_hash::FxHashMap as HashMap;
use std::path::{Path, PathBuf};

use petgraph::algo::{condensation, toposort};
use petgraph::graph::{DiGraph, NodeIndex};

/// A group of files forming a strongly connected component.
pub struct SccGroup {
	pub files: Vec<PathBuf>,
	/// True if this SCC has >1 file (mutual imports) or a single file that
	/// imports itself. Cyclic SCCs benefit from fixpoint iteration.
	pub is_cyclic: bool,
}

/// A layer of SCCs at the same topological depth. All dependencies from
/// prior layers are guaranteed to have cached signatures before this layer
/// runs.
pub struct InferenceLayer {
	pub sccs: Vec<SccGroup>,
}

impl InferenceLayer {
	/// Flat list of all files in this layer (convenience for eviction logic).
	pub fn all_files(&self) -> impl Iterator<Item = &PathBuf> {
		self.sccs.iter().flat_map(|scc| scc.files.iter())
	}
}

/// Build inference layers preserving SCC grouping.
///
/// Like `build_file_layers`, but each layer contains a list of `SccGroup`s
/// rather than a flat file list. This allows callers to identify which files
/// are in non-trivial (cyclic) SCCs and apply fixpoint iteration to them.
///
/// O(V+E) overall — trivial for even 40K files.
pub fn build_file_layers_with_sccs(
	file_imports: &HashMap<PathBuf, Vec<PathBuf>>,
) -> Vec<InferenceLayer> {
	if file_imports.is_empty() {
		return vec![];
	}

	// =========================================================================
	// Step A: Build the raw file graph and condensation DAG
	// =========================================================================

	let mut graph: DiGraph<PathBuf, ()> = DiGraph::new();
	let mut node_map: HashMap<&Path, NodeIndex> = HashMap::default();

	for path in file_imports.keys() {
		let idx = graph.add_node(path.clone());
		node_map.insert(path.as_path(), idx);
	}

	// Track self-edges before condensation (condensation strips them).
	let mut has_self_edge: rustc_hash::FxHashSet<NodeIndex> = rustc_hash::FxHashSet::default();

	for (importer, deps) in file_imports {
		let from = node_map[importer.as_path()];
		for dep in deps {
			if let Some(&to) = node_map.get(dep.as_path()) {
				if from == to {
					has_self_edge.insert(from);
				}
				graph.add_edge(from, to, ());
			}
		}
	}

	// Map from original graph NodeIndex → condensed SCC NodeIndex so we can
	// check self-edges on singleton SCCs.
	let mut original_to_condensed: HashMap<NodeIndex, NodeIndex> = HashMap::default();

	let condensed = condensation(graph, true);

	// Build reverse mapping: for each condensed node, record which original
	// nodes are members.
	for cnode in condensed.node_indices() {
		for original_path in &condensed[cnode] {
			if let Some(&orig_idx) = node_map.get(original_path.as_path()) {
				original_to_condensed.insert(orig_idx, cnode);
			}
		}
	}

	// =========================================================================
	// Step B: Compute depth and group into layers (preserving SCC structure)
	// =========================================================================

	let topo_order = match toposort(&condensed, None) {
		Ok(order) => order,
		Err(_) => {
			// Should never happen on a condensation DAG, but handle gracefully.
			let all_files: Vec<PathBuf> = file_imports.keys().cloned().collect();
			return vec![InferenceLayer {
				sccs: vec![SccGroup {
					files: all_files,
					is_cyclic: true,
				}],
			}];
		}
	};

	let mut depth: HashMap<NodeIndex, usize> =
		HashMap::with_capacity_and_hasher(topo_order.len(), Default::default());

	for &node in topo_order.iter().rev() {
		let max_dep_depth = condensed
			.neighbors(node)
			.filter_map(|succ| depth.get(&succ))
			.max()
			.copied();

		let node_depth = match max_dep_depth {
			Some(d) => d + 1,
			None => 0,
		};
		depth.insert(node, node_depth);
	}

	let max_depth = depth.values().copied().max().unwrap_or(0);
	let mut layers: Vec<InferenceLayer> = (0..=max_depth)
		.map(|_| InferenceLayer { sccs: Vec::new() })
		.collect();

	for (&cnode, &d) in &depth {
		let files: Vec<PathBuf> = condensed[cnode].to_vec();
		let is_cyclic = if files.len() > 1 {
			true
		} else {
			// Single-file SCC: cyclic only if it imports itself.
			files
				.first()
				.and_then(|p| node_map.get(p.as_path()))
				.is_some_and(|orig_idx| has_self_edge.contains(orig_idx))
		};
		layers[d].sccs.push(SccGroup { files, is_cyclic });
	}

	layers.retain(|l| !l.sccs.is_empty());
	layers
}

/// Build inference layers from a file-level import graph.
///
/// Input: map from canonical file path → list of its canonical import targets
/// (already filtered to in-project files by the caller).
///
/// Returns layers ordered by depth (layer 0 = leaves with no in-project
/// dependencies, processed first). Files within the same SCC are grouped
/// into a single layer. Independent files at the same topological depth
/// share a layer so they can be inferred in parallel.
///
/// O(V+E) overall — trivial for even 40K files.
pub fn build_file_layers(file_imports: &HashMap<PathBuf, Vec<PathBuf>>) -> Vec<Vec<PathBuf>> {
	build_file_layers_with_sccs(file_imports)
		.into_iter()
		.map(|layer| layer.sccs.into_iter().flat_map(|scc| scc.files).collect())
		.collect()
}

/// Compute importer counts for reference-counted eviction.
///
/// Returns a map from each file to the number of in-project files that import
/// it. Files with 0 importers (leaves that nobody depends on) are not present
/// in the map.
pub fn compute_importer_counts(
	file_imports: &HashMap<PathBuf, Vec<PathBuf>>,
) -> HashMap<PathBuf, usize> {
	let mut counts: HashMap<PathBuf, usize> = HashMap::default();
	let project_files: rustc_hash::FxHashSet<&PathBuf> = file_imports.keys().collect();

	for deps in file_imports.values() {
		for dep in deps {
			// Only count in-project dependencies.
			if project_files.contains(dep) {
				*counts.entry(dep.clone()).or_default() += 1;
			}
		}
	}
	counts
}
