use std::fs::{self, File, OpenOptions};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result};

use crate::Config;

pub(crate) fn load(path: &Path) -> Result<Config> {
	parse(path, crate::files::read(path)?.as_deref())
}

/// What `raw`, the text of `path`, sets. No file is a fresh install.
fn parse(path: &Path, raw: Option<&[u8]>) -> Result<Config> {
	let Some(raw) = raw else {
		return Ok(Config::default());
	};
	serde_json::from_slice(raw).with_context(|| format!("parsing {}", path.display()))
}

pub(crate) fn save(path: &Path, config: &Config) -> Result<()> {
	let path = write_path(path)?;
	let _lock = lock(&path)?;
	let raw = crate::files::read(&path)?;
	let mut saved = config.clone();
	// A save from a stale instance never changes or drops what is on disk.
	saved.legacy_telemetry = parse(&path, raw.as_deref())?.legacy_telemetry;
	write(&path, raw.as_deref(), &saved)
}

fn lock(path: &Path) -> Result<File> {
	let parent = path.parent().context("settings path has no parent")?;
	fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
	// Lock a stable sibling, not the settings inode replaced by each save.
	// Keep the lock file after closing it so waiting writers always use the same inode.
	let lock_path = path.with_extension("lock");
	let mut options = OpenOptions::new();
	options.read(true).write(true).create(true).truncate(false);
	#[cfg(unix)]
	options.mode(0o600);
	let file = options
		.open(&lock_path)
		.with_context(|| format!("opening {}", lock_path.display()))?;
	file.lock()
		.with_context(|| format!("locking {}", lock_path.display()))?;
	Ok(file)
}

fn write_path(path: &Path) -> Result<std::path::PathBuf> {
	// Preserve the link and use the same lock as writers addressing its target directly.
	Ok(
		if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_symlink()) {
			fs::canonicalize(path).with_context(|| format!("resolving {}", path.display()))?
		} else {
			path.to_owned()
		},
	)
}

fn write(path: &Path, before: Option<&[u8]>, config: &Config) -> Result<()> {
	crate::files::write_private(path, before, serde_json::to_vec_pretty(config)?)
}

#[cfg(test)]
mod tests {
	use std::sync::{Arc, Barrier};

	use super::*;

	#[test]
	fn an_earlier_usage_data_entry_outlives_a_stale_save() {
		let directory = tempfile::tempdir().expect("test directory");
		let path = directory.path().join("settings.json");
		save(&path, &Config::default()).expect("fresh save");
		assert!(load(&path).expect("load").legacy_telemetry.is_none());
		fs::write(
			&path,
			r#"{"channel":"stable","target":"nixos-system","telemetry":{"enabled":false,"revision":2}}"#,
		)
		.expect("legacy settings");
		save(&path, &Config::default()).expect("stale save");
		assert_eq!(
			load(&path).expect("load").legacy_telemetry,
			Some(serde_json::json!({"enabled": false, "revision": 2}))
		);
	}

	#[test]
	fn invalid_settings_are_never_replaced_by_a_save() {
		let directory = tempfile::tempdir().expect("test directory");
		let path = directory.path().join("settings.json");
		fs::write(&path, "{broken").expect("invalid settings");
		assert!(load(&path).is_err());
		assert!(save(&path, &Config::default()).is_err());
		assert_eq!(
			fs::read_to_string(&path).expect("unchanged settings"),
			"{broken"
		);
	}

	#[test]
	fn concurrent_saves_keep_json_complete() {
		let directory = tempfile::tempdir().expect("test directory");
		let path = directory.path().join("settings.json");
		save(&path, &Config::default()).expect("initial settings");
		let barrier = Arc::new(Barrier::new(5));
		std::thread::scope(|scope| {
			for _ in 0..4 {
				let path = &path;
				let barrier = Arc::clone(&barrier);
				scope.spawn(move || {
					barrier.wait();
					for _ in 0..12 {
						save(path, &Config::default()).expect("concurrent save");
					}
				});
			}
			barrier.wait();
			for _ in 0..48 {
				load(&path).expect("readers always see complete JSON");
			}
		});
	}

	#[cfg(unix)]
	#[test]
	fn saving_through_a_symlink_preserves_the_link_and_uses_private_permissions() {
		use std::os::unix::fs::{PermissionsExt, symlink};

		let directory = tempfile::tempdir().expect("test directory");
		let destination = directory.path().join("actual.json");
		save(&destination, &Config::default()).expect("initial settings");
		let path = directory.path().join("settings.json");
		symlink(&destination, &path).expect("settings link");
		save(&path, &Config::default()).expect("save through link");
		assert!(
			fs::symlink_metadata(&path)
				.expect("link metadata")
				.is_symlink()
		);
		assert_eq!(
			fs::metadata(&destination)
				.expect("metadata")
				.permissions()
				.mode()
				& 0o777,
			0o600
		);
	}
}
