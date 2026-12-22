//! The locked inputs of a flake, resolved to their store paths from
//! `flake.lock` without fetching anything.

use std::path::{Path, PathBuf};

use nix_compat::nixhash::NixHash;
use serde_json::Value as Json;

use crate::eval::Input;

/// The store directory, `NIX_STORE_DIR` or `/nix/store`.
fn store_dir() -> PathBuf {
	std::env::var_os("NIX_STORE_DIR").map_or_else(|| PathBuf::from("/nix/store"), PathBuf::from)
}

/// The store path of a source tree with this NAR hash, as fetchers name it.
pub fn source_path(nar_hash: &str) -> Option<PathBuf> {
	let hash = NixHash::from_str(nar_hash, None).ok()?;
	let path =
		nix_compat::store_path::build_ca_path("source", true, &hash, Vec::new(), false).ok()?;
	Some(store_dir().join(path.to_string()))
}

/// The node a root input refers to, following `follows` paths.
fn resolve<'j>(
	nodes: &'j serde_json::Map<String, Json>,
	root: &str,
	target: &Json,
	depth: usize,
) -> Option<&'j str> {
	if depth > 16 {
		return None;
	}
	match target {
		Json::String(node) => nodes.get_key_value(node.as_str()).map(|(k, _)| k.as_str()),
		Json::Array(path) => {
			let mut node = root;
			for step in path {
				let next = nodes.get(node)?.get("inputs")?.get(step.as_str()?)?;
				node = resolve(nodes, root, next, depth + 1)?;
			}
			nodes.get_key_value(node).map(|(k, _)| k.as_str())
		}
		_ => None,
	}
}

/// One root input and why its path is unknown, if it is.
#[derive(Clone, Debug)]
pub struct LockedInput {
	pub input: Input,
	pub problem: Option<String>,
}

/// The inputs of the flake in `dir`, from its `flake.lock`.
pub fn inputs(dir: &Path) -> Option<Vec<LockedInput>> {
	let text = std::fs::read_to_string(dir.join("flake.lock")).ok()?;
	let lock: Json = serde_json::from_str(&text).ok()?;
	let nodes = lock.get("nodes")?.as_object()?;
	let root = lock.get("root")?.as_str()?;
	let mut out = Vec::new();
	for (name, target) in nodes.get(root)?.get("inputs")?.as_object()? {
		let node = resolve(nodes, root, target, 0).and_then(|n| nodes.get(n));
		let flake = node
			.and_then(|n| n.get("flake"))
			.and_then(Json::as_bool)
			.unwrap_or(true);
		let locked = node.and_then(|n| n.get("locked"));
		let nar_hash = locked.and_then(|l| l.get("narHash")).and_then(Json::as_str);
		let (path, problem) = match nar_hash.and_then(source_path) {
			Some(path) if path.exists() => (Some(path), None),
			Some(path) => (
				None,
				Some(format!(
					"{} is not in the store; noxi does not fetch it",
					path.display()
				)),
			),
			None if locked.and_then(|l| l.get("type")).and_then(Json::as_str) == Some("path") => {
				let path = locked
					.and_then(|l| l.get("path"))
					.and_then(Json::as_str)
					.map(|p| dir.join(p));
				(path, None)
			}
			None => (None, Some("the lock has no NAR hash for it".to_owned())),
		};
		out.push(LockedInput {
			input: Input {
				name: name.clone(),
				path,
				flake,
			},
			problem,
		});
	}
	Some(out)
}

/// The inputs of the flake whose `flake.nix` is `file`.
pub fn inputs_for(file: &Path) -> Option<Vec<LockedInput>> {
	if file.file_name()? != "flake.nix" {
		return None;
	}
	inputs(file.parent()?)
}

#[cfg(test)]
mod tests {
	/// The NAR hashes of this repository's own lock name the store paths
	/// the fetchers produced, including the pinned Nixpkgs.
	#[test]
	fn nar_hashes_name_their_store_paths() {
		let Some(nixpkgs) = std::env::var_os("NOXI_NIXPKGS").map(std::path::PathBuf::from) else {
			return;
		};
		let lock =
			std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../flake.lock"))
				.unwrap();
		let lock: serde_json::Value = serde_json::from_str(&lock).unwrap();
		let paths: Vec<_> = lock["nodes"]
			.as_object()
			.unwrap()
			.values()
			.filter_map(|node| node["locked"]["narHash"].as_str())
			.filter_map(super::source_path)
			.collect();
		assert!(
			paths.contains(&nixpkgs),
			"{} not among {paths:?}",
			nixpkgs.display()
		);
		assert_eq!(super::source_path("not a hash"), None);
	}
}
