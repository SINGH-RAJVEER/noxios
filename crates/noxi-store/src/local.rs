//! The local store, following CppNix's `LocalStore`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, BufRead, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use nix_compat::derivation::outputs::OutputsError;
use nix_compat::derivation::{DerivationError, DrvHashModulo, UnverifiedDerivation, lookup_fn};
use nix_compat::log::VerbosityLevel;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::nixbase32;
use nix_compat::nixhash::{CAHash, HashAlgo, NixHash, NixHashDigester};
use nix_compat::store_path::{StorePath, StorePathRef, store_dir};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::canonicalise::canonicalise_path_metadata;
use crate::config::LocalStoreConfig;
use crate::db::{self, DbSettings, OpenMode, SCHEMA_VERSION};
use crate::error::{Error, IoContext, Result};
use crate::keys::SecretKey;
use crate::lock::{LockType, PathLocks, lock_file, open_lock_file};
use crate::nar::{self, HashingReader};
use crate::path_info::ValidPathInfo;

/// Restores a path [`LocalStore::verify_store`] found damaged or missing,
/// `Store::repairPath`.
pub type RepairPath<'a> = dyn FnMut(&StorePath) -> Result<()> + 'a;

/// Gives a NAR to the function it is called with, opening it then.
pub type WithSource<'a> =
	dyn FnMut(&mut dyn FnMut(&mut (dyn BufRead + Send)) -> Result<()>) -> Result<()> + 'a;

/// How file system data is serialised or hashed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileIngestionMethod {
	/// A single regular file's contents.
	Flat,
	/// A NAR serialisation.
	NixArchive,
	/// The contents of a text file, which may reference other store paths
	/// (`text:` content addresses). Only valid as a hash method.
	Text,
	/// Git's object hash of a file, symlink or directory tree. Only valid as
	/// a hash method.
	Git,
}

impl FileIngestionMethod {
	/// The content address of this method with the hash `hash`,
	/// `ContentAddressWithReferences::fromParts`.
	pub fn content_address(self, hash: NixHash) -> Result<CAHash> {
		Ok(match (self, hash) {
			(Self::Flat, hash) => CAHash::Flat(hash),
			(Self::NixArchive, hash) => CAHash::Nar(hash),
			(Self::Text, NixHash::Sha256(digest)) => CAHash::Text(digest),
			(Self::Text, hash) => {
				return Err(Error::Other(format!(
					"text hashing requires SHA-256, not {}",
					hash.algo()
				)));
			}
			(Self::Git, hash @ (NixHash::Sha1(_) | NixHash::Sha256(_))) => CAHash::Git(hash),
			(Self::Git, hash) => {
				return Err(Error::Other(format!(
					"Git file ingestion must use SHA-1 or SHA-256 hash, but instead using: {}",
					hash.algo()
				)));
			}
		})
	}
}

/// CppNix's `UnkeyedRealisation`: the path a derivation output was realised
/// to, with signatures in `name:base64` form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Realisation {
	pub out_path: StorePath,
	pub signatures: BTreeSet<String>,
}

pub struct LocalStore {
	pub(crate) overlay: Option<Box<crate::local_overlay::Overlay>>,
	config: LocalStoreConfig,
	db: Mutex<Connection>,
	/// Held in shared mode while the store is open, so that no schema
	/// upgrade happens underneath.
	_global_lock: Option<File>,
	temp_roots: Mutex<Option<Arc<TempRootsFile>>>,
	gc_lock: Mutex<Option<File>>,
	roots_socket: Mutex<Option<UnixStream>>,
	public_keys: Vec<VerifyingKey>,
	/// `locksHeld`: paths a parent process has locked for this one.
	locks_held: Mutex<BTreeSet<StorePath>>,
	/// `min-free` collections: when free space was last checked and how
	/// much there was after the last collection.
	pub(crate) auto_gc: Mutex<crate::auto_gc::AutoGcState>,
	/// Held while a `min-free` collection runs.
	pub(crate) auto_gc_running: Mutex<()>,
}

/// Each store's open `temproots/<pid>` file, by path.
static TEMP_ROOTS_FILES: Mutex<BTreeMap<PathBuf, Weak<TempRootsFile>>> =
	Mutex::new(BTreeMap::new());

/// A `temproots/<pid>` file, locked while open. It is closed and removed
/// when the last store handle using it is dropped, as CppNix's
/// `~LocalStore` does.
struct TempRootsFile {
	path: PathBuf,
	file: Mutex<File>,
}

impl TempRootsFile {
	/// Whether `path` still names this file.
	fn is_at(&self, path: &Path) -> bool {
		let file = self.file.lock().unwrap_or_else(|e| e.into_inner());
		match (fs::metadata(path), file.metadata()) {
			(Ok(named), Ok(open)) => (named.dev(), named.ino()) == (open.dev(), open.ino()),
			_ => false,
		}
	}
}

impl Drop for TempRootsFile {
	fn drop(&mut self) {
		// Holding the map keeps another handle from creating the file
		// again between the check and the removal.
		let mut files = TEMP_ROOTS_FILES.lock().unwrap_or_else(|e| e.into_inner());
		if self.is_at(&self.path) {
			let _ = fs::remove_file(&self.path);
			files.remove(&self.path);
		}
	}
}

impl std::fmt::Debug for LocalStore {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("LocalStore")
			.field("config", &self.config)
			.finish_non_exhaustive()
	}
}

fn create_dirs(path: &Path) -> Result<()> {
	fs::create_dir_all(path).context(|| format!("creating directory '{}'", path.display()))
}

fn now() -> i64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map(|d| d.as_secs() as i64)
		.unwrap_or(0)
}

fn print(path: &StorePath) -> String {
	path.to_absolute_path()
}

fn parse_store_path(s: &str) -> Result<StorePath> {
	StorePath::from_absolute_path(s.as_bytes())
		.map_err(|e| Error::Other(format!("invalid store path '{s}': {e}")))
}

impl LocalStore {
	/// Open the store, creating it if it does not exist and upgrading its
	/// schema if needed.
	pub fn open(config: LocalStoreConfig) -> Result<Self> {
		Self::open_with_overlay(config, None)
	}

	pub(crate) fn open_with_overlay(
		config: LocalStoreConfig,
		overlay: Option<Box<crate::local_overlay::Overlay>>,
	) -> Result<Self> {
		let db_dir = config.db_dir();
		let links_dir = config.real_store_dir.join(".links");
		let profiles_dir = config.state_dir.join("profiles");
		let gc_roots_dir = config.state_dir.join("gcroots");
		let temp_roots_dir = config.state_dir.join("temproots");

		create_dirs(&config.real_store_dir)?;
		if !config.read_only {
			make_store_writable(&config.real_store_dir)?;
		}
		create_dirs(&links_dir)?;
		create_dirs(&profiles_dir)?;
		create_dirs(&temp_roots_dir)?;
		create_dirs(&db_dir)?;
		create_dirs(&gc_roots_dir)?;
		for per_user in [profiles_dir.join("per-user"), gc_roots_dir.join("per-user")] {
			create_dirs(&per_user)?;
			if !config.read_only {
				let mode = fs::metadata(&per_user)?.permissions().mode() & 0o777;
				if mode != 0o755 {
					fs::set_permissions(&per_user, fs::Permissions::from_mode(0o755))
						.context(|| format!("changing permissions of '{}'", per_user.display()))?;
				}
			}
		}

		check_not_symlinked(&config.real_store_dir)?;
		reserve_space(&db_dir.join("reserved"), config.reserved_size);

		let global_lock = if config.read_only {
			None
		} else {
			let path = db_dir.join("big-lock");
			let file = open_lock_file(&path, true)
				.map_err(|e| match e.kind() {
					io::ErrorKind::PermissionDenied => Error::Other(format!(
						"\n\u{2026} This command may have been run as non-root in a single-user Nix installation,\nor the Nix daemon may have crashed.\n\nerror: {e}"
					)),
					_ => Error::Os(e),
				})?
				.expect("created lock file");
			if !lock_file(&file, LockType::Read, false)? {
				tracing::info!("waiting for the big Nix store lock...");
				lock_file(&file, LockType::Read, true)?;
			}
			Some(file)
		};

		let schema_path = db_dir.join("schema");
		let settings = DbSettings {
			use_wal: config.use_sqlite_wal,
			fsync_metadata: config.fsync_metadata,
		};
		let db_path = db_dir.join("db.sqlite");
		let mut current = read_schema(&schema_path)?;

		if config.read_only && current < SCHEMA_VERSION {
			return Err(Error::Other(if current == 0 {
				"database does not exist, and cannot be created in read-only mode".to_owned()
			} else {
				"database schema needs migrating, but this cannot be done in read-only mode"
					.to_owned()
			}));
		}
		if current > SCHEMA_VERSION {
			return Err(Error::Other(format!(
				"current Nix store schema is version {current}, but I only support {SCHEMA_VERSION}"
			)));
		}

		check_db_dir_access(&db_dir, config.read_only)?;
		// Many processes can open a new store at once, and all hold the big lock
		// in shared mode. One of them creates the database while the others wait
		// here, where no process stays longer than that takes.
		let creating = if current == 0 {
			let directory =
				File::open(&db_dir).context(|| format!("opening '{}'", db_dir.display()))?;
			lock_file(&directory, LockType::Write, true)
				.context(|| format!("locking '{}'", db_dir.display()))?;
			current = read_schema(&schema_path)?;
			Some(directory)
		} else {
			None
		};
		let acquire_write = |file: &File| -> Result<()> {
			if !lock_file(file, LockType::Write, false)? {
				tracing::info!("waiting for exclusive access to the Nix store...");
				lock_file(file, LockType::None, false)?;
				lock_file(file, LockType::Write, true)?;
			}
			Ok(())
		};

		let conn = if current == 0 {
			let conn = db::open(&db_path, OpenMode::Create, &settings)?;
			write_schema(&schema_path, SCHEMA_VERSION)?;
			conn
		} else if current < SCHEMA_VERSION {
			if current < 5 {
				return Err(Error::Other(
					"Your Nix store has a database in Berkeley DB format,\nwhich is no longer supported. To convert to the new format,\nplease upgrade Nix to version 0.12 first.".to_owned(),
				));
			}
			if current < 6 {
				return Err(Error::Other(
					"Your Nix store has a database in flat file format,\nwhich is no longer supported. To convert to the new format,\nplease upgrade Nix to version 1.11 first.".to_owned(),
				));
			}
			let lock = global_lock.as_ref().expect("writable store holds the lock");
			acquire_write(lock)?;
			current = read_schema(&schema_path)?;
			let conn = db::open(&db_path, OpenMode::NoCreate, &settings)?;
			if current < 8 {
				let tx = conn.unchecked_transaction()?;
				tx.execute_batch(
					"alter table ValidPaths add column ultimate integer; alter table ValidPaths add column sigs text;",
				)?;
				tx.commit()?;
			}
			if current < 9 {
				let tx = conn.unchecked_transaction()?;
				tx.execute_batch("drop table FailedPaths")?;
				tx.commit()?;
			}
			if current < 10 {
				let tx = conn.unchecked_transaction()?;
				tx.execute_batch("alter table ValidPaths add column ca text")?;
				tx.commit()?;
			}
			write_schema(&schema_path, SCHEMA_VERSION)?;
			lock_file(lock, LockType::Read, true)?;
			conn
		} else {
			let mode = if config.read_only {
				OpenMode::Immutable
			} else {
				OpenMode::NoCreate
			};
			db::open(&db_path, mode, &settings)?
		};
		drop(creating);

		if !config.read_only && db::upgrade_schema(&conn, true, config.ca_derivations)? {
			let lock = global_lock.as_ref().expect("writable store holds the lock");
			acquire_write(lock)?;
			db::upgrade_schema(&conn, false, config.ca_derivations)?;
			lock_file(lock, LockType::Read, true)?;
		}

		let public_keys = config
			.trusted_public_keys
			.iter()
			.filter_map(|key| VerifyingKey::parse(key).ok())
			// `getDefaultPublicKeys`: key files this user cannot read are
			// ignored, as they are in a multi-user installation.
			.chain(config.secret_key_files.iter().filter_map(|file| {
				let key = SecretKey::parse(&fs::read_to_string(file).ok()?).ok()?;
				VerifyingKey::parse(&key.to_public_text()).ok()
			}))
			.collect();

		Ok(Self {
			overlay,
			config,
			db: Mutex::new(conn),
			_global_lock: global_lock,
			temp_roots: Mutex::new(None),
			gc_lock: Mutex::new(None),
			roots_socket: Mutex::new(None),
			public_keys,
			locks_held: Mutex::default(),
			auto_gc: Mutex::default(),
			auto_gc_running: Mutex::new(()),
		})
	}

	/// Do not lock `path` when adding it: the process that started this one
	/// holds its lock, as a build hook's does.
	pub fn assume_locked(&self, path: &StorePath) {
		self.locks_held
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.insert(path.clone());
	}

	pub fn config(&self) -> &LocalStoreConfig {
		&self.config
	}

	pub fn human_uri(&self) -> &'static str {
		if self.overlay.is_some() {
			"local-overlay://"
		} else {
			self.config.human_uri()
		}
	}

	/// Where `path`'s contents live on disk.
	pub fn real_path(&self, path: &StorePath) -> PathBuf {
		self.config.real_store_dir.join(format!(
			"{}-{}",
			nixbase32::encode(path.digest()),
			path.name()
		))
	}

	pub(crate) fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
		self.db.lock().unwrap_or_else(|e| e.into_inner())
	}

	// Queries

	pub fn is_valid_path(&self, path: &StorePath) -> Result<bool> {
		if self.is_valid_path_local(path)? {
			crate::trace::looked(path);
			return Ok(true);
		}
		let Some(overlay) = &self.overlay else {
			return Ok(false);
		};
		let Some(info) = overlay.lower.query_path_info(path)? else {
			return Ok(false);
		};
		for reference in &info.references {
			if reference != path {
				self.is_valid_path(reference)?;
			}
		}
		self.register_valid_paths_local(&[info])?;
		Ok(true)
	}

	fn is_valid_path_local(&self, path: &StorePath) -> Result<bool> {
		Ok(query_id(&self.db(), path)?.is_some())
	}

	pub fn query_path_info(&self, path: &StorePath) -> Result<Option<ValidPathInfo>> {
		let info = query_path_info(&self.db(), path)?;
		if info.is_some() {
			crate::trace::looked(path);
		}
		match (&self.overlay, info) {
			(Some(overlay), None) => overlay.lower.query_path_info(path),
			(_, info) => Ok(info),
		}
	}

	pub fn query_all_valid_paths(&self) -> Result<BTreeSet<StorePath>> {
		let db = self.db();
		let mut stmt = db.prepare_cached("select path from ValidPaths")?;
		let paths = stmt
			.query_map([], |row| row.get::<_, String>(0))?
			.collect::<Result<Vec<_>, _>>()?;
		paths.iter().map(|p| parse_store_path(p)).collect()
	}

	pub fn query_valid_paths(&self, paths: &BTreeSet<StorePath>) -> Result<BTreeSet<StorePath>> {
		if self.overlay.is_some() {
			let mut valid = BTreeSet::new();
			for path in paths {
				if self.is_valid_path(path)? {
					valid.insert(path.clone());
				}
			}
			return Ok(valid);
		}
		let db = self.db();
		let mut valid = BTreeSet::new();
		for path in paths {
			if query_id(&db, path)?.is_some() {
				valid.insert(path.clone());
			}
		}
		Ok(valid)
	}

	pub fn query_referrers(&self, path: &StorePath) -> Result<BTreeSet<StorePath>> {
		let mut referrers = self.query_gc_referrers(path)?;
		if let Some(overlay) = &self.overlay {
			referrers.extend(overlay.lower.query_referrers(path)?);
		}
		Ok(referrers)
	}

	pub(crate) fn query_gc_referrers(&self, path: &StorePath) -> Result<BTreeSet<StorePath>> {
		query_referrers(&self.db(), path)
	}

	/// Valid derivations that list `path` as an output.
	pub fn query_valid_derivers(&self, path: &StorePath) -> Result<BTreeSet<StorePath>> {
		let mut derivers = self.query_local_derivers(path)?;
		if let Some(overlay) = &self.overlay {
			derivers.extend(overlay.lower.query_valid_derivers(path)?);
		}
		Ok(derivers)
	}

	fn query_local_derivers(&self, path: &StorePath) -> Result<BTreeSet<StorePath>> {
		let db = self.db();
		let mut stmt = db.prepare_cached(
			"select v.id, v.path from DerivationOutputs d join ValidPaths v on d.drv = v.id where d.path = ?",
		)?;
		let paths = stmt
			.query_map([print(path)], |row| row.get::<_, String>(1))?
			.collect::<Result<Vec<_>, _>>()?;
		paths.iter().map(|p| parse_store_path(p)).collect()
	}

	/// The valid paths by the deriver they are registered with.
	pub(crate) fn query_derived(&self) -> Result<BTreeMap<StorePath, Vec<StorePath>>> {
		let db = self.db();
		let mut stmt =
			db.prepare_cached("select deriver, path from ValidPaths where deriver is not null")?;
		let mut rows = stmt.query([])?;
		let mut derived: BTreeMap<_, Vec<_>> = BTreeMap::new();
		while let Some(row) = rows.next()? {
			let (deriver, path): (String, String) = (row.get(0)?, row.get(1)?);
			derived
				.entry(parse_store_path(&deriver)?)
				.or_default()
				.push(parse_store_path(&path)?);
		}
		Ok(derived)
	}

	/// The derivations whose realisations name `path`. They need not be valid.
	pub(crate) fn query_realising_derivers(&self, path: &StorePath) -> Result<Vec<StorePath>> {
		if !self.config.ca_derivations {
			return Ok(Vec::new());
		}
		let db = self.db();
		let mut stmt =
			db.prepare_cached("select distinct drvPath from BuildTraceV3 where outputPath = ?")?;
		let drvs = stmt
			.query_map([print(path)], |row| row.get::<_, String>(0))?
			.collect::<Result<Vec<_>, _>>()?;
		drvs.iter()
			.map(|drv| parse_store_path(&format!("{}/{drv}", store_dir())))
			.collect()
	}

	/// The outputs of a valid derivation by the database alone: the ones it was
	/// registered with and, with `ca-derivations`, the ones that were realised.
	pub(crate) fn query_recorded_outputs(&self, drv: &StorePath) -> Result<Vec<StorePath>> {
		let mut outputs = self.query_derivation_outputs(drv)?;
		if self.config.ca_derivations {
			let db = self.db();
			// The first is the one that counts.
			let mut stmt = db.prepare_cached(
				"select outputName, outputPath, min(id) from BuildTraceV3 where drvPath = ? group by outputName",
			)?;
			let realised = stmt
				.query_map([drv.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))?
				.collect::<Result<Vec<(String, String)>, _>>()?;
			for (name, path) in realised {
				outputs.insert(name, parse_store_path(&path)?);
			}
		}
		Ok(outputs.into_values().collect())
	}

	/// The outputs a valid derivation was registered with.
	pub fn query_derivation_outputs(&self, drv: &StorePath) -> Result<BTreeMap<String, StorePath>> {
		if let Some(overlay) = &self.overlay
			&& !self.is_valid_path_local(drv)?
		{
			return overlay.lower.query_derivation_outputs(drv);
		}
		let db = self.db();
		let id = query_id(&db, drv)?.ok_or_else(|| Error::InvalidPath(print(drv)))?;
		let mut stmt = db.prepare_cached("select id, path from DerivationOutputs where drv = ?")?;
		let rows = stmt
			.query_map([id], |row| {
				Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
			})?
			.collect::<Result<Vec<_>, _>>()?;
		rows.into_iter()
			.map(|(name, path)| Ok((name, parse_store_path(&path)?)))
			.collect()
	}

	/// The valid path whose digest is `hash_part`, in Nix base32.
	pub fn query_path_from_hash_part(&self, hash_part: &str) -> Result<Option<StorePath>> {
		if hash_part.len() != 32 {
			return Err(Error::Other("invalid hash part".to_owned()));
		}
		let prefix = format!("{}/{hash_part}", store_dir());
		let db = self.db();
		let found: Option<String> = db
			.prepare_cached("select path from ValidPaths where path >= ? limit 1")?
			.query_row([&prefix], |row| row.get(0))
			.optional()?;
		match found {
			Some(path) if path.starts_with(&prefix) => Ok(Some(parse_store_path(&path)?)),
			_ => match &self.overlay {
				Some(overlay) => overlay.lower.query_path_from_hash_part(hash_part),
				None => Ok(None),
			},
		}
	}

	// Registration

	pub fn register_valid_path(&self, info: &ValidPathInfo) -> Result<()> {
		self.register_valid_paths(std::slice::from_ref(info))
	}

	/// Register paths whose contents are already in place, in one
	/// transaction. Fails, registering nothing, if their references form a
	/// cycle.
	pub fn register_valid_paths(&self, infos: &[ValidPathInfo]) -> Result<()> {
		if let Some(overlay) = &self.overlay {
			// CppNix seeds the batch's own paths from the lower store.
			// Validity checks, including those made by --load-db, are
			// responsible for bringing in the rest of the lower closure.
			let mut lower_infos = Vec::new();
			for info in infos {
				if !self.is_valid_path_local(&info.path)?
					&& let Some(lower) = overlay.lower.query_path_info(&info.path)?
				{
					lower_infos.push(lower);
				}
			}
			if !lower_infos.is_empty() {
				self.register_valid_paths_local(&lower_infos)?;
			}
		}
		self.register_valid_paths_local(infos)
	}

	fn register_valid_paths_local(&self, infos: &[ValidPathInfo]) -> Result<()> {
		let mut db = self.db();
		// Take the writer reservation before reading. Upgrading a deferred
		// read transaction can fail with SQLITE_BUSY_SNAPSHOT, bypassing the
		// busy timeout when another client commits in between.
		let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
		for info in infos {
			if query_id(&tx, &info.path)?.is_some() {
				update_path_info(&tx, info)?;
			} else {
				self.add_valid_path(&tx, info)?;
			}
		}
		for info in infos {
			let referrer =
				query_id(&tx, &info.path)?.ok_or_else(|| Error::InvalidPath(print(&info.path)))?;
			for reference in &info.references {
				let reference_id = query_id(&tx, reference)?
					.ok_or_else(|| Error::InvalidPath(print(reference)))?;
				tx.prepare_cached(
					"insert or replace into Refs (referrer, reference) values (?, ?)",
				)?
				.execute(params![referrer, reference_id])?;
			}
		}

		let by_path: HashMap<&StorePath, &ValidPathInfo> =
			infos.iter().map(|i| (&i.path, i)).collect();
		if let Some((path, parent)) = find_cycle(&by_path) {
			return Err(Error::Other(format!(
				"cycle detected in the references of '{}' from '{}'",
				print(path),
				print(parent)
			)));
		}
		tx.commit()?;
		Ok(())
	}

	fn add_valid_path(&self, db: &Connection, info: &ValidPathInfo) -> Result<i64> {
		if info.ca.is_some() && !info.is_content_addressed() {
			return Err(Error::Other(format!(
				"cannot add path '{}' to the Nix store because it claims to be content-addressed but isn't",
				print(&info.path)
			)));
		}
		db.prepare_cached(
			"insert into ValidPaths (path, hash, registrationTime, deriver, narSize, ultimate, sigs, ca) values (?, ?, ?, ?, ?, ?, ?, ?)",
		)?
		.execute(params![
			print(&info.path),
			info.nar_hash_base16(),
			if info.registration_time == 0 { now() } else { info.registration_time },
			info.deriver.as_ref().map(print),
			(info.nar_size != 0).then_some(info.nar_size as i64),
			info.ultimate.then_some(1),
			(!info.sigs.is_empty()).then(|| info.sigs.iter().cloned().collect::<Vec<_>>().join(" ")),
			info.ca.as_ref().map(|ca| ca.to_string()),
		])?;
		let id = db.last_insert_rowid();

		if info.path.name().ends_with(".drv") {
			let outputs = self.check_derivation(&info.path)?;
			for (name, path) in outputs {
				db.prepare_cached(
					"insert or replace into DerivationOutputs (drv, id, path) values (?, ?, ?)",
				)?
				.execute(params![id, name, print(&path)])?;
			}
		}
		Ok(id)
	}

	/// The registered static output map, extended by known realisations when
	/// `ca-derivations` is enabled, as `queryPartialDerivationOutputMap` does.
	pub fn query_partial_derivation_output_map(
		&self,
		drv: &StorePath,
	) -> Result<BTreeMap<String, Option<StorePath>>> {
		let mut outputs: BTreeMap<_, _> = self
			.query_derivation_outputs(drv)?
			.into_iter()
			.map(|(name, path)| (name, Some(path)))
			.collect();
		if self.config.ca_derivations {
			let derivation = self.read_build_derivation(drv)?;
			for name in derivation.basic.outputs().names() {
				if let Some(realisation) = self.query_realisation(drv, &name.to_string())? {
					outputs.insert(name.to_string(), Some(realisation.out_path));
				} else {
					outputs.entry(name.to_string()).or_insert(None);
				}
			}
		}
		Ok(outputs)
	}

	/// Read the derivation at `drv_path` from disk, check that its output
	/// paths are the ones its inputs determine, and return the outputs with
	/// known paths.
	fn check_derivation(&self, drv_path: &StorePath) -> Result<Vec<(String, StorePath)>> {
		let build_drv = self.read_build_derivation(drv_path)?;
		if !build_drv.floating.is_empty() {
			// Floating outputs have no static paths to verify or cache.
			return Ok(Vec::new());
		}
		if !build_drv.experimental.is_empty() {
			let name = drv_path
				.name()
				.strip_suffix(".drv")
				.unwrap_or(drv_path.name());
			let mut outputs = Vec::new();
			for (output_name, output) in &build_drv.experimental {
				let Some((path, hash)) = &output.fixed else {
					return Ok(Vec::new());
				};
				let expected = output.method.fixed_path(name, hash)?;
				if &expected != path {
					return Err(Error::Other(format!(
						"derivation '{}' has an incorrect path for output '{output_name}'",
						print(drv_path)
					)));
				}
				outputs.push((output_name.clone(), path.clone()));
			}
			return Ok(outputs);
		}
		if !build_drv.dynamic.is_empty() {
			// Deferred until the derivations it depends on are built.
			return Ok(Vec::new());
		}
		let drv = build_drv.basic;
		let name = drv_path
			.name()
			.strip_suffix(".drv")
			.unwrap_or(drv_path.name());
		let memo = RefCell::new(HashMap::new());
		let lookup = lookup_fn(|path: &StorePathRef<'_>| {
			self.hash_modulo_of(&StorePath::from(path.clone()), &memo)
		});
		let outputs: Vec<(String, StorePath)> = drv
			.outputs()
			.iter()
			.map(|(name, path)| (name.to_string(), path.clone()))
			.collect();
		drv.verify(name, lookup).map_err(|e| {
			// `Derivation::type` rejects a derivation without outputs with
			// this message.
			let message = match e {
				DerivationError::InvalidOutputs(OutputsError::NoOutputs()) => {
					"must have at least one output".to_owned()
				}
				e => e.to_string(),
			};
			Error::Other(format!(
				"while checking derivation '{}': {message}",
				print(drv_path)
			))
		})?;
		Ok(outputs)
	}

	fn hash_modulo_of(
		&self,
		drv_path: &StorePath,
		memo: &RefCell<HashMap<StorePath, DrvHashModulo>>,
	) -> Option<DrvHashModulo> {
		if let Some(hash) = memo.borrow().get(drv_path) {
			return Some(hash.clone());
		}
		let build_drv = self.read_build_derivation(drv_path).ok()?;
		if let Some(hash) = build_drv.fixed_hash_derivation_modulo() {
			memo.borrow_mut().insert(drv_path.clone(), hash.clone());
			return Some(hash);
		}
		if !build_drv.floating.is_empty()
			|| !build_drv.experimental.is_empty()
			|| !build_drv.dynamic.is_empty()
		{
			return None;
		}
		let drv = build_drv.basic;
		let lookup = lookup_fn(|path: &StorePathRef<'_>| {
			self.hash_modulo_of(&StorePath::from(path.clone()), memo)
		});
		let hash = drv.hash_derivation_modulo(lookup).ok()?;
		memo.borrow_mut().insert(drv_path.clone(), hash.clone());
		Some(hash)
	}

	/// Parse a derivation file from the store, valid or not.
	pub fn read_build_derivation(
		&self,
		drv_path: &StorePath,
	) -> Result<crate::build_derivation::BuildDerivation> {
		let bytes = fs::read(self.real_path(drv_path))
			.context(|| format!("reading derivation '{}'", print(drv_path)))?;
		crate::build_derivation::BuildDerivation::from_aterm_bytes_with_features(
			&bytes,
			crate::build_derivation::OutputFeatures {
				ca_derivations: self.config.ca_derivations,
				impure_derivations: self.config.impure_derivations,
				dynamic_derivations: self.config.dynamic_derivations,
				git_hashing: self.config.git_hashing,
			},
		)
		.map_err(|e| match self.reference_parse_error(drv_path, &bytes) {
			// Malformed files fail with the reference's `FormatError`;
			// noxi's own feature and support checks keep their messages.
			Some((message, true)) => Error::Other(message),
			Some((message, false)) if bytes.starts_with(b"DrvWithVersion(") => {
				Error::Other(message)
			}
			_ => e,
		})
	}

	/// Parse an ordinary derivation. Build callers that accept floating CA
	/// outputs use `read_build_derivation` to retain their declarations.
	pub fn read_derivation(&self, drv_path: &StorePath) -> Result<UnverifiedDerivation> {
		let real = self.real_path(drv_path);
		let bytes =
			fs::read(&real).context(|| format!("reading derivation '{}'", print(drv_path)))?;
		UnverifiedDerivation::from_aterm_bytes(&bytes).map_err(|e| {
			match self.reference_parse_error(drv_path, &bytes) {
				Some((message, _)) => Error::Other(message),
				// The reference reads the file, but this ordinary
				// derivation form cannot hold it.
				None => Error::Other(format!(
					"derivation '{}' has floating content-addressed, impure or dynamic outputs, which this operation does not support yet ({})",
					print(drv_path),
					crate::build_derivation::parser_error_message(&e)
				)),
			}
		})
	}

	/// The error `readDerivation` raises for the derivation file `bytes`,
	/// with whether it is a `FormatError`, or `None` if the reference's
	/// parser accepts the file. Format errors are wrapped in `error parsing
	/// derivation '<path>': ` as `readDerivationCommon` does; other errors,
	/// such as a disabled experimental feature, are raised unchanged.
	fn reference_parse_error(&self, drv_path: &StorePath, bytes: &[u8]) -> Option<(String, bool)> {
		let name = drv_path
			.name()
			.strip_suffix(".drv")
			.unwrap_or(drv_path.name());
		let features = nix_compat::cppnix_json::derivation::Features {
			ca_derivations: self.config.ca_derivations,
			dynamic_derivations: self.config.dynamic_derivations,
			impure_derivations: self.config.impure_derivations,
			git_hashing: self.config.git_hashing,
		};
		let e = nix_compat::cppnix_json::derivation::Derivation::from_aterm(bytes, name, features)
			.err()?;
		Some(if e.is_format_error() {
			(
				format!("error parsing derivation '{}': {e}", print(drv_path)),
				true,
			)
		} else {
			(e.to_string(), false)
		})
	}

	/// Add signatures to a valid path.
	pub fn add_signatures(&self, path: &StorePath, sigs: &BTreeSet<String>) -> Result<()> {
		let mut db = self.db();
		let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
		let mut info =
			query_path_info(&tx, path)?.ok_or_else(|| Error::InvalidPath(print(path)))?;
		info.sigs.extend(sigs.iter().cloned());
		update_path_info(&tx, &info)?;
		tx.commit()?;
		Ok(())
	}

	// Realisations

	fn require_git_hashing(&self) -> Result<()> {
		if self.config.git_hashing {
			Ok(())
		} else {
			Err(Error::Other(
				"experimental Nix feature 'git-hashing' is disabled; add '--extra-experimental-features git-hashing' to enable it".to_owned(),
			))
		}
	}

	fn require_ca_derivations(&self) -> Result<()> {
		if self.config.ca_derivations {
			Ok(())
		} else {
			Err(Error::Other(
				"experimental Nix feature 'ca-derivations' is disabled; add '--extra-experimental-features ca-derivations' to enable it".to_owned(),
			))
		}
	}

	/// `LocalStore::registerDrvOutput`: record that output `output` of
	/// `drv_path` was realised to `realisation.out_path`. Signatures merge
	/// into an existing record for the same path; a record for another path
	/// is an error.
	pub fn register_drv_output(
		&self,
		drv_path: &StorePath,
		output: &str,
		realisation: &Realisation,
	) -> Result<()> {
		if let Some(overlay) = &self.overlay
			&& let Some(lower) = overlay.lower.query_realisation(drv_path, output)?
		{
			self.register_drv_output_local(drv_path, output, &lower)?;
		}
		self.register_drv_output_local(drv_path, output, realisation)
	}

	fn register_drv_output_local(
		&self,
		drv_path: &StorePath,
		output: &str,
		realisation: &Realisation,
	) -> Result<()> {
		self.require_ca_derivations()?;
		let mut db = self.db();
		let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
		match query_realisation(&tx, drv_path, output)? {
			Some(old) if old.out_path == realisation.out_path => {
				let mut sigs = old.signatures;
				sigs.extend(realisation.signatures.iter().cloned());
				tx.prepare_cached(
					"update BuildTraceV3 set signatures = ? where drvPath = ? and outputName = ?",
				)?
				.execute(params![
					sigs.into_iter().collect::<Vec<_>>().join(" "),
					drv_path.to_string(),
					output
				])?;
			}
			Some(old) => {
				return Err(Error::Other(format!(
					"Trying to register a realisation of '{drv_path}^{output}', but we already have another one locally.\nLocal:  {}\nRemote: {}",
					print(&old.out_path),
					print(&realisation.out_path)
				)));
			}
			None => {
				tx.prepare_cached(
					"insert into BuildTraceV3 (drvPath, outputName, outputPath, signatures) values (?, ?, ?, ?)",
				)?
				.execute(params![
					drv_path.to_string(),
					output,
					print(&realisation.out_path),
					realisation
						.signatures
						.iter()
						.cloned()
						.collect::<Vec<_>>()
						.join(" ")
				])?;
			}
		}
		tx.commit()?;
		Ok(())
	}

	/// `LocalStore::queryRealisation`. Without `ca-derivations` there are no
	/// realisations.
	pub fn query_realisation(
		&self,
		drv_path: &StorePath,
		output: &str,
	) -> Result<Option<Realisation>> {
		if !self.config.ca_derivations {
			return Ok(None);
		}
		let info = query_realisation(&self.db(), drv_path, output)?;
		match (&self.overlay, info) {
			(Some(overlay), None) => overlay.lower.query_realisation(drv_path, output),
			(_, info) => Ok(info),
		}
	}

	/// The build trace entry for output `output` of `drv_path`, for this
	/// store as another store's substituter. The asking store has
	/// `ca-derivations` enabled, so CppNix opens this one with it too and
	/// answers from its database whatever this store's own settings say. A
	/// database that has never had the content-addressed schema, which
	/// CppNix would migrate to an empty table on opening, has no entry.
	pub fn query_build_trace(
		&self,
		drv_path: &StorePath,
		output: &str,
	) -> Result<Option<Realisation>> {
		let db = self.db();
		let has_table: bool = db
			.prepare_cached(
				"select exists (select 1 from sqlite_master where type = 'table' and name = 'BuildTraceV3')",
			)?
			.query_row([], |row| row.get(0))?;
		if !has_table {
			return Ok(None);
		}
		query_realisation(&db, drv_path, output)
	}

	/// Whether `info` lacks the signatures `require-sigs` demands.
	pub fn path_info_is_untrusted(&self, info: &ValidPathInfo) -> bool {
		self.config.require_sigs && info.check_signatures(&self.public_keys) == 0
	}

	fn secret_keys(&self) -> Result<Vec<SecretKey>> {
		self.config
			.secret_key_files
			.iter()
			.map(|file| {
				let text = fs::read_to_string(file).map_err(|e| {
					let text = e.to_string();
					Error::Other(format!(
						"opening file \"{file}\": {}",
						text.split(" (os error").next().unwrap_or(&text)
					))
				})?;
				SecretKey::parse(&text)
			})
			.collect()
	}

	/// `Store::signPathInfo`: sign a path this store built.
	pub fn sign_path_info(&self, info: &mut ValidPathInfo) -> Result<()> {
		for key in self.secret_keys()? {
			let signature = info.signature(&key)?;
			info.sigs.insert(signature);
		}
		Ok(())
	}

	/// `Store::signRealisation`.
	pub fn sign_realisation(
		&self,
		drv_path: &StorePath,
		output: &str,
		realisation: &mut Realisation,
	) -> Result<()> {
		use nix_compat::cppnix_json::{DrvOutput, UnkeyedRealisation};
		for key in self.secret_keys()? {
			let fingerprint = UnkeyedRealisation {
				out_path: realisation.out_path.clone(),
				signatures: BTreeSet::new(),
			}
			.fingerprint(&DrvOutput {
				drv_path: drv_path.clone(),
				output_name: output.to_owned(),
			});
			realisation
				.signatures
				.insert(key.sign_detached(fingerprint.as_bytes()));
		}
		Ok(())
	}

	/// Whether a realisation lacks the signatures `require-sigs` demands,
	/// `realisationIsUntrusted`. A content-addressed output path proves
	/// nothing about the derivation, so it needs a signature too.
	pub fn realisation_is_untrusted(
		&self,
		drv_path: &StorePath,
		output: &str,
		realisation: &Realisation,
	) -> bool {
		use nix_compat::cppnix_json::{DrvOutput, Signature, UnkeyedRealisation};
		if !self.config.require_sigs {
			return false;
		}
		let key = DrvOutput {
			drv_path: drv_path.clone(),
			output_name: output.to_owned(),
		};
		let unkeyed = UnkeyedRealisation {
			out_path: realisation.out_path.clone(),
			signatures: BTreeSet::new(),
		};
		!realisation.signatures.iter().any(|signature| {
			Signature::parse(signature).is_ok_and(|signature| {
				self.public_keys
					.iter()
					.any(|trusted| unkeyed.check_signature(&key, trusted, &signature))
			})
		})
	}

	// Adding paths

	/// Import a path from its NAR serialisation, checking the NAR hash and
	/// size and any content address against `info`.
	pub fn add_to_store(
		&self,
		info: &ValidPathInfo,
		source: &mut (dyn BufRead + Send),
		repair: bool,
		check_sigs: bool,
	) -> Result<()> {
		// The NAR must be consumed by the caller's protocol even when it is
		// not needed.
		self.add_to_store_with(info, repair, check_sigs, true, &mut |use_source| {
			use_source(source)
		})
	}

	/// [`LocalStore::add_to_store`] with a NAR that `with_source` opens
	/// only when the path is not valid once its lock is held, as CppNix's
	/// substituters' sources are pulled only then: another process that
	/// substituted the same path meanwhile makes the transfer unnecessary.
	pub fn add_to_store_lazily(
		&self,
		info: &ValidPathInfo,
		repair: bool,
		check_sigs: bool,
		with_source: &mut WithSource<'_>,
	) -> Result<()> {
		self.add_to_store_with(info, repair, check_sigs, false, with_source)
	}

	fn add_to_store_with(
		&self,
		info: &ValidPathInfo,
		repair: bool,
		check_sigs: bool,
		drain: bool,
		with_source: &mut WithSource<'_>,
	) -> Result<()> {
		let drain = |with_source: &mut WithSource<'_>| -> Result<()> {
			if drain {
				with_source(&mut |source| {
					io::copy(source, &mut io::sink())?;
					Ok(())
				})?;
			}
			Ok(())
		};
		if check_sigs && self.path_info_is_untrusted(info) {
			return Err(Error::Other(format!(
				"cannot add path '{}' because it lacks a signature by a trusted key",
				print(&info.path)
			)));
		}
		self.add_temp_root(&info.path)?;
		if !repair && self.is_valid_path(&info.path)? {
			drain(with_source)?;
			return Ok(());
		}

		let real = self.real_path(&info.path);
		let held = self
			.locks_held
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.contains(&info.path);
		let mut lock = PathLocks::lock((!held).then(|| real.clone()))?;
		if repair || !self.is_valid_path(&info.path)? {
			delete_path(&real)?;
			let mut read = None;
			with_source(&mut |source| {
				let mut reader = HashingReader::new(source);
				nar::restore_path(&real, &mut reader)
					.context(|| format!("restoring '{}'", print(&info.path)))?;
				read = Some(reader.finish());
				Ok(())
			})?;
			let (digest, size) = read.expect("restored");
			if digest != info.nar_hash {
				return Err(Error::Other(format!(
					"hash mismatch importing path '{}';\n  specified: {}\n  got:       {}",
					print(&info.path),
					NixHash::Sha256(info.nar_hash).to_sri_string(),
					NixHash::Sha256(digest).to_sri_string()
				)));
			}
			if size != info.nar_size {
				return Err(Error::Other(format!(
					"size mismatch importing path '{}';\n  specified: {}\n  got:       {}",
					print(&info.path),
					info.nar_size,
					size
				)));
			}
			if let Some(ca) = &info.ca {
				let actual = ca_hash_of(&real, ca)?;
				if &actual != ca {
					return Err(Error::Other(format!(
						"ca hash mismatch importing path '{}';\n  specified: {}\n  got:       {}",
						print(&info.path),
						nix32_with_algo(&ca.hash()),
						nix32_with_algo(&actual.hash())
					)));
				}
			}
			self.auto_gc(true)?;
			canonicalise_path_metadata(&real, None)?;
			self.optimise_path(&real, repair)?;
			self.register_valid_path(info)?;
		} else {
			drain(with_source)?;
		}
		lock.set_deletion(true);
		Ok(())
	}

	/// Add a content-addressed path from a serialisation in `dump_method`,
	/// addressed with `hash_method` and `hash_algo`. Returns its path.
	#[allow(clippy::too_many_arguments)]
	pub fn add_to_store_from_dump(
		&self,
		source: &mut (dyn Read + Send),
		name: &str,
		dump_method: FileIngestionMethod,
		hash_method: FileIngestionMethod,
		hash_algo: HashAlgo,
		references: &BTreeSet<StorePath>,
		repair: bool,
	) -> Result<StorePath> {
		self.import_dump(
			source,
			name,
			dump_method,
			hash_method,
			hash_algo,
			references,
			repair,
			None,
		)
	}

	/// Import an immutable capture without hashing its bytes again. The archive
	/// parser still validates the complete NAR before registration.
	pub fn add_to_store_from_capture(
		&self,
		mut source: crate::CapturedSource,
		name: &str,
		method: FileIngestionMethod,
		references: &BTreeSet<StorePath>,
	) -> Result<StorePath> {
		let hash = source.hash_and_size();
		self.import_dump(
			source.reader()?,
			name,
			method,
			method,
			HashAlgo::Sha256,
			references,
			false,
			Some(hash),
		)
	}

	#[allow(clippy::too_many_arguments)]
	fn import_dump(
		&self,
		source: &mut (dyn Read + Send),
		name: &str,
		dump_method: FileIngestionMethod,
		hash_method: FileIngestionMethod,
		hash_algo: HashAlgo,
		references: &BTreeSet<StorePath>,
		repair: bool,
		captured: Option<([u8; 32], u64)>,
	) -> Result<StorePath> {
		// A read-only store only says whether it has the path already, which
		// the reference finds out before it writes to the store.
		let (temp_dir, _temp_lock) = if self.config.read_only {
			(tempfile::tempdir()?.keep(), None)
		} else {
			let (dir, lock) = self.create_temp_dir_in_store()?;
			(dir, Some(lock))
		};
		let _cleanup = RemoveOnDrop(temp_dir.clone());
		let temp_path = temp_dir.join("x");
		let captured_nar = match dump_method {
			FileIngestionMethod::NixArchive if captured.is_some() => {
				let mut reader = io::BufReader::new(source).take(u64::MAX);
				nar::restore_path(&temp_path, &mut reader)?;
				let consumed = u64::MAX - reader.limit();
				match captured {
					Some((hash, size)) if size == consumed => Some((hash, size)),
					// Bytes after the archive are not part of its content address.
					_ => Some(nar::hash_path(&temp_path)?),
				}
			}
			FileIngestionMethod::NixArchive => {
				let mut reader = HashingReader::new(io::BufReader::new(source));
				nar::restore_path(&temp_path, &mut reader)?;
				Some(reader.finish())
			}
			FileIngestionMethod::Flat | FileIngestionMethod::Text => {
				nar::restore_flat(&temp_path, source)?;
				None
			}
			FileIngestionMethod::Git => {
				return Err(Error::Other(
					"a Git object is not a whole file system object".to_owned(),
				));
			}
		};

		let digest = match hash_method {
			FileIngestionMethod::Flat | FileIngestionMethod::Text => {
				let mut digester = NixHashDigester::new(hash_algo);
				let mut file = File::open(&temp_path)?;
				let mut buf = vec![0; 65536];
				loop {
					let n = file.read(&mut buf)?;
					if n == 0 {
						break;
					}
					digester.update(&buf[..n]);
				}
				digester.finalize()
			}
			FileIngestionMethod::Git => {
				self.require_git_hashing()?;
				crate::git::hash_path(&temp_path, hash_algo)?
			}
			FileIngestionMethod::NixArchive => {
				if let Some((hash, _)) = captured_nar.filter(|_| hash_algo == HashAlgo::Sha256) {
					NixHash::Sha256(hash)
				} else {
					let mut writer = DigestWriter(NixHashDigester::new(hash_algo));
					nar::dump_path(&mut writer, &temp_path)?;
					writer.0.finalize()
				}
			}
		};
		let ca = hash_method.content_address(digest)?;

		let mut info = ValidPathInfo::new(
			StorePath::from_name_and_digest_fixed(name, [0; 20])
				.map_err(|e| Error::Other(format!("invalid store path name '{name}': {e}")))?,
			[0; 32],
		);
		info.references = references.clone();
		info.ca = Some(ca);
		let dst = info.ca_path().ok_or_else(|| {
			Error::Other(format!(
				"cannot compute a content-addressed path for '{name}'"
			))
		})?;
		info.path = dst.clone();

		self.add_temp_root(&dst)?;
		if repair || !self.is_valid_path(&dst)? {
			let real = self.real_path(&dst);
			let mut lock = PathLocks::lock([real.clone()])?;
			if self.config.read_only {
				lock.set_deletion(true);
				return Err(Error::Other(
					"attempt to write a readonly database".to_owned(),
				));
			}
			if repair || !self.is_valid_path(&dst)? {
				delete_path(&real)?;
				self.auto_gc(true)?;
				fs::rename(&temp_path, &real)
					.context(|| format!("moving into '{}'", real.display()))?;
				let (nar_hash, nar_size) = match captured_nar {
					Some(hash_and_size) => hash_and_size,
					None => nar::hash_path(&real)?,
				};
				canonicalise_path_metadata(&real, None)?;
				self.optimise_path(&real, repair)?;
				info.nar_hash = nar_hash;
				info.nar_size = nar_size;
				self.register_valid_path(&info)?;
			}
			lock.set_deletion(true);
		}
		Ok(dst)
	}

	/// Add `contents` as a `text:` content-addressed path.
	pub fn add_text_to_store(
		&self,
		name: &str,
		contents: &[u8],
		references: &BTreeSet<StorePath>,
		repair: bool,
	) -> Result<StorePath> {
		self.add_to_store_from_dump(
			&mut &contents[..],
			name,
			FileIngestionMethod::Flat,
			FileIngestionMethod::Text,
			HashAlgo::Sha256,
			references,
			repair,
		)
	}

	/// Write `path`'s NAR serialisation to `sink`.
	pub fn nar_from_path(&self, path: &StorePath, sink: &mut dyn Write) -> Result<()> {
		if !self.is_valid_path(path)? {
			return Err(Error::InvalidPath(print(path)));
		}
		let mut sink = sink;
		nar::dump_path(&mut sink, &self.real_path(path))?;
		Ok(())
	}

	/// A directory in the store that the garbage collector leaves alone
	/// while the returned file stays open, CppNix's `createTempDirInStore`.
	pub fn create_temp_dir_in_store(&self) -> Result<(PathBuf, File)> {
		static COUNTER: AtomicU64 = AtomicU64::new(0);
		loop {
			let dir = self.config.real_store_dir.join(format!(
				"tmp-{}-{}",
				std::process::id(),
				COUNTER.fetch_add(1, Ordering::Relaxed)
			));
			match fs::DirBuilder::new().mode(0o700).create(&dir) {
				Ok(()) => {}
				Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
				Err(e) => return Err(Error::io(format!("creating '{}'", dir.display()), e)),
			}
			let Ok(file) = File::open(&dir) else { continue };
			if lock_file(&file, LockType::Write, true)? && dir.exists() {
				return Ok((dir, file));
			}
		}
	}

	// Roots

	/// This process's temporary-roots file, `temproots/<pid>`, shared by
	/// every handle to the store. A handle that recreated the file would
	/// hide the roots other handles had written from the collector.
	fn shared_temp_roots(&self) -> Result<Arc<TempRootsFile>> {
		let path = self
			.config
			.state_dir
			.join("temproots")
			.join(std::process::id().to_string());
		let mut files = TEMP_ROOTS_FILES.lock().unwrap_or_else(|e| e.into_inner());
		let existing = files.get(&path).and_then(Weak::upgrade);
		// Unless the state directory was replaced since.
		if let Some(existing) = &existing
			&& existing.is_at(&path)
		{
			return Ok(Arc::clone(existing));
		}
		let file = loop {
			let _ = fs::remove_file(&path);
			let file = open_lock_file(&path, true)?.expect("created lock file");
			lock_file(&file, LockType::Write, true)?;
			// The collector deletes files it finds unlocked; retry if it
			// did so before we locked this one.
			if file.metadata()?.len() == 0 {
				break file;
			}
		};
		let file = Arc::new(TempRootsFile {
			path: path.clone(),
			file: Mutex::new(file),
		});
		files.insert(path, Arc::downgrade(&file));
		// Unlock the map first: dropping the last handle to a replaced file
		// locks it.
		drop(files);
		drop(existing);
		Ok(file)
	}

	pub(crate) fn open_gc_lock(&self) -> Result<File> {
		let path = self.config.state_dir.join("gc.lock");
		Ok(open_lock_file(&path, true)
			.context(|| format!("opening '{}'", path.display()))?
			.expect("created lock file"))
	}

	/// Protect `path` from garbage collection for the life of this process.
	pub fn add_temp_root(&self, path: &StorePath) -> Result<()> {
		if self.config.read_only {
			return Ok(());
		}
		let mut temp_roots = self.temp_roots.lock().unwrap_or_else(|e| e.into_inner());
		if temp_roots.is_none() {
			*temp_roots = Some(self.shared_temp_roots()?);
		}

		let mut gc_lock = self.gc_lock.lock().unwrap_or_else(|e| e.into_inner());
		if gc_lock.is_none() {
			*gc_lock = Some(self.open_gc_lock()?);
		}
		let gc_file = gc_lock.as_ref().expect("opened");
		loop {
			if lock_file(gc_file, LockType::Read, false)? {
				break;
			}
			// The collector is running: tell it about the root directly.
			if self.send_root_to_collector(path)? {
				break;
			}
			std::thread::sleep(std::time::Duration::from_millis(100));
		}

		let mut record = print(path).into_bytes();
		record.push(0);
		temp_roots
			.as_ref()
			.expect("created")
			.file
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.write_all(&record)?;
		lock_file(gc_file, LockType::None, false)?;
		Ok(())
	}

	fn send_root_to_collector(&self, path: &StorePath) -> Result<bool> {
		let mut socket = self.roots_socket.lock().unwrap_or_else(|e| e.into_inner());
		if socket.is_none() {
			let socket_path = self.config.state_dir.join("gc-socket/socket");
			match crate::unix_socket::connect(&socket_path) {
				Ok(stream) => *socket = Some(stream),
				Err(e)
					if matches!(
						e.kind(),
						io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
					) =>
				{
					return Ok(false);
				}
				Err(e) => return Err(e.into()),
			}
		}
		let stream = socket.as_mut().expect("connected");
		let result = (|| -> io::Result<()> {
			stream.write_all(format!("{}\n", print(path)).as_bytes())?;
			let mut ack = [0u8; 1];
			stream.read_exact(&mut ack)?;
			Ok(())
		})();
		match result {
			Ok(()) => Ok(true),
			Err(_) => {
				*socket = None;
				Ok(false)
			}
		}
	}

	// Removal and verification

	/// Unregister `path`, failing if another valid path refers to it.
	pub fn invalidate_path_checked(&self, path: &StorePath) -> Result<()> {
		let mut db = self.db();
		// Reserve the write lock before checking referrers. A concurrent build
		// can otherwise commit between the first read and the delete, leaving
		// a WAL snapshot that SQLite cannot upgrade to a write transaction.
		let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
		if query_id(&tx, path)?.is_some() {
			let mut referrers = query_referrers(&tx, path)?;
			referrers.remove(path);
			if !referrers.is_empty() {
				return Err(Error::PathInUse {
					path: print(path),
					referrers: referrers
						.iter()
						.map(|p| format!("'{}'", print(p)))
						.collect::<Vec<_>>()
						.join(", "),
				});
			}
			tx.prepare_cached("delete from ValidPaths where path = ?")?
				.execute([print(path)])?;
		}
		tx.commit()?;
		Ok(())
	}

	/// `verifyStore`: check that valid paths exist (removing those that
	/// vanished without referrers) and, with `check_contents`, that hard
	/// links and paths have the hashes they should. Messages CppNix prints
	/// at the default verbosity go to `log` with their levels. Returns
	/// whether errors were found.
	pub fn verify_store(
		&self,
		check_contents: bool,
		mut repair: Option<&mut RepairPath<'_>>,
		log: &mut dyn FnMut(VerbosityLevel, &str),
	) -> Result<bool> {
		let span = noxi_telemetry::diag::span("noxi.store.verify");
		span.flag("noxi.store.check_contents", check_contents);
		log(VerbosityLevel::Info, "reading the Nix store...");
		let gc_lock = self.open_gc_lock()?;
		if !lock_file(&gc_lock, LockType::Read, false)? {
			log(
				VerbosityLevel::Info,
				"waiting for the big garbage collector lock...",
			);
			lock_file(&gc_lock, LockType::Read, true)?;
		}

		let mut on_disk = BTreeSet::new();
		if self.overlay.is_none() {
			for entry in fs::read_dir(&self.config.real_store_dir)? {
				let name = entry?.file_name();
				if let Ok(path) = StorePath::from_bytes(name.as_encoded_bytes()) {
					on_disk.insert(path);
				}
			}
		}

		log(VerbosityLevel::Info, "checking path existence...");
		let mut errors = false;
		let mut done = BTreeSet::new();
		let mut valid = BTreeSet::new();
		for path in self.query_all_valid_paths()? {
			self.verify_path(
				&path,
				&on_disk,
				&mut done,
				&mut valid,
				&mut repair,
				&mut errors,
				log,
			)?;
		}

		if check_contents {
			log(VerbosityLevel::Info, "checking link hashes...");
			let links = self.config.real_store_dir.join(".links");
			for entry in fs::read_dir(&links)? {
				let entry = entry?;
				let name = entry.file_name().to_string_lossy().into_owned();
				let (digest, _) = nar::hash_path(&entry.path())?;
				let hash = nixbase32::encode(&digest);
				if hash != name {
					log(
						VerbosityLevel::Error,
						&format!(
							"link \"{}\" was modified! expected hash {name}, got '{hash}'",
							entry.path().display()
						),
					);
					if repair.is_some() {
						fs::remove_file(entry.path())?;
						log(
							VerbosityLevel::Info,
							&format!("removed link \"{}\"", entry.path().display()),
						);
					} else {
						errors = true;
					}
				}
			}

			log(VerbosityLevel::Info, "checking store hashes...");
			for path in &valid {
				let Some(info) = self.query_path_info(path)? else {
					continue;
				};
				match nar::hash_path(&self.real_path(path)) {
					Ok((digest, size)) => {
						if info.nar_hash != digest {
							log(
								VerbosityLevel::Error,
								&format!(
									"path '{}' was modified! expected hash '{}', got '{}'",
									print(path),
									info.nar_hash_nix32(),
									format_args!("sha256:{}", nixbase32::encode(&digest))
								),
							);
							match &mut repair {
								None => errors = true,
								Some(repair) => {
									if let Err(e) = repair(path) {
										let level = if self.is_valid_path(path)? {
											"\x1b[31;1merror:"
										} else {
											"\x1b[35;1mwarning:"
										};
										log(VerbosityLevel::Error, &format!("{level}\x1b[0m {e}"));
										errors = true;
									}
								}
							}
						} else if info.nar_size == 0 {
							log(
								VerbosityLevel::Info,
								&format!("updating size field on '{}' to {size}", print(path)),
							);
							let mut info = info;
							info.nar_size = size;
							update_path_info(&self.db(), &info)?;
						}
					}
					Err(e) => {
						log(
							VerbosityLevel::Error,
							&format!("\x1b[31;1merror:\x1b[0m {e}"),
						);
						errors = true;
					}
				}
			}
		}
		Ok(errors)
	}

	#[allow(clippy::too_many_arguments)]
	fn verify_path(
		&self,
		path: &StorePath,
		on_disk: &BTreeSet<StorePath>,
		done: &mut BTreeSet<StorePath>,
		valid: &mut BTreeSet<StorePath>,
		repair: &mut Option<&mut RepairPath<'_>>,
		errors: &mut bool,
		log: &mut dyn FnMut(VerbosityLevel, &str),
	) -> Result<()> {
		if !done.insert(path.clone()) {
			return Ok(());
		}
		let exists = if self.overlay.is_some() {
			match fs::symlink_metadata(self.real_path(path)) {
				Ok(_) => true,
				Err(error) if error.kind() == io::ErrorKind::NotFound => false,
				Err(error) => return Err(error.into()),
			}
		} else {
			on_disk.contains(path)
		};
		if exists {
			valid.insert(path.clone());
			return Ok(());
		}
		let mut can_invalidate = true;
		for referrer in self.query_referrers(path)? {
			if &referrer != path {
				self.verify_path(&referrer, on_disk, done, valid, repair, errors, log)?;
				if valid.contains(&referrer) {
					can_invalidate = false;
				}
			}
		}
		if can_invalidate {
			log(
				VerbosityLevel::Info,
				&format!(
					"path '{}' disappeared, removing from database...",
					print(path)
				),
			);
			self.db()
				.prepare_cached("delete from ValidPaths where path = ?")?
				.execute([print(path)])?;
		} else {
			log(
				VerbosityLevel::Error,
				&format!(
					"path '{}' disappeared, but it still has valid referrers!",
					print(path)
				),
			);
			match repair {
				None => *errors = true,
				Some(repair) => {
					if let Err(e) = repair(path) {
						log(
							VerbosityLevel::Error,
							&format!("\x1b[35;1mwarning:\x1b[0m {e}"),
						);
						*errors = true;
					}
				}
			}
		}
		Ok(())
	}
}

struct DigestWriter(NixHashDigester);

impl Write for DigestWriter {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		self.0.update(buf);
		Ok(buf.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
	fn drop(&mut self) {
		let _ = delete_path(&self.0);
	}
}

fn nix32_with_algo(hash: &NixHash) -> String {
	format!(
		"{}:{}",
		hash.algo().as_str(),
		nixbase32::encode(hash.digest_as_bytes())
	)
}

/// The content address of the files at `path`, computed the way `claimed`
/// was.
pub fn ca_hash_of(path: &Path, claimed: &CAHash) -> Result<CAHash> {
	let algo = claimed.hash().algo();
	if matches!(claimed, CAHash::Git(_)) {
		return FileIngestionMethod::Git.content_address(crate::git::hash_path(path, algo)?);
	}
	if !matches!(claimed, CAHash::Text(_))
		&& let Some(name) = path.file_name().and_then(|s| s.to_str())
		&& let Ok(store_path) = StorePath::from_bytes(name.as_bytes())
	{
		let method = if matches!(claimed, CAHash::Nar(_)) {
			FileIngestionMethod::NixArchive
		} else {
			FileIngestionMethod::Flat
		};
		let hash = crate::ca::hash_modulo(
			path,
			method,
			algo,
			nixbase32::encode(store_path.digest()).as_bytes(),
		)?;
		return Ok(if matches!(claimed, CAHash::Nar(_)) {
			CAHash::Nar(hash)
		} else {
			CAHash::Flat(hash)
		});
	}
	Ok(match claimed {
		CAHash::Nar(_) => {
			let mut writer = DigestWriter(NixHashDigester::new(algo));
			nar::dump_path(&mut writer, path)?;
			CAHash::Nar(writer.0.finalize())
		}
		CAHash::Flat(_) | CAHash::Text(_) | CAHash::Git(_) => {
			let mut digester = NixHashDigester::new(algo);
			digester.update(fs::read(path)?);
			match (claimed, digester.finalize()) {
				(CAHash::Text(_), NixHash::Sha256(d)) => CAHash::Text(d),
				(_, hash) => CAHash::Flat(hash),
			}
		}
	})
}

fn query_id(db: &Connection, path: &StorePath) -> Result<Option<i64>> {
	Ok(db
		.prepare_cached("select id from ValidPaths where path = ?")?
		.query_row([print(path)], |row| row.get(0))
		.optional()?)
}

fn query_path_info(db: &Connection, path: &StorePath) -> Result<Option<ValidPathInfo>> {
	type Row = (
		i64,
		String,
		i64,
		Option<String>,
		Option<i64>,
		Option<i64>,
		Option<String>,
		Option<String>,
	);
	let row: Option<Row> = db
		.prepare_cached(
			"select id, hash, registrationTime, deriver, narSize, ultimate, sigs, ca from ValidPaths where path = ?",
		)?
		.query_row([print(path)], |row| {
			Ok((
				row.get(0)?,
				row.get(1)?,
				row.get(2)?,
				row.get(3)?,
				row.get(4)?,
				row.get(5)?,
				row.get(6)?,
				row.get(7)?,
			))
		})
		.optional()?;
	let Some((id, hash, registration_time, deriver, nar_size, ultimate, sigs, ca)) = row else {
		return Ok(None);
	};
	let nar_hash = match NixHash::from_str(&hash, None) {
		Ok(NixHash::Sha256(digest)) => digest,
		_ => {
			return Err(Error::Other(format!(
				"invalid-path entry for '{}': invalid hash '{hash}'",
				print(path)
			)));
		}
	};
	let mut info = ValidPathInfo::new(path.clone(), nar_hash);
	info.registration_time = registration_time;
	info.deriver = deriver.as_deref().map(parse_store_path).transpose()?;
	info.nar_size = nar_size.unwrap_or(0) as u64;
	info.ultimate = ultimate == Some(1);
	if let Some(sigs) = sigs {
		info.sigs = sigs
			.split(' ')
			.filter(|s| !s.is_empty())
			.map(str::to_owned)
			.collect();
	}
	info.ca = ca.as_deref().and_then(CAHash::from_nix_hex_str);

	let mut stmt = db.prepare_cached(
		"select path from Refs join ValidPaths on reference = id where referrer = ?",
	)?;
	let refs = stmt
		.query_map([id], |row| row.get::<_, String>(0))?
		.collect::<Result<Vec<_>, _>>()?;
	for r in refs {
		info.references.insert(parse_store_path(&r)?);
	}
	Ok(Some(info))
}

fn query_realisation(
	db: &Connection,
	drv_path: &StorePath,
	output: &str,
) -> Result<Option<Realisation>> {
	let row: Option<(String, Option<String>)> = db
		.prepare_cached(
			"select outputPath, signatures from BuildTraceV3 where drvPath = ? and outputName = ? order by id limit 1",
		)?
		.query_row(params![drv_path.to_string(), output], |row| {
			Ok((row.get(0)?, row.get(1)?))
		})
		.optional()?;
	let Some((out_path, sigs)) = row else {
		return Ok(None);
	};
	Ok(Some(Realisation {
		out_path: parse_store_path(&out_path)?,
		signatures: sigs
			.unwrap_or_default()
			.split(' ')
			.filter(|s| !s.is_empty())
			.map(str::to_owned)
			.collect(),
	}))
}

fn query_referrers(db: &Connection, path: &StorePath) -> Result<BTreeSet<StorePath>> {
	let mut stmt = db.prepare_cached(
		"select path from Refs join ValidPaths on referrer = id where reference = (select id from ValidPaths where path = ?)",
	)?;
	let paths = stmt
		.query_map([print(path)], |row| row.get::<_, String>(0))?
		.collect::<Result<Vec<_>, _>>()?;
	paths.iter().map(|p| parse_store_path(p)).collect()
}

fn update_path_info(db: &Connection, info: &ValidPathInfo) -> Result<()> {
	db.prepare_cached(
		"update ValidPaths set narSize = ?, hash = ?, ultimate = ?, sigs = ?, ca = ? where path = ?",
	)?
	.execute(params![
		(info.nar_size != 0).then_some(info.nar_size as i64),
		info.nar_hash_base16(),
		info.ultimate.then_some(1),
		(!info.sigs.is_empty()).then(|| info.sigs.iter().cloned().collect::<Vec<_>>().join(" ")),
		info.ca.as_ref().map(|ca| ca.to_string()),
		print(&info.path),
	])?;
	Ok(())
}

/// A reference cycle among `infos`, as (path, parent).
fn find_cycle<'a>(
	infos: &HashMap<&'a StorePath, &'a ValidPathInfo>,
) -> Option<(&'a StorePath, &'a StorePath)> {
	#[derive(Clone, Copy, PartialEq)]
	enum State {
		Visiting,
		Done,
	}
	fn visit<'a>(
		path: &'a StorePath,
		parent: &'a StorePath,
		infos: &HashMap<&'a StorePath, &'a ValidPathInfo>,
		state: &mut HashMap<&'a StorePath, State>,
	) -> Option<(&'a StorePath, &'a StorePath)> {
		match state.get(path) {
			Some(State::Done) => return None,
			Some(State::Visiting) => return Some((path, parent)),
			None => {}
		}
		state.insert(path, State::Visiting);
		if let Some(info) = infos.get(path) {
			for reference in &info.references {
				if reference != path
					&& infos.contains_key(reference)
					&& let Some(cycle) = visit(reference, path, infos, state)
				{
					return Some(cycle);
				}
			}
		}
		state.insert(path, State::Done);
		None
	}
	let mut state = HashMap::new();
	let mut paths: Vec<_> = infos.keys().copied().collect();
	paths.sort();
	for path in paths {
		if let Some(cycle) = visit(path, path, infos, &mut state) {
			return Some(cycle);
		}
	}
	None
}

/// Recursively delete `path` if it exists, making directories writable
/// first.
pub fn delete_path(path: &Path) -> Result<()> {
	let metadata = match fs::symlink_metadata(path) {
		Ok(m) => m,
		Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
		Err(e) => {
			return Err(Error::io(
				format!("getting status of '{}'", path.display()),
				e,
			));
		}
	};
	if metadata.is_dir() {
		if metadata.mode() & 0o700 != 0o700 {
			fs::set_permissions(path, fs::Permissions::from_mode(metadata.mode() | 0o700))?;
		}
		for entry in fs::read_dir(path)? {
			delete_path(&entry?.path())?;
		}
		fs::remove_dir(path).context(|| format!("removing '{}'", path.display()))?;
	} else {
		fs::remove_file(path).context(|| format!("removing '{}'", path.display()))?;
	}
	Ok(())
}

fn read_schema(path: &Path) -> Result<i32> {
	match fs::read_to_string(path) {
		// `string2Int<int>`: surrounding whitespace makes the file corrupt.
		Ok(s) => s.parse().map_err(|_| Error::CorruptSchema(path.to_owned())),
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
		Err(e) => Err(Error::io(format!("reading '{}'", path.display()), e)),
	}
}

fn write_schema(path: &Path, version: i32) -> Result<()> {
	// Another process can read it at any time, so it appears with its content.
	let new = path.with_extension(format!("new-{}", std::process::id()));
	File::create(&new)
		.and_then(|mut file| {
			file.write_all(version.to_string().as_bytes())?;
			file.sync_all()
		})
		.and_then(|()| fs::rename(&new, path))
		.context(|| format!("writing '{}'", path.display()))
}

fn check_db_dir_access(db_dir: &Path, read_only: bool) -> Result<()> {
	let c_path = crate::canonicalise::c_path(db_dir)?;
	let mode = libc::R_OK | if read_only { 0 } else { libc::W_OK };
	// SAFETY: `c_path` is NUL-terminated.
	if unsafe { libc::access(c_path.as_ptr(), mode) } != 0 {
		return Err(Error::io(
			format!(
				"Nix database directory '{}' is not writable",
				db_dir.display()
			),
			io::Error::last_os_error(),
		));
	}
	Ok(())
}

/// Space the garbage collector frees before it runs on a full disk.
fn reserve_space(path: &Path, size: u64) {
	if fs::metadata(path).map(|m| m.len() == size).unwrap_or(false) {
		return;
	}
	let _ = (|| -> io::Result<()> {
		use std::os::unix::fs::OpenOptionsExt;
		let file = fs::OpenOptions::new()
			.write(true)
			.create(true)
			.truncate(false)
			.mode(0o600)
			.open(path)?;
		file.set_len(size)?;
		// SAFETY: the descriptor is open for writing.
		let _ = unsafe {
			libc::posix_fallocate(std::os::fd::AsRawFd::as_raw_fd(&file), 0, size as i64)
		};
		Ok(())
	})();
}

fn check_not_symlinked(real_store_dir: &Path) -> Result<()> {
	let mut path = Some(real_store_dir);
	while let Some(p) = path {
		if p.parent().is_none() {
			break;
		}
		if fs::symlink_metadata(p)
			.map(|m| m.file_type().is_symlink())
			.unwrap_or(false)
		{
			return Err(Error::Other(format!(
				"the path '{}' is a symlink; this is not allowed for the Nix store and its parent directories",
				p.display()
			)));
		}
		path = p.parent();
	}
	Ok(())
}

/// As root, make a read-only store mount writable for this process only,
/// in a private mount namespace.
fn make_store_writable(real_store_dir: &Path) -> Result<()> {
	// SAFETY: getuid cannot fail.
	if unsafe { libc::getuid() } != 0 {
		return Ok(());
	}
	let c_path = crate::canonicalise::c_path(real_store_dir)?;
	// SAFETY: `stat` is plain data, filled by statvfs.
	let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
	// SAFETY: `c_path` is NUL-terminated and `stat` is writable.
	if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
		return Err(Error::io(
			format!(
				"getting info about the Nix store mount point '{}'",
				real_store_dir.display()
			),
			io::Error::last_os_error(),
		));
	}
	if stat.f_flag & libc::ST_RDONLY != 0 {
		// SAFETY: these calls only affect this process's mount namespace.
		unsafe {
			if libc::unshare(libc::CLONE_NEWNS) == -1 {
				return Err(Error::io(
					"setting up a private mount namespace",
					io::Error::last_os_error(),
				));
			}
			if libc::mount(
				std::ptr::null(),
				c_path.as_ptr(),
				c"none".as_ptr(),
				libc::MS_REMOUNT | libc::MS_BIND,
				std::ptr::null(),
			) == -1
			{
				return Err(Error::io(
					format!("remounting '{}' writable", real_store_dir.display()),
					io::Error::last_os_error(),
				));
			}
		}
	}
	Ok(())
}

#[cfg(test)]
mod import_tests {
	use super::*;
	use crate::SourceCapture;

	#[test]
	fn captured_archive_import_preserves_validation_and_ignores_trailing_bytes() {
		let dir = noxi_test_support::tempdir().unwrap();
		let source = dir.path().join("source");
		fs::write(&source, vec![b'x'; 65536]).unwrap();
		let mut archive = Vec::new();
		nar::dump_path(&mut archive, &source).unwrap();
		let expected = nar::hash_path(&source).unwrap();
		let store =
			LocalStore::open(LocalStoreConfig::with_root(&dir.path().join("store-root"))).unwrap();
		for memory_limit in [0, 8 * 1024 * 1024] {
			for trailing in [false, true] {
				let mut capture = SourceCapture::new(memory_limit);
				capture.write_all(&archive).unwrap();
				if trailing {
					capture.write_all(b"not part of the NAR").unwrap();
				}
				let captured = capture.finish().unwrap();
				assert_eq!(captured.is_rolled(), memory_limit == 0);
				let path = store
					.add_to_store_from_capture(
						captured,
						"source",
						FileIngestionMethod::NixArchive,
						&BTreeSet::new(),
					)
					.unwrap();
				let info = store.query_path_info(&path).unwrap().unwrap();
				assert_eq!((info.nar_hash, info.nar_size), expected);
				assert_eq!(info.ca, Some(CAHash::Nar(NixHash::Sha256(expected.0))));
			}
		}
		let mut capture = SourceCapture::new(0);
		capture.write_all(&archive[..archive.len() - 1]).unwrap();
		assert!(
			store
				.add_to_store_from_capture(
					capture.finish().unwrap(),
					"truncated",
					FileIngestionMethod::NixArchive,
					&BTreeSet::new(),
				)
				.is_err()
		);
	}

	#[test]
	fn archive_import_hashes_one_nar_and_preserves_other_hash_algorithms() {
		let dir = noxi_test_support::tempdir().unwrap();
		let source = dir.path().join("source");
		fs::create_dir(&source).unwrap();
		fs::write(source.join("file"), vec![b'x'; 65536]).unwrap();
		std::os::unix::fs::symlink("file", source.join("link")).unwrap();
		let mut archive = Vec::new();
		nar::dump_path(&mut archive, &source).unwrap();
		let (expected_nar_hash, expected_nar_size) = nar::hash_path(&source).unwrap();
		let root = dir.path().join("store-root");
		let store = LocalStore::open(LocalStoreConfig::with_root(&root)).unwrap();
		for algorithm in [HashAlgo::Sha256, HashAlgo::Sha512] {
			let mut expected = NixHashDigester::new(algorithm);
			expected.update(&archive);
			let mut input = archive.clone();
			input.extend_from_slice(b"not part of the NAR");
			let path = store
				.add_to_store_from_dump(
					&mut io::Cursor::new(input),
					"source",
					FileIngestionMethod::NixArchive,
					FileIngestionMethod::NixArchive,
					algorithm,
					&BTreeSet::new(),
					false,
				)
				.unwrap();
			let info = store.query_path_info(&path).unwrap().unwrap();
			assert_eq!(info.ca, Some(CAHash::Nar(expected.finalize())));
			assert_eq!(
				(info.nar_hash, info.nar_size),
				(expected_nar_hash, expected_nar_size)
			);
			let mut actual = Vec::new();
			store.nar_from_path(&path, &mut actual).unwrap();
			assert_eq!(actual, archive);
		}
	}
}

#[cfg(test)]
mod read_derivation_tests {
	use super::*;

	const FLOATING: &[u8] =
		br#"Derive([("out","","r:sha256","")],[],[],"x86_64-linux","/bin/sh",[],[("out","")])"#;

	fn store_with(
		ca_derivations: bool,
		files: &[(&str, &[u8])],
	) -> (noxi_test_support::TempDir, LocalStore) {
		let dir = noxi_test_support::tempdir().unwrap();
		let mut config = LocalStoreConfig::with_root(&dir.path().join("root"));
		config.ca_derivations = ca_derivations;
		let store = LocalStore::open(config).unwrap();
		for (name, bytes) in files {
			fs::write(store.real_path(&path(name)), bytes).unwrap();
		}
		(dir, store)
	}

	fn path(name: &str) -> StorePath {
		StorePath::from_bytes(format!("{}-{name}", "0".repeat(32)).as_bytes()).unwrap()
	}

	fn message<T>(result: Result<T>) -> String {
		match result {
			Ok(_) => panic!("the derivation was read"),
			Err(e) => e.to_string(),
		}
	}

	#[test]
	fn malformed_files_fail_with_the_reference_format_error() {
		let (_dir, store) = store_with(true, &[("bad.drv", b"Xerive([],[],[],\"\",\"\",[],[])")]);
		let expected = format!(
			"error parsing derivation '{}': expected string 'D'",
			path("bad.drv").to_absolute_path()
		);
		assert_eq!(message(store.read_derivation(&path("bad.drv"))), expected);
		assert_eq!(
			message(store.read_build_derivation(&path("bad.drv"))),
			expected
		);
	}

	#[test]
	fn floating_outputs_need_the_feature_and_the_build_reader() {
		let (_dir, store) = store_with(false, &[("ca.drv", FLOATING)]);
		let error = message(store.read_derivation(&path("ca.drv")));
		assert!(
			error.starts_with("experimental Nix feature 'ca-derivations' is disabled"),
			"{error}"
		);
		let (_dir, store) = store_with(true, &[("ca.drv", FLOATING)]);
		let error = message(store.read_derivation(&path("ca.drv")));
		assert!(
			error.starts_with(&format!(
				"derivation '{}' has floating content-addressed",
				path("ca.drv").to_absolute_path()
			)),
			"{error}"
		);
		assert!(!error.contains("FloatingContentAddressedOutput"), "{error}");
		assert_eq!(
			store
				.read_build_derivation(&path("ca.drv"))
				.unwrap()
				.floating
				.len(),
			1
		);
	}
}
