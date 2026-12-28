//! What a check build makes of outputs whose path depends on their contents.
//!
//! Such an output gets another path when its contents differ. A check of one,
//! here as in CppNix, then finds no output to compare it with and succeeds.
//! `noxi build-diff` watches the check to learn what was built. Without a
//! [`Watch`], builds do nothing here.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use nix_compat::nixbase32;
use nix_compat::store_path::StorePath;
use noxi_store::delete_path;

use crate::error::Result;
use crate::local::move_path;

/// What the second build made of an output.
pub enum Second {
	/// An output with the same path, which its contents determine.
	Same,
	/// Another one, which is here now. References to the outputs of this
	/// derivation are to those of the first build.
	Kept(PathBuf),
	/// Another one, which could not be kept.
	Lost(String),
}

type Seen = BTreeMap<StorePath, Second>;

static SEEN: Mutex<Option<Seen>> = Mutex::new(None);

fn seen() -> MutexGuard<'static, Option<Seen>> {
	SEEN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// While this lives, check builds in this process keep content-addressed
/// outputs that differ, each beside the known one with `.check` added.
pub struct Watch(());

impl Watch {
	pub fn start() -> Self {
		*seen() = Some(Seen::new());
		Self(())
	}

	/// What was made in place of the known output `path`, if this process
	/// built it.
	pub fn take(&self, path: &StorePath) -> Option<Second> {
		seen().as_mut()?.remove(path)
	}
}

impl Drop for Watch {
	fn drop(&mut self) {
		*seen() = None;
	}
}

/// Tell a [`Watch`] that a check built the output at `actual` with the path
/// `path`, where the first build had the one at `real` with the path `known`.
/// `siblings` has the paths the outputs had during this build, and their known
/// ones.
pub(crate) fn built<'a>(
	known: &StorePath,
	real: &Path,
	path: &StorePath,
	actual: &Path,
	siblings: impl Iterator<Item = (&'a StorePath, &'a StorePath)>,
) {
	let mut seen = seen();
	let Some(seen) = &mut *seen else {
		return;
	};
	let second = if path == known {
		Second::Same
	} else {
		let hash = |path: &StorePath| nixbase32::encode(path.digest()).into_bytes();
		let rewrites = siblings
			.filter(|(built, known)| built != known)
			.map(|(built, known)| (hash(built), hash(known)))
			.chain([(hash(path), hash(known))])
			.collect();
		let mut kept = real.as_os_str().to_owned();
		kept.push(".check");
		let kept = PathBuf::from(kept);
		let keep = || -> Result<()> {
			delete_path(&kept)?;
			move_path(actual, &kept)?;
			noxi_store::ca::rewrite_path(&kept, &rewrites)?;
			Ok(())
		};
		match keep() {
			Ok(()) => Second::Kept(kept),
			Err(error) => Second::Lost(error.to_string()),
		}
	};
	seen.insert(known.clone(), second);
}
