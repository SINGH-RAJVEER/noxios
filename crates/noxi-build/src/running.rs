//! The builds that run on one store, of every process: one file for each in
//! `STATE_DIR/noxi/running`, which its process keeps locked while it builds.
//! A file whose lock is free belongs to a process that is gone, so nothing
//! depends on process numbers, which differ between PID namespaces.
//!
//! Builds are added while `running.lock` is held, and the holder looks at
//! the others before it decides, so two processes cannot both find that
//! nothing runs. The files are read only under that lock too.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use noxi_store::lock::{LockType, lock_file, open_lock_file};
use serde_json::{Value, json};

use crate::state_file::{self, noxi_dir};

/// A running build, as its process describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct Build {
	pub name: String,
	/// The memory it is expected to need, and what it uses now, in bytes.
	pub estimate: u64,
	pub used: u64,
	/// `NIX_BUILD_CORES` of its builder.
	pub cores: u32,
	/// The session its builder leads.
	pub session: i32,
}

/// The size of a description, padded with spaces, so that it is replaced
/// with one write.
const SIZE: usize = 1024;

impl Build {
	/// The memory it is still expected to take.
	pub fn outstanding(&self) -> u64 {
		self.estimate.saturating_sub(self.used)
	}

	fn text(&self) -> String {
		let text = json!({
			"name": self.name,
			"estimate": self.estimate,
			"used": self.used,
			"cores": self.cores,
			"session": self.session,
		});
		format!("{:<width$}\n", text.to_string(), width = SIZE - 1)
	}

	fn parse(text: &str) -> Option<Self> {
		let value: Value = serde_json::from_str(text).ok()?;
		let number = |key: &str| value.get(key)?.as_u64();
		Some(Self {
			name: value.get("name")?.as_str()?.to_owned(),
			estimate: number("estimate")?,
			used: number("used")?,
			cores: number("cores")?.try_into().ok()?,
			session: value.get("session")?.as_i64()?.try_into().ok()?,
		})
	}
}

/// The registration of a build of this process; dropping it ends it.
#[derive(Debug)]
pub struct Entry {
	path: PathBuf,
	file: Arc<File>,
}

impl Entry {
	pub fn path(&self) -> &Path {
		&self.path
	}

	/// The file to describe the build in with [`describe`].
	pub fn file(&self) -> Arc<File> {
		self.file.clone()
	}
}

impl Drop for Entry {
	fn drop(&mut self) {
		let _ = fs::remove_file(&self.path);
	}
}

pub fn describe(file: &File, build: &Build) {
	let _ = file.write_all_at(build.text().as_bytes(), 0);
}

fn directory(state_dir: &Path) -> PathBuf {
	noxi_dir(state_dir).join("running")
}

/// The running builds of a store, with `running.lock` held.
pub struct Registry {
	directory: PathBuf,
	_lock: File,
}

impl Registry {
	/// Lock the registry, waiting at most `wait`; with `create`, make it if
	/// there is none. `None` if there is none.
	pub fn lock(state_dir: &Path, create: bool, wait: Duration) -> Result<Option<Self>, String> {
		let directory = directory(state_dir);
		if create {
			state_file::create_dir(&noxi_dir(state_dir))
				.and_then(|()| state_file::create_dir(&directory))
				.map_err(|e| format!("cannot create '{}': {e}", directory.display()))?;
		}
		let path = noxi_dir(state_dir).join("running.lock");
		let Some(lock) = open_lock_file(&path, create).map_err(|e| e.to_string())? else {
			return Ok(None);
		};
		if !state_file::lock_within(&lock, &path, LockType::Write, wait)
			.map_err(|e| e.to_string())?
		{
			return Err(format!("another process holds '{}'", path.display()));
		}
		Ok(Some(Self {
			directory,
			_lock: lock,
		}))
	}

	/// The running builds, except those with the entries `own`. Files left
	/// by processes that are gone are removed.
	pub fn others(&self, own: &BTreeSet<PathBuf>) -> Result<Vec<Build>, String> {
		let failed = |e: std::io::Error| format!("cannot read '{}': {e}", self.directory.display());
		let mut builds = Vec::new();
		for file in fs::read_dir(&self.directory).map_err(failed)? {
			let path = file.map_err(failed)?.path();
			if own.contains(&path) {
				continue;
			}
			let Some(file) = open_lock_file(&path, false).map_err(|e| e.to_string())? else {
				continue;
			};
			if lock_file(&file, LockType::Write, false).map_err(|e| e.to_string())? {
				let _ = fs::remove_file(&path);
				continue;
			}
			let mut text = vec![0; SIZE];
			let read = file.read_at(&mut text, 0).unwrap_or(0);
			let build = std::str::from_utf8(&text[..read])
				.ok()
				.and_then(Build::parse);
			// It runs, whatever its file says.
			builds.push(build.unwrap_or_else(|| Build {
				name: String::new(),
				estimate: crate::adaptive::UNMEASURED,
				used: 0,
				cores: 1,
				session: 0,
			}));
		}
		Ok(builds)
	}

	/// Add a build of this process.
	pub fn add(&self, build: &Build) -> Result<Entry, String> {
		static NEXT: AtomicU64 = AtomicU64::new(0);
		loop {
			let number = NEXT.fetch_add(1, Ordering::Relaxed);
			let path = self
				.directory
				.join(format!("{}-{number}", std::process::id()));
			if path.exists() {
				continue;
			}
			let file = open_lock_file(&path, true)
				.map_err(|e| e.to_string())?
				.ok_or_else(|| format!("cannot open '{}'", path.display()))?;
			lock_file(&file, LockType::Write, false).map_err(|e| e.to_string())?;
			describe(&file, build);
			return Ok(Entry {
				path,
				file: Arc::new(file),
			});
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn builds_are_listed_while_their_process_holds_them() {
		let dir = tempfile::tempdir().unwrap();
		let lock = || Registry::lock(dir.path(), true, Duration::from_secs(5)).unwrap();
		assert!(
			Registry::lock(dir.path(), false, Duration::ZERO)
				.unwrap()
				.is_none()
		);
		let build = Build {
			name: "x".into(),
			estimate: 100,
			used: 0,
			cores: 4,
			session: 7,
		};
		let registry = lock().unwrap();
		let entry = registry.add(&build).unwrap();
		assert_eq!(
			registry.others(&BTreeSet::new()).unwrap(),
			std::slice::from_ref(&build)
		);
		let own = BTreeSet::from([entry.path().to_owned()]);
		assert_eq!(registry.others(&own).unwrap(), []);
		let grown = Build { used: 60, ..build };
		describe(&entry.file, &grown);
		let others = registry.others(&BTreeSet::new()).unwrap();
		assert_eq!(others[0].outstanding(), 40);
		// Only one process at a time decides.
		assert!(Registry::lock(dir.path(), true, Duration::ZERO).is_err());
		// The file of a process that was killed stays, without a lock.
		let path = entry.path().to_owned();
		let left = path.with_extension("left");
		fs::copy(&path, &left).unwrap();
		drop(entry);
		assert_eq!(registry.others(&BTreeSet::new()).unwrap(), []);
		assert!(!path.exists() && !left.exists());
	}
}
