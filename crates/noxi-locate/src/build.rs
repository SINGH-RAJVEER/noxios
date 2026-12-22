//! Making a database from the file listings of binary caches.
//!
//! Starting from the outputs of the packages given, every store path of their
//! closures is looked up: its narinfo for the references, its `.ls` for the
//! files. Listings carry no signature, so the index is as trustworthy as the
//! caches it was read from. It only says where to look; nothing is installed
//! from it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_bytes::ByteBuf;

use crate::database::Writer;
use crate::files::FileTree;
use crate::package::{PathOrigin, StorePath};
use crate::{DATABASE, Error, IndexInfo};

/// Requests are retried this often before the build fails.
const ATTEMPTS: u32 = 4;
/// Larger than any listing Hydra publishes.
const MAX_BODY: u64 = 1 << 29;

/// One output of one package.
#[derive(Debug, Clone)]
pub struct Package {
	pub attribute: String,
	pub output: String,
	pub store_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildReport {
	pub indexed: u64,
	pub unlisted: u64,
}

enum Cache {
	Directory(PathBuf),
	Http(String, ureq::Agent),
}

impl Cache {
	fn open(uri: &str) -> Result<Self, Error> {
		if let Some(path) = uri.strip_prefix("file://") {
			return Ok(Self::Directory(path.into()));
		}
		if uri.starts_with("https://") || uri.starts_with("http://") {
			let agent = ureq::Agent::config_builder()
				.timeout_global(Some(Duration::from_secs(120)))
				.build()
				.new_agent();
			return Ok(Self::Http(uri.trim_end_matches('/').to_owned(), agent));
		}
		Err(Error::Cache(format!(
			"cache '{uri}' is not an http, https or file URL"
		)))
	}

	/// The file `name`, decoded; `None` if the cache does not have it.
	fn get(&self, name: &str) -> Result<Option<Vec<u8>>, Error> {
		match self {
			Self::Directory(directory) => match std::fs::read(directory.join(name)) {
				Ok(bytes) => Ok(Some(bytes)),
				Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
				Err(error) => Err(Error::io(format!("reading {name}"), error)),
			},
			Self::Http(base, agent) => {
				let url = format!("{base}/{name}");
				let mut attempt = 0;
				loop {
					attempt += 1;
					match fetch(agent, &url) {
						Ok(body) => return Ok(body),
						Err(error) if attempt >= ATTEMPTS => return Err(error),
						Err(_) => std::thread::sleep(Duration::from_millis(250 << attempt)),
					}
				}
			}
		}
	}
}

fn fetch(agent: &ureq::Agent, url: &str) -> Result<Option<Vec<u8>>, Error> {
	let failed = |error: &dyn std::fmt::Display| Error::Cache(format!("{url}: {error}"));
	let response = match agent.get(url).call() {
		Ok(response) => response,
		// Caches on object storage answer 403 for a missing file.
		Err(ureq::Error::StatusCode(403 | 404 | 410)) => return Ok(None),
		Err(error) => return Err(failed(&error)),
	};
	let encoding = response
		.headers()
		.get("content-encoding")
		.and_then(|value| value.to_str().ok())
		.map(str::to_owned);
	let body = BufReader::new(response.into_body().into_reader());
	let reader = noxi_store::binary_cache::decompress(
		encoding.as_deref().filter(|name| *name != "identity"),
		Box::new(body),
	)
	.map_err(|error| failed(&error))?;
	let mut bytes = Vec::new();
	reader
		.take(MAX_BODY)
		.read_to_end(&mut bytes)
		.map_err(|error| failed(&error))?;
	Ok(Some(bytes))
}

/// The narinfo fields an index needs.
struct Info {
	references: Vec<String>,
}

fn references(narinfo: &[u8]) -> Info {
	let references = String::from_utf8_lossy(narinfo)
		.lines()
		.find_map(|line| line.strip_prefix("References:"))
		.map(|names| names.split_whitespace().map(str::to_owned).collect())
		.unwrap_or_default();
	Info { references }
}

fn tree(node: &serde_json::Value) -> Option<FileTree> {
	match node.get("type")?.as_str()? {
		"regular" => Some(FileTree::regular(
			node.get("size")?.as_u64()?,
			node.get("executable")
				.and_then(serde_json::Value::as_bool)
				.unwrap_or(false),
		)),
		"symlink" => Some(FileTree::symlink(ByteBuf::from(
			node.get("target")?.as_str()?.as_bytes(),
		))),
		"directory" => {
			let mut entries = HashMap::new();
			for (name, child) in node.get("entries")?.as_object()? {
				entries.insert(ByteBuf::from(name.as_bytes()), tree(child)?);
			}
			Some(FileTree::directory(entries))
		}
		_ => None,
	}
}

struct Looked {
	path: StorePath,
	files: Option<FileTree>,
	references: Vec<StorePath>,
}

/// The `HASH` of `/nix/store/HASH-name`.
fn hash_of(path: &str) -> Option<&str> {
	let name = path.rsplit('/').next()?;
	let (hash, _) = name.split_once('-')?;
	(hash.len() == 32).then_some(hash)
}

fn look(caches: &[Cache], path: StorePath) -> Result<Looked, Error> {
	let hash = path.hash().into_owned();
	let directory = path.store_dir().into_owned();
	for cache in caches {
		let Some(narinfo) = cache.get(&format!("{hash}.narinfo"))? else {
			continue;
		};
		let origin = PathOrigin {
			toplevel: false,
			..path.origin().into_owned()
		};
		let references = references(&narinfo)
			.references
			.iter()
			.filter_map(|name| StorePath::parse(origin.clone(), &format!("{directory}/{name}")))
			.collect();
		let files = match cache.get(&format!("{hash}.ls"))? {
			Some(listing) => {
				let listing: serde_json::Value = serde_json::from_slice(&listing)
					.map_err(|error| Error::Cache(format!("listing of {hash}: {error}")))?;
				Some(
					listing
						.get("root")
						.and_then(tree)
						.ok_or_else(|| Error::Cache(format!("listing of {hash} is malformed")))?,
				)
			}
			None => None,
		};
		return Ok(Looked {
			path,
			files,
			references,
		});
	}
	Ok(Looked {
		path,
		files: None,
		references: Vec::new(),
	})
}

/// Keeps one origin per store path: a package's own output over a dependency,
/// then the shortest attribute.
fn prefer(known: &mut BTreeMap<String, StorePath>, path: StorePath) {
	let rank = |path: &StorePath| {
		let origin = path.origin();
		(!origin.toplevel, origin.attr.len(), origin.attr.clone())
	};
	match known.entry(path.hash().into_owned()) {
		std::collections::btree_map::Entry::Vacant(entry) => {
			entry.insert(path);
		}
		std::collections::btree_map::Entry::Occupied(mut entry) => {
			if rank(&path) < rank(entry.get()) {
				entry.insert(path);
			}
		}
	}
}

/// Writes the database and its description into `directory`, replacing an
/// older one only once the new one is complete.
pub fn build(
	directory: &Path,
	mut info: IndexInfo,
	packages: &[Package],
	jobs: usize,
	progress: &mut dyn FnMut(u64),
) -> Result<BuildReport, Error> {
	let caches = info
		.caches
		.iter()
		.map(|uri| Cache::open(uri))
		.collect::<Result<Vec<_>, _>>()?;
	let mut pending = BTreeMap::new();
	for package in packages {
		if hash_of(&package.store_path).is_none() {
			continue;
		}
		let origin = PathOrigin {
			attr: package.attribute.clone(),
			output: package.output.clone(),
			toplevel: true,
			system: Some(info.system.clone()),
		};
		if let Some(path) = StorePath::parse(origin, &package.store_path) {
			prefer(&mut pending, path);
		}
	}
	std::fs::create_dir_all(directory)
		.map_err(|error| Error::io(format!("creating {}", directory.display()), error))?;
	let partial = directory.join(format!("{DATABASE}.partial-{}", std::process::id()));
	let failed = |error: std::io::Error| Error::io(format!("writing {}", partial.display()), error);
	let mut writer = Writer::create(&partial, 19).map_err(failed)?;
	let mut report = BuildReport {
		indexed: 0,
		unlisted: 0,
	};
	let mut seen: HashSet<String> = pending.keys().cloned().collect();
	// One level of the closure at a time, so what was asked for directly is
	// seen before the same path reached as a dependency.
	while !pending.is_empty() {
		let level: Vec<StorePath> = std::mem::take(&mut pending).into_values().collect();
		let next = AtomicUsize::new(0);
		let results = Mutex::new(Vec::with_capacity(level.len()));
		std::thread::scope(|scope| {
			for _ in 0..jobs.clamp(1, level.len()) {
				scope.spawn(|| {
					while let Some(path) = level.get(next.fetch_add(1, Ordering::Relaxed)) {
						let looked = look(&caches, path.clone());
						let stop = looked.is_err();
						results.lock().expect("no panic while held").push(looked);
						if stop {
							next.store(level.len(), Ordering::Relaxed);
						}
					}
				});
			}
		});
		let mut results = results
			.into_inner()
			.expect("no panic while held")
			.into_iter()
			.collect::<Result<Vec<_>, _>>()?;
		results.sort_by(|a, b| a.path.as_str().cmp(&b.path.as_str()));
		for looked in results {
			match looked.files {
				Some(files) => {
					writer.add(looked.path, files, b"").map_err(failed)?;
					report.indexed += 1;
				}
				None => report.unlisted += 1,
			}
			for reference in looked.references {
				if !seen.contains(reference.hash().as_ref()) {
					prefer(&mut pending, reference);
				}
			}
		}
		seen.extend(pending.keys().cloned());
		progress(report.indexed + report.unlisted);
	}
	writer.finish().map_err(failed)?;
	let database = directory.join(DATABASE);
	std::fs::rename(&partial, &database)
		.map_err(|error| Error::io(format!("writing {}", database.display()), error))?;
	info.indexed = report.indexed;
	info.unlisted = report.unlisted;
	info.write(directory)?;
	Ok(report)
}
