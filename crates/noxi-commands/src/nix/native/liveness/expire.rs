//! `noxi store expire` and `noxi store touch`: give up garbage collector
//! roots by age.
//!
//! The retention rules are those of
//! [angrr](https://github.com/linyinfeng/angrr) (MIT, see `PROVENANCE.md`):
//! an out-link nobody refreshed for a period goes, a profile keeps its recent
//! and its newest generations and the booted and running systems, and
//! `touch` refreshes the links of a project still in use.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use nix_compat::store_path::{StorePath, store_dir};
use noxi_store::liveness::{Root, RootKind};
use noxi_store::profiles;
use serde_json::json;

use super::{Arguments, View, resolved};
use crate::cli::Failure;
use crate::nix::command_store::print_json;

pub(in crate::nix::native) const EXPIRE_USAGE: &str =
	"Usage: noxi store expire --older-than AGE [--match REGEX] [--generations [--keep-latest N]] [--delete] [--json]

List the garbage collector roots that have not been refreshed for AGE, such as
14d, 12h or 2w: result links and the links of development shells that you own.
Nothing is removed without --delete, and no store path is deleted either way;
collect garbage afterwards to free the space.

  --older-than AGE  how long a root may go unrefreshed
  --match REGEX     only links whose path matches, such as '/\\.direnv/'
  --generations     also old generations of profiles; the current one, the
                    booted system and the running system are always kept
  --keep-latest N   keep the N newest of them besides the current one
  --delete          remove the listed links
  --json            print JSON";

pub(in crate::nix::native) const TOUCH_USAGE: &str = "Usage: noxi store touch [DIRECTORY]

Refresh every link into the store below DIRECTORY, the current directory by
default, so that `noxi store expire` counts its age from now.";

/// Where a user's own profiles and the registry keep roots that are not
/// temporary, below the home directory.
const KEPT_IN_HOME: [&str; 3] = [
	".local/state/nix/profiles",
	".local/state/home-manager/gcroots",
	".cache/nix",
];

/// How deep `touch` follows one link to reach the store.
const LINK_DEPTH: usize = 8;

fn age(text: &str) -> Option<Duration> {
	let unit = text.chars().last()?;
	let seconds = match unit {
		'm' => 60,
		'h' => 60 * 60,
		'd' => 24 * 60 * 60,
		'w' => 7 * 24 * 60 * 60,
		_ => return None,
	};
	let count: u64 = text[..text.len() - 1].parse().ok()?;
	Some(Duration::from_secs(count.checked_mul(seconds)?))
}

/// Seconds since the link itself was last written.
fn link_age(link: &Path) -> Option<u64> {
	let modified = fs::symlink_metadata(link).ok()?.mtime();
	u64::try_from(super::super::now() - modified)
		.ok()
		.or(Some(0))
}

/// A root that expired, and why it may be removed.
struct Expired<'a> {
	root: &'a Root,
	age: u64,
}

/// The store paths of the booted and the running system.
fn live_systems() -> BTreeSet<StorePath> {
	[
		std::env::var_os("NOXI_BOOTED_SYSTEM")
			.map_or_else(|| PathBuf::from("/run/booted-system"), PathBuf::from),
		std::env::var_os("NOXI_CURRENT_SYSTEM")
			.map_or_else(|| PathBuf::from("/run/current-system"), PathBuf::from),
	]
	.iter()
	.filter_map(|link| fs::read_link(link).ok())
	.filter_map(|target| {
		StorePath::from_absolute_path_full(&target)
			.ok()
			.map(|(path, _)| path)
	})
	.collect()
}

/// The roots whose age passed `limit` under the retention rules.
fn expired<'a>(
	view: &'a View,
	limit: u64,
	pattern: Option<&regex::bytes::Regex>,
	generations: bool,
	keep_latest: usize,
) -> Vec<Expired<'a>> {
	let home = profiles::home_dir();
	let systems = live_systems();
	// The newest non-current generations each profile keeps.
	let mut numbers: BTreeMap<&Path, Vec<u64>> = BTreeMap::new();
	for root in &view.roots {
		if let RootKind::Generation {
			profile,
			number,
			current: false,
		} = &root.kind
		{
			numbers.entry(profile).or_default().push(*number);
		}
	}
	for list in numbers.values_mut() {
		list.sort_unstable_by(|a, b| b.cmp(a));
		list.truncate(keep_latest);
	}
	let mut found = Vec::new();
	for root in &view.roots {
		let Some(link) = root.link() else { continue };
		if pattern.is_some_and(|pattern| !pattern.is_match(link.as_os_str().as_bytes())) {
			continue;
		}
		let temporary = match &root.kind {
			RootKind::Indirect { registered: true } => {
				!link.starts_with(&view.state_dir)
					&& !KEPT_IN_HOME
						.iter()
						.any(|directory| link.starts_with(home.join(directory)))
			}
			RootKind::Generation {
				profile,
				number,
				current: false,
			} => {
				generations
					&& !systems.contains(&root.path)
					&& !numbers
						.get(profile.as_path())
						.is_some_and(|kept| kept.contains(number))
			}
			_ => false,
		};
		// Whatever `store reclaim` would not delete without an extra flag, such
		// as a pinned generation or another user's link, stays here too.
		if !temporary || super::refusal(view, &[root], false, false).is_some() {
			continue;
		}
		if let Some(age) = link_age(link).filter(|age| *age > limit) {
			found.push(Expired { root, age });
		}
	}
	found
}

/// Removes one expired link, if it still is what was listed.
fn remove(expired: &Expired) -> Result<(), String> {
	let root = expired.root;
	let link = root.link().expect("only links expire");
	let shown = link.display();
	let _lock = match &root.kind {
		RootKind::Generation { profile, .. } => {
			let lock = profiles::lock_profile(profile).map_err(|error| error.to_string())?;
			if fs::read_link(profile).is_ok_and(|target| target.file_name() == link.file_name()) {
				return Err(format!("{shown} became the current generation; kept"));
			}
			Some(lock)
		}
		_ => None,
	};
	let target = fs::read_link(link).map_err(|error| format!("{shown}: {error}"))?;
	let same = StorePath::from_absolute_path_full(&target).is_ok_and(|(path, _)| path == root.path)
		|| resolved(link).starts_with(store_dir())
			&& resolved(link).ends_with(root.path.to_string());
	if !same {
		return Err(format!("{shown} points elsewhere now; kept"));
	}
	fs::remove_file(link).map_err(|error| format!("cannot remove {shown}: {error}"))
}

pub(in crate::nix::native) fn expire(args: Arguments) -> Result<ExitCode, Failure> {
	if !args.parsed.operands.is_empty() {
		return Err(Failure::Usage("'store expire' takes no operands".into()));
	}
	let value = |name: &str| args.own.get(name).and_then(|values| values.first());
	let limit = value("older-than")
		.ok_or_else(|| Failure::Usage("'store expire' needs --older-than".into()))?;
	let limit = age(limit)
		.ok_or_else(|| Failure::Usage(format!("'{limit}' is not an age such as 14d or 12h")))?;
	let pattern = value("match")
		.map(|pattern| regex::bytes::Regex::new(pattern))
		.transpose()
		.map_err(|error| Failure::Usage(format!("invalid pattern: {error}")))?;
	let keep_latest = match value("keep-latest") {
		None => 0,
		Some(_) if !args.has("generations") => {
			return Err(Failure::Usage("--keep-latest needs --generations".into()));
		}
		Some(count) => count
			.parse()
			.map_err(|_| Failure::Usage(format!("'{count}' is not a number")))?,
	};
	let view = View::open(&args)?;
	let found = expired(
		&view,
		limit.as_secs(),
		pattern.as_ref(),
		args.has("generations"),
		keep_latest,
	);
	let delete = args.has("delete");
	let failures: Vec<String> = if delete {
		found
			.iter()
			.filter_map(|expired| remove(expired).err())
			.collect()
	} else {
		Vec::new()
	};
	let days = |seconds: u64| seconds / (24 * 60 * 60);
	if args.has("json") {
		print_json(
			&args.parsed,
			&json!({
				"roots": found.iter().map(|expired| json!({
					"link": expired.root.source,
					"path": format!("{}/{}", store_dir(), expired.root.path),
					"ageSeconds": expired.age,
				})).collect::<Vec<_>>(),
				"deleted": delete,
				"failures": failures,
			}),
		)?;
	} else {
		for expired in &found {
			println!(
				"{:>5}d  {} -> {}/{}",
				days(expired.age),
				expired.root.source,
				store_dir(),
				expired.root.path
			);
		}
		let count = super::super::plural(found.len() - failures.len(), "root", "roots");
		if delete {
			eprintln!("Removed {count}. No store path was deleted; collect garbage to free space.");
		} else {
			eprintln!("{count} expired; nothing was removed. Add --delete to remove them.");
		}
	}
	for failure in &failures {
		eprintln!("warning: {failure}");
	}
	Ok(if failures.is_empty() {
		ExitCode::SUCCESS
	} else {
		ExitCode::FAILURE
	})
}

/// Whether `link` leads into the store, directly or through other links.
fn into_store(link: &Path) -> bool {
	let mut link = link.to_owned();
	for _ in 0..LINK_DEPTH {
		let Ok(target) = fs::read_link(&link) else {
			return false;
		};
		if target.starts_with(store_dir()) {
			return true;
		}
		link = link.parent().unwrap_or(Path::new("/")).join(target);
	}
	false
}

/// Sets the modification time of the link itself to now.
fn refresh(link: &Path) -> std::io::Result<()> {
	let path = std::ffi::CString::new(link.as_os_str().as_bytes())?;
	let times = [
		libc::timespec {
			tv_sec: 0,
			tv_nsec: libc::UTIME_OMIT,
		},
		libc::timespec {
			tv_sec: 0,
			tv_nsec: libc::UTIME_NOW,
		},
	];
	// SAFETY: the path is a C string and `times` has the two entries read.
	let result = unsafe {
		libc::utimensat(
			libc::AT_FDCWD,
			path.as_ptr(),
			times.as_ptr(),
			libc::AT_SYMLINK_NOFOLLOW,
		)
	};
	if result == 0 {
		Ok(())
	} else {
		Err(std::io::Error::last_os_error())
	}
}

pub(in crate::nix::native) fn touch(args: Arguments) -> Result<ExitCode, Failure> {
	let directory = match args.parsed.operands.as_slice() {
		[] => ".",
		[directory] => directory,
		_ => return Err(Failure::Usage("'store touch' takes one directory".into())),
	};
	let mut pending = vec![PathBuf::from(directory)];
	let mut touched = 0;
	while let Some(path) = pending.pop() {
		let entries = fs::read_dir(&path)
			.map_err(|error| Failure::Error(format!("{}: {error}", path.display())))?;
		for entry in entries {
			let entry = entry?;
			let path = entry.path();
			let kind = entry.file_type()?;
			// Links are never followed into, so a walk stays below the start.
			if kind.is_dir() && entry.file_name() != ".git" {
				pending.push(path);
			} else if kind.is_symlink() && into_store(&path) {
				refresh(&path)?;
				println!("{}", path.display());
				touched += 1;
			}
		}
	}
	eprintln!(
		"Refreshed {}.",
		super::super::plural(touched, "link", "links")
	);
	Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn ages_need_a_unit() {
		assert_eq!(age("14d"), Some(Duration::from_secs(14 * 86400)));
		assert_eq!(age("2w"), age("14d"));
		for wrong in ["14", "d", "-1d", "1y", ""] {
			assert_eq!(age(wrong), None, "{wrong}");
		}
	}
}
