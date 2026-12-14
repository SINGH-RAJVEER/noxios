//! Closure transfers and rewriting to recursive content addresses.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

use nix_compat::nixhash::{CAHash, HashAlgo, NixHash};
use nix_compat::store_path::{StorePath, build_ca_path};

use crate::binary_cache::BinaryCache;
use crate::{Error, Result, Store, ValidPathInfo};

/// The source operations needed to transfer a closure.
pub trait ClosureSource {
	fn path_info(&self, path: &StorePath) -> Result<ValidPathInfo>;
	fn write_nar(&self, path: &StorePath, sink: &mut dyn Write) -> Result<()>;
}

impl<T: Store + ?Sized> ClosureSource for T {
	fn path_info(&self, path: &StorePath) -> Result<ValidPathInfo> {
		self.query_path_info(path)?
			.ok_or_else(|| Error::InvalidPath(path.to_absolute_path()))
	}

	fn write_nar(&self, path: &StorePath, sink: &mut dyn Write) -> Result<()> {
		self.nar_from_path(path, sink)
	}
}

impl ClosureSource for BinaryCache {
	fn path_info(&self, path: &StorePath) -> Result<ValidPathInfo> {
		self.query_path_info(path)?
			.map(|cached| cached.info)
			.filter(|info| info.path == *path)
			.ok_or_else(|| Error::InvalidPath(path.to_absolute_path()))
	}

	fn write_nar(&self, path: &StorePath, sink: &mut dyn Write) -> Result<()> {
		let cached = self
			.query_path_info(path)?
			.filter(|cached| cached.info.path == *path)
			.ok_or_else(|| Error::InvalidPath(path.to_absolute_path()))?;
		self.copy_nar(&cached, sink)
	}
}

/// Read the closure metadata, with references ordered before their users.
fn closure_infos(
	source: &(impl ClosureSource + ?Sized),
	roots: &BTreeSet<StorePath>,
) -> Result<Vec<ValidPathInfo>> {
	let mut by_path = BTreeMap::new();
	let mut pending: Vec<_> = roots.iter().cloned().collect();
	while let Some(path) = pending.pop() {
		if !by_path.contains_key(&path) {
			let info = source.path_info(&path)?;
			pending.extend(info.references.iter().cloned());
			by_path.insert(path, info);
		}
	}

	let mut pending: Vec<_> = by_path
		.keys()
		.rev()
		.cloned()
		.map(|path| (path, false))
		.collect();
	let mut active = BTreeSet::new();
	let mut ordered = Vec::new();
	while let Some((path, done)) = pending.pop() {
		if done {
			active.remove(&path);
			ordered.push(by_path.remove(&path).expect("active closure member"));
			continue;
		}
		let Some(info) = by_path.get(&path) else {
			continue;
		};
		if !active.insert(path.clone()) {
			return Err(Error::Other(format!(
				"cycle detected in the references of '{}'",
				path.to_absolute_path()
			)));
		}
		pending.push((path.clone(), true));
		pending.extend(
			info.references
				.iter()
				.rev()
				.filter(|reference| **reference != path)
				.cloned()
				.map(|reference| (reference, false)),
		);
	}
	Ok(ordered)
}

/// Copy missing closure members, checking signatures at the destination.
pub fn copy_closure(
	source: &(impl ClosureSource + ?Sized),
	destination: &dyn Store,
	roots: &BTreeSet<StorePath>,
	location: &str,
) -> Result<()> {
	let mut missing = Vec::new();
	for mut info in closure_infos(source, roots)? {
		destination.add_temp_root(&info.path)?;
		if !destination.is_valid_path(&info.path)? {
			info.ultimate = false;
			missing.push(info);
		}
	}
	if missing.is_empty() {
		return Ok(());
	}
	log(&format!("copying {} paths...", missing.len()));
	destination.add_multiple_to_store(
		&missing,
		&mut |path, sink| {
			log(&format!(
				"copying path '{}' {location}...",
				path.to_absolute_path()
			));
			source.write_nar(path, sink)
		},
		false,
		true,
	)
}

fn log(message: &str) {
	nix_compat::log::logger::log(nix_compat::log::VerbosityLevel::Info, message);
}

/// `makeContentAddressed`: copy the closure of `roots` from `source` to
/// `destination` as NAR-hashed content-addressed paths, rewriting the
/// references between them. Returns the old and new path of each member.
pub fn make_content_addressed(
	source: &(impl ClosureSource + ?Sized),
	destination: &dyn Store,
	roots: &BTreeSet<StorePath>,
) -> Result<BTreeMap<StorePath, StorePath>, Error> {
	let closure = closure_infos(source, roots)?;
	let mut remappings = BTreeMap::new();
	for old in closure {
		let path = old.path;
		let old_hash = path.to_string()[..32].to_owned();
		let mut nar = Vec::new();
		source.write_nar(&path, &mut nar)?;
		let mut references = BTreeSet::new();
		let mut self_reference = false;
		let mut rewrites = BTreeMap::new();
		for reference in &old.references {
			if *reference == path {
				self_reference = true;
				continue;
			}
			let replacement = remappings
				.get(reference)
				.cloned()
				.unwrap_or_else(|| reference.clone());
			if replacement != *reference {
				rewrites.insert(reference.to_absolute_path(), replacement.to_absolute_path());
			}
			references.insert(replacement);
		}
		// `rewriteStrings`: each rewrite in turn, over the whole NAR.
		for (from, to) in &rewrites {
			nar = replace_all(&nar, from.as_bytes(), to.as_bytes());
		}
		let NixHash::Sha256(digest) =
			crate::ca::hash_modulo_bytes(&nar, HashAlgo::Sha256, old_hash.as_bytes())
		else {
			unreachable!("SHA-256 was requested");
		};
		let hash = NixHash::Sha256(digest);
		let new_path = build_ca_path(
			path.name(),
			true,
			&hash,
			references.iter().map(StorePath::as_ref),
			self_reference,
		)
		.map_err(|e| Error::Other(e.to_string()))?
		.to_owned();
		log(&format!(
			"rewriting '{}' to '{}'",
			path.to_absolute_path(),
			new_path.to_absolute_path()
		));
		let new_hash = new_path.to_string()[..32].to_owned();
		let rewritten = crate::ca::rewrite_bytes(&nar, old_hash.as_bytes(), new_hash.as_bytes());
		let mut digester = nix_compat::nixhash::NixHashDigester::new(HashAlgo::Sha256);
		digester.update(&rewritten);
		let NixHash::Sha256(nar_hash) = digester.finalize() else {
			unreachable!()
		};
		let mut new_info = ValidPathInfo::new(new_path.clone(), nar_hash);
		new_info.nar_size = nar.len() as u64;
		new_info.ca = Some(CAHash::Nar(hash));
		new_info.references = references;
		if self_reference {
			new_info.references.insert(new_path.clone());
		}
		if !destination.is_valid_path(&new_path)? {
			destination.add_multiple_to_store(
				&[new_info],
				&mut |_, sink| Ok(sink.write_all(&rewritten)?),
				false,
				true,
			)?;
		}
		remappings.insert(path, new_path);
	}
	Ok(remappings)
}

fn replace_all(data: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
	if from.is_empty() {
		return data.to_vec();
	}
	let mut out = Vec::with_capacity(data.len());
	let mut rest = data;
	while let Some(at) = memfind(rest, from) {
		out.extend_from_slice(&rest[..at]);
		out.extend_from_slice(to);
		rest = &rest[at + from.len()..];
	}
	out.extend_from_slice(rest);
	out
}

fn memfind(haystack: &[u8], needle: &[u8]) -> Option<usize> {
	haystack.windows(needle.len()).position(|w| w == needle)
}
