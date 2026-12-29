//! Putting a backup in the place of data, and the data back.
//!
//! For one path there are up to three versions: the data that was there, the
//! copy of the backup, and what was written to that copy since. These rules
//! hold for each step here, whatever interrupts it:
//!
//! - What was at the path belongs to the service. It is never deleted and
//!   never overwritten, only renamed, and to a name that nothing has
//!   ([`aside`]). noxi deletes its own copy alone, and one that a service
//!   could use only when it still is what the backup has.
//! - While units are stopped there are only renames. Copying comes before,
//!   and comparing after they run again.
//! - What needs space on the disk is written before the first rename, so a
//!   full disk cannot stop it half way, and an error up to there changes
//!   nothing.
//! - The units are known to be stopped right before the first rename, and
//!   looked at again after the last one.
//! - Units start again on every way out on which the data is whole. On the
//!   others the message names them, and what goes on from there.
//! - Every version that was put aside is named by the command that did it, or
//!   by the one that completes an interrupted one.
//!
//! | Names          | at the path | `.noxi-restore-ID` | `.noxi-replaced-ID` | `.noxi-undone-ID` |
//! |----------------|-------------|--------------------|---------------------|-------------------|
//! | copied         | data        | backup             |                     |                   |
//! | changed places | backup      | data               |                     |                   |
//! | restored       | backup      |                    | data                |                   |
//! | given up       |             |                    | data                | backup            |
//! | undone         | data        |                    |                     | backup            |
//!
//! Where two files cannot change places at once, `restored` is reached
//! through a path that is empty. A service that a reboot starts there makes
//! new data, which is a version as well: it is put aside under the next free
//! name, such as `.noxi-undone-ID-2`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::candidate;
use crate::data::{
	self, Backup, JOURNAL, Places, Service, UNFINISHED, VERSION, copy, declared_by, defines,
	digest, exists, paused, read_json, remove, resume, sync, sync_dir, users, users_of, verify,
	write_json,
};
use crate::data_version::{Known, Version};
use crate::pause::{self, Guard, Keep, Paused, Stopped};
use crate::recovery;
use crate::units::{self, Tree};

/// The journal as it is when the restoration is reversed. It is written with
/// the other, so turning back needs no space.
const TURNED: &str = "restore.undo.json";

/// One path that is replaced.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Step {
	path: PathBuf,
	/// The backup it comes from. An earlier noxi had one for all.
	#[serde(default)]
	backup: String,
	/// The copy in the backup; `None` when there was nothing then.
	copy: Option<PathBuf>,
	digest: String,
	/// How the digest was made.
	#[serde(default = "data::first")]
	format: u32,
	/// There was something at `path` when they changed places.
	exists: bool,
	/// The copy next to `path` is complete.
	staged: bool,
	/// The inode of that copy, by which it is told from the data while both
	/// are there. What is in it tells nothing: it can be the same as the data
	/// it replaces, and somebody can have changed it.
	#[serde(default)]
	inode: Option<u64>,
	/// The inode of the data that was there.
	#[serde(default)]
	was: Option<u64>,
	/// The data that was replaced had been removed when it was to go back.
	#[serde(default)]
	gone: bool,
	/// The data that was there is back.
	#[serde(default)]
	undone: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Journal {
	version: u32,
	id: String,
	backup: String,
	/// The system of the rollback this belongs to; `None` when only data is
	/// restored.
	target: Option<PathBuf>,
	/// What was stopped, and all of the services' units.
	stopped: BTreeSet<String>,
	units: BTreeSet<String>,
	steps: Vec<Step>,
	/// The versions of the data that is put in place, and of the data that
	/// was there, by service.
	#[serde(default)]
	restored: BTreeMap<String, Version>,
	#[serde(default)]
	replaced: BTreeMap<String, Version>,
	/// Data can have changed places. Until this is on the disk nothing
	/// happened to it. An earlier noxi did not write it down.
	#[serde(default)]
	exchanging: Option<bool>,
	/// It is being reversed, which cannot be turned around.
	undoing: bool,
	done: bool,
}

/// Data that is being replaced by a backup.
#[derive(Debug)]
pub(crate) struct Restoration {
	places: Places,
	tree: Tree,
	journal: Journal,
	/// Held from the first change on, and with it signals wait: the units
	/// are down until this is finished or put back, and noxi must not end
	/// before without a word.
	lock: Option<(fs::File, Guard)>,
	/// When the data had changed places.
	at: Option<SystemTime>,
	/// Something was renamed by this process.
	moved: bool,
	/// Units that something else started meanwhile, and that were stopped
	/// again.
	disturbed: Vec<String>,
	/// An earlier noxi took a path twice.
	twice: bool,
	/// What was known of the versions before.
	known: Option<Known>,
}

fn beside(path: &Path, what: &str, id: &str) -> PathBuf {
	let mut name = path.as_os_str().to_owned();
	name.push(format!(".noxi-{what}-{id}"));
	name.into()
}

/// Rename, unless something is at `to`.
fn move_to(from: &Path, to: &Path) -> io::Result<()> {
	match candidate::rename_with(from, to, libc::RENAME_NOREPLACE)? {
		Some(()) => Ok(()),
		// The file system cannot do that.
		None if exists(to) => Err(io::ErrorKind::AlreadyExists.into()),
		None => fs::rename(from, to),
	}
}

/// Rename to `to`, or to the next name after it that is free.
fn aside(from: &Path, to: &Path) -> io::Result<PathBuf> {
	let mut name = to.to_owned();
	for number in 2..1000 {
		match move_to(from, &name) {
			Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
				let mut next = to.as_os_str().to_owned();
				next.push(format!("-{number}"));
				name = next.into();
			}
			other => return other.map(|()| name),
		}
	}
	Err(io::ErrorKind::AlreadyExists.into())
}

fn inode(path: &Path) -> Option<u64> {
	path.symlink_metadata().ok().map(|metadata| metadata.ino())
}

/// Whether what is at `path` has the content of the backup.
fn is_copy(step: &Step, path: &Path) -> bool {
	digest(path, step.format).is_ok_and(|(digest, _)| digest == step.digest)
}

/// Whether what is at `path` is the copy that was made of the backup.
fn is_ours(step: &Step, path: &Path) -> bool {
	match step.inode {
		Some(ours) => inode(path) == Some(ours),
		// From a noxi that did not write it down.
		None => is_copy(step, path),
	}
}

fn list(paths: &[PathBuf]) -> String {
	paths
		.iter()
		.map(|path| path.display().to_string())
		.collect::<Vec<_>>()
		.join(", ")
}

/// What is put in place.
pub(crate) struct Wanted<'a> {
	pub current_system: &'a Path,
	pub tree: &'a Tree,
	pub known: &'a Known,
	/// The backups, and what is taken from each.
	pub backups: &'a [(Backup, Vec<String>)],
	/// The declared units of the running system that use the paths.
	pub users: BTreeMap<String, Vec<String>>,
	pub target: Option<&'a Path>,
}

/// Where the parts of a step are.
struct Parts {
	/// Where the service has its data.
	path: PathBuf,
	/// The copy of the backup, until it takes the place.
	new: PathBuf,
	/// The data that was there.
	old: PathBuf,
	/// What was at the path when the data went back.
	undone: PathBuf,
}

/// The data is back that was there.
#[derive(Debug, Default)]
pub(crate) struct Undone {
	/// What was written meanwhile, and where it is.
	pub kept: Vec<PathBuf>,
	/// The paths whose earlier data had been removed.
	pub gone: Vec<PathBuf>,
	/// Units that something else started meanwhile.
	pub disturbed: Vec<String>,
	/// What is wrong besides, such as a unit that does not run again.
	pub trouble: Option<String>,
}

impl Undone {
	/// What there is to say besides that it is back.
	pub fn notes(&self) -> Vec<String> {
		let mut notes = Vec::new();
		if !self.kept.is_empty() {
			notes.push(format!(
				"what was written meanwhile is in {}",
				list(&self.kept)
			));
		}
		if !self.gone.is_empty() {
			notes.push(format!(
				"{} is as it was found, because the data that was replaced there does not exist any more",
				list(&self.gone)
			));
		}
		if !self.disturbed.is_empty() {
			notes.push(format!(
				"{} was started by something else while the data was replaced, and was started again",
				self.disturbed.join(", ")
			));
		}
		notes.extend(self.trouble.clone());
		notes
	}

	fn sentence(&self, start: &str) -> String {
		std::iter::once(start.to_owned())
			.chain(self.notes())
			.collect::<Vec<_>>()
			.join("; ")
	}
}

impl Restoration {
	/// Whether one was not finished.
	pub fn is_open(places: &Places) -> Result<bool, String> {
		let journal: Option<Journal> = read_json(&places.backups.join(JOURNAL))?;
		Ok(journal.is_some_and(|journal| !journal.done))
	}

	pub fn last(places: &Places, tree: &Tree) -> Result<Option<Self>, String> {
		Ok(read_json(&places.backups.join(JOURNAL))?.map(|journal| {
			let mut restoration = Restoration::new(places, tree, journal);
			restoration.adapt();
			restoration
		}))
	}

	fn new(places: &Places, tree: &Tree, journal: Journal) -> Self {
		Restoration {
			places: places.clone(),
			tree: tree.clone(),
			journal,
			lock: None,
			at: None,
			moved: false,
			disturbed: Vec::new(),
			twice: false,
			known: None,
		}
	}

	pub fn with(mut self, known: &Known) -> Self {
		self.known = Some(known.clone());
		self
	}

	/// Write down, before the first rename, that the data can have either
	/// version. It needs space, and there may be none when it is over.
	fn foresee(&self, back: bool) -> Result<(), String> {
		let Some(known) = &self.known else {
			return Ok(());
		};
		let mut versions = self.versions(back).clone();
		for (name, other) in self.versions(!back) {
			let version = versions.entry(name.clone()).or_default();
			for other in std::iter::once(&other.has).chain(&other.besides) {
				version.also(other.clone());
			}
		}
		known.runs(&BTreeMap::new(), &versions)
	}

	/// Write down which versions the data has now. This comes before the
	/// journal says that it is done: noxi can be killed in between, and what
	/// was known before would pass for certain then. Who reports it writes
	/// it once more.
	fn settle(&self, back: bool) {
		if let Some(known) = &self.known {
			let _ = known.runs(&BTreeMap::new(), self.versions(back));
		}
	}

	/// Complete the journal of an earlier noxi. It has no word on whether the
	/// data can have changed places, and several steps for a path that several
	/// services declare, of which the last one made the copy.
	fn adapt(&mut self) {
		if self.journal.exchanging.is_some() {
			return;
		}
		let mut steps: Vec<Step> = Vec::new();
		for mut step in std::mem::take(&mut self.journal.steps) {
			step.backup.clone_from(&self.journal.backup);
			match steps.iter_mut().find(|other| other.path == step.path) {
				Some(other) => {
					self.twice = true;
					*other = step;
				}
				None => steps.push(step),
			}
		}
		self.journal.steps = steps;
		let steps = &self.journal.steps;
		// All copies were complete before the first exchange.
		let copied = steps.iter().all(|step| step.copy.is_none() || step.staged);
		let touched = |step: &Step| {
			let Parts { path, new, old, .. } = self.parts(step);
			if step.undone || exists(&old) {
				return true;
			}
			if step.copy.is_none() {
				return step.exists && !exists(&path);
			}
			if exists(&new) {
				!is_ours(step, &new)
			} else {
				exists(&path) && step.inode.is_none_or(|_| is_ours(step, &path))
			}
		};
		self.journal.exchanging =
			Some(self.journal.done || self.journal.undoing || copied && steps.iter().any(touched));
	}

	pub fn backup(&self) -> &str {
		&self.journal.backup
	}

	pub fn is_done(&self) -> bool {
		self.journal.done
	}

	/// Whether something can have happened to the data.
	fn begun(&self) -> bool {
		self.journal.exchanging == Some(true)
	}

	fn save(&self) -> Result<(), String> {
		write_json(&self.places.backups.join(JOURNAL), &self.journal)
	}

	/// Write down that it is reversed, also on a full disk.
	fn save_turned(&self) -> Result<(), String> {
		self.save().or_else(|e| {
			let turned = self.places.backups.join(TURNED);
			let journal: Option<Journal> = read_json(&turned).unwrap_or_default();
			if journal.is_none_or(|journal| journal.id != self.journal.id) {
				return Err(e);
			}
			fs::rename(&turned, self.places.backups.join(JOURNAL)).map_err(|_| e)?;
			sync_dir(&self.places.backups);
			Ok(())
		})
	}

	fn forget(&mut self) -> Result<(), String> {
		for name in [JOURNAL, TURNED] {
			let path = self.places.backups.join(name);
			remove(&path).map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
		}
		self.journal.done = true;
		Ok(())
	}

	fn parts(&self, step: &Step) -> Parts {
		let path = self.places.physical(&step.path);
		let id = &self.journal.id;
		Parts {
			new: beside(&path, "restore", id),
			old: beside(&path, "replaced", id),
			undone: beside(&path, "undone", id),
			path,
		}
	}

	fn paths(&self) -> Vec<PathBuf> {
		let steps = self.journal.steps.iter();
		steps.map(|step| step.path.clone()).collect()
	}

	/// What was put aside as `name`, or under a later name because that was
	/// taken.
	fn found(name: &Path) -> Vec<PathBuf> {
		let (Some(dir), Some(first)) = (name.parent(), name.file_name()) else {
			return Vec::new();
		};
		let mut found: Vec<PathBuf> = fs::read_dir(dir)
			.into_iter()
			.flatten()
			.flatten()
			.map(|entry| entry.file_name())
			.filter(|name| {
				name.as_bytes()
					.strip_prefix(first.as_bytes())
					.is_some_and(|rest| rest.is_empty() || rest.starts_with(b"-"))
			})
			.map(|name| dir.join(name))
			.collect();
		found.sort();
		found
	}

	/// Take the lock, and look again at what another noxi did meanwhile.
	fn take(&mut self) -> Result<(), String> {
		if self.lock.is_none() {
			let guard = Guard::hold();
			let lock = self.places.lock()?;
			let now =
				Self::last(&self.places, &self.tree)?.ok_or("the data was put back meanwhile")?;
			self.journal = now.journal;
			self.lock = Some((lock, guard));
		}
		Ok(())
	}

	/// Stop the units, which may run again since, and those that the system
	/// `current_system` leads to has for the same paths.
	fn stop(
		&mut self,
		program: OsString,
		current_system: Option<&Path>,
	) -> Result<Stopped, String> {
		if let Some(running) = current_system.and_then(|link| fs::read_link(link).ok()) {
			let paths = self.paths();
			let resolve = |using: &BTreeMap<String, Vec<String>>| {
				pause::resolve(&program, using, &|unit| defines(&running, &self.tree, unit))
			};
			let units: Vec<_> = if self.journal.done {
				let using = users_of(&running, &self.tree, &paths)?;
				resolve(&using)?.into_values().collect()
			} else {
				// It is half way, and the units from its beginning are
				// known and can be stopped. A declaration that is not usable
				// now must not keep it there for good.
				let (declared, _) = declared_by(&running, &self.tree)?;
				users(&declared, &paths)
					.into_iter()
					.filter_map(|one| resolve(&BTreeMap::from([one])).ok())
					.flat_map(BTreeMap::into_values)
					.collect()
			};
			self.journal.units.extend(units.into_iter().flatten());
		}
		let mut before = paused(&self.places)?;
		if !self.journal.done {
			// An earlier noxi has them only here.
			before.units.extend(self.journal.stopped.iter().cloned());
		}
		let stopped = Stopped::stop(&self.places, program, &self.journal.units, before)?;
		self.journal
			.stopped
			.extend(stopped.paused.units.iter().cloned());
		Ok(stopped)
	}

	pub fn begin(places: &Places, wanted: &Wanted<'_>) -> Result<Self, String> {
		let chosen: Vec<(&Backup, &String, &Service)> = wanted
			.backups
			.iter()
			.flat_map(|(backup, services)| {
				services
					.iter()
					.filter_map(move |name| Some((backup, name, backup.services.get(name)?)))
			})
			.collect();
		// One step for each path, however many services declare it: they have
		// the same data there, and it can change places only once.
		let mut steps: Vec<Step> = Vec::new();
		for (backup, _, service) in &chosen {
			for path in &service.paths {
				match steps.iter().find(|step| step.path == path.path) {
					Some(step) if step.backup != backup.id => {
						return Err(format!(
							"backups {} and {} both have {}, for services that share it",
							step.backup,
							backup.id,
							path.path.display()
						));
					}
					Some(_) => {}
					None => steps.push(Step {
						path: path.path.clone(),
						backup: backup.id.clone(),
						copy: path.copy.clone(),
						digest: path.digest.clone(),
						format: path.format,
						exists: exists(&places.physical(&path.path)),
						staged: false,
						inode: None,
						was: None,
						gone: false,
						undone: false,
					}),
				}
			}
		}
		let paths: Vec<PathBuf> = steps.iter().map(|step| step.path.clone()).collect();
		places.check(&paths)?;
		let guard = Guard::hold();
		let lock = places.lock()?;
		if Self::is_open(places)? {
			return Err(UNFINISHED.to_owned());
		}
		let program = units::service_manager(wanted.current_system)?;
		let running = fs::read_link(wanted.current_system)
			.map_err(|e| format!("cannot read {}: {e}", wanted.current_system.display()))?;
		// A backup has the units of the system that made it, and the running
		// system can have others for the same data.
		let mut using = wanted.users.clone();
		let mut resolved = BTreeSet::new();
		for (_, name, service) in &chosen {
			using
				.entry((*name).clone())
				.or_default()
				.extend(service.units.iter().cloned());
			if service.resolved {
				resolved.extend(service.units.iter().cloned());
			}
		}
		let units = pause::resolve(&program, &using, &|unit| {
			resolved.contains(unit)
				|| [Some(running.as_path()), wanted.target]
					.into_iter()
					.flatten()
					.chain(chosen.iter().map(|(backup, ..)| backup.closure.as_path()))
					.any(|system| defines(system, wanted.tree, unit))
		})?;
		let (declared, _) = declared_by(&running, wanted.tree)?;
		// A service that was not asked for and has its data at one of the
		// paths gets another version, too.
		let version = |name: &String| {
			let whole =
				|service: &&Service| service.paths.iter().all(|path| paths.contains(&path.path));
			chosen
				.iter()
				.find(|(_, other, _)| *other == name)
				.map(|(_, _, service)| *service)
				.or_else(|| {
					wanted
						.backups
						.iter()
						.filter_map(|(backup, _)| backup.services.get(name))
						.find(whole)
				})
				.map(Service::version)
				.unwrap_or_default()
		};
		resume(places, &program)?;
		let ids: BTreeSet<&String> = wanted
			.backups
			.iter()
			.map(|(backup, _)| &backup.id)
			.collect();
		let mut restoration = Restoration::new(
			places,
			wanted.tree,
			Journal {
				version: VERSION,
				id: data::new_id(),
				backup: ids.into_iter().cloned().collect::<Vec<_>>().join(", "),
				target: wanted.target.map(Path::to_owned),
				stopped: BTreeSet::new(),
				restored: using
					.keys()
					.map(|name| (name.clone(), version(name)))
					.collect(),
				replaced: using
					.keys()
					.map(|name| {
						let version = wanted.known.version(name, declared.get(name), None);
						(name.clone(), version.unwrap_or_default())
					})
					.collect(),
				units: units.into_values().flatten().collect(),
				steps,
				exchanging: Some(false),
				undoing: false,
				done: false,
			},
		);
		restoration.lock = Some((lock, guard));
		restoration.known = Some(wanted.known.clone());
		restoration.save()?;
		let done = restoration.stage().and_then(|()| {
			let stopped = restoration.stop(program.clone(), None)?;
			restoration.exchange(&stopped)
		});
		match done {
			Ok(()) => Ok(restoration),
			Err(e) => Err(match restoration.back_with(&program, None) {
				Ok(undone) => format!("{e}; {}", undone.sentence("the data is as it was")),
				Err(other) => format!(
					"{e}; the data could not be put back: {other}; `noxi system data undo` tries again"
				),
			}),
		}
	}

	/// Go on after an interruption. The units stay stopped until
	/// [`Restoration::finish`].
	pub fn forward(&mut self, current_system: &Path) -> Result<(), String> {
		self.take()?;
		let program = units::service_manager(current_system)?;
		let done = self.stage().and_then(|()| {
			let stopped = self.stop(program.clone(), Some(current_system))?;
			self.exchange(&stopped)
		});
		done.map_err(|e| {
			if !self.begun() {
				// It is whole, as it was, whatever this one tried.
				return match self.start(&program) {
					Ok(()) => e,
					Err(other) => format!("{e}; {other}"),
				};
			}
			self.stays(e)
		})
	}

	/// The data is half way, so what is stopped stays so. Say which units
	/// that are.
	fn stays(&self, e: String) -> String {
		let units: Vec<String> = paused(&self.places)
			.map(|paused| paused.units.into_iter().collect())
			.unwrap_or_default();
		if units.is_empty() {
			return e;
		}
		format!(
			"{e}; {} stays stopped, because its data is half way: `noxi system recover --retry` and `noxi system data undo` go on",
			units.join(", ")
		)
	}

	/// Copy the backup next to the data, which takes the time and can fail.
	/// No unit has to be stopped for it.
	fn stage(&mut self) -> Result<(), String> {
		// They were all complete when the first one took its place.
		for at in 0..if self.begun() {
			0
		} else {
			self.journal.steps.len()
		} {
			let step = self.journal.steps[at].clone();
			let Parts { new, undone, .. } = self.parts(&step);
			let Some(copy_in) = &step.copy else {
				continue;
			};
			if step.staged && exists(&new) {
				if is_copy(&step, &new) {
					continue;
				}
				// Somebody changed it, so it is not the backup any more, and
				// not noxi's either.
				aside(&new, &undone)
					.map_err(|e| format!("cannot rename {}: {e}", new.display()))?;
			}
			let from = self.places.backups.join(&step.backup).join(copy_in);
			remove(&new).map_err(|e| format!("cannot remove {}: {e}", new.display()))?;
			if step.staged {
				self.journal.steps[at].staged = false;
				self.save()?;
			}
			copy(&from, &new)?;
			verify(&from, &new, &step.digest, step.format)?;
			sync(new.parent().unwrap_or(Path::new("/")));
			self.journal.steps[at].inode = inode(&new);
			self.journal.steps[at].staged = true;
			self.save()?;
		}
		pause::interrupted()
	}

	/// Let the copies and the data change places.
	fn exchange(&mut self, stopped: &Stopped) -> Result<(), String> {
		self.places.check(&self.paths())?;
		stopped.check()?;
		pause::interrupted()?;
		if !self.begun() {
			// The services ran until now, and can have made or removed it.
			for at in 0..self.journal.steps.len() {
				let Parts { path, .. } = self.parts(&self.journal.steps[at]);
				self.journal.steps[at].exists = exists(&path);
				self.journal.steps[at].was = inode(&path);
			}
			self.journal.exchanging = Some(true);
			let turned = Journal {
				undoing: true,
				..self.journal.clone()
			};
			let ready = write_json(&self.places.backups.join(TURNED), &turned)
				.and_then(|()| self.foresee(false))
				.and_then(|()| self.save())
				.and_then(|()| stopped.check());
			if let Err(e) = ready {
				self.journal.exchanging = Some(false);
				let _ = self.save();
				self.settle(true);
				return Err(e);
			}
		}
		for at in 0..self.journal.steps.len() {
			let step = self.journal.steps[at].clone();
			self.put(&step)
				.map_err(|e| format!("cannot replace {}: {e}", step.path.display()))?;
			let Parts { path, .. } = self.parts(&step);
			sync_dir(path.parent().unwrap_or(Path::new("/")));
		}
		let disturbed = stopped.again()?;
		if !disturbed.is_empty() {
			self.doubt();
			self.disturbed.extend(disturbed);
		}
		self.at = Some(SystemTime::now());
		Ok(())
	}

	/// Put the copy in place. What is there goes to `old`, or is new since
	/// that is taken, and goes to the next name.
	fn put(&mut self, step: &Step) -> io::Result<()> {
		let Parts { path, new, old, .. } = self.parts(step);
		if step.copy.is_none() {
			// Nothing was there when the backup was made.
			if exists(&path) {
				aside(&path, &old)?;
				self.moved = true;
			}
			return Ok(());
		}
		if !exists(&new) {
			// It is in place, unless somebody removed it.
			let still = step.was.is_some() && inode(&path) == step.was && !exists(&old);
			if still || !exists(&path) {
				return Err(io::Error::other(format!("{} is gone", new.display())));
			}
			return Ok(());
		}
		if !is_ours(step, &new) {
			// They changed places already.
			aside(&new, &old)?;
			self.moved = true;
			return Ok(());
		}
		if exists(&path) {
			if !exists(&old)
				&& candidate::rename_with(&new, &path, libc::RENAME_EXCHANGE)?.is_some()
			{
				self.moved = true;
				return aside(&new, &old).map(drop);
			}
			aside(&path, &old)?;
			self.moved = true;
		}
		move_to(&new, &path)?;
		self.moved = true;
		Ok(())
	}

	/// The data that was replaced and that somebody removed since.
	pub fn missing(&self) -> Vec<PathBuf> {
		self.journal
			.steps
			.iter()
			.filter(|step| step.exists && !step.undone)
			.filter_map(|step| {
				let Parts { path, new, old, .. } = self.parts(step);
				let there = exists(&old)
					|| exists(&new)
					|| match step.was {
						Some(was) => inode(&path) == Some(was),
						// From a noxi that did not write it down.
						None => !self.journal.done && exists(&path),
					};
				(!there).then_some(old)
			})
			.collect()
	}

	/// Whether an earlier noxi reported this as done, and had let the data
	/// and the backup change places twice.
	pub fn never_happened(&self) -> bool {
		self.twice
			&& self.journal.done
			&& self.journal.steps.iter().any(|step| {
				let Parts { path, old, .. } = self.parts(step);
				step.copy.is_some() && is_copy(step, &old) && !is_ours(step, &path)
			})
	}

	/// Put the data back that was there.
	pub fn back(&mut self, current_system: &Path) -> Result<Undone, String> {
		self.back_with(
			&units::service_manager(current_system)?,
			Some(current_system),
		)
	}

	fn back_with(
		&mut self,
		program: &OsString,
		current_system: Option<&Path>,
	) -> Result<Undone, String> {
		self.take()?;
		// This is the cleaning up, also after a signal.
		let shield = pause::Shield::hold();
		if self.begun() && !self.journal.steps.iter().all(|step| step.undone) {
			self.turn(program, current_system)?;
		}
		if self.begun() {
			self.settle(true);
		}
		// The data is whole.
		let started = self.start(program);
		drop(shield);
		self.tidy();
		let steps = self.journal.steps.iter();
		let undone = Undone {
			kept: steps
				.clone()
				.flat_map(|step| {
					let Parts { old, undone, .. } = self.parts(step);
					[Self::found(&undone), Self::found(&old)].concat()
				})
				.collect(),
			gone: steps
				.filter(|step| step.gone)
				.map(|step| step.path.clone())
				.collect(),
			disturbed: std::mem::take(&mut self.disturbed),
			trouble: started.and(self.forget()).err(),
		};
		self.journal.done = true;
		Ok(undone)
	}

	/// Rename the data back, with the units stopped. They stay so. When this
	/// fails before the first rename, those that ran are started again and
	/// everything is as it was found.
	fn turn(&mut self, program: &OsString, current_system: Option<&Path>) -> Result<(), String> {
		self.places.check(&self.paths())?;
		let before = self.journal.clone();
		self.moved = false;
		let stopped = self.stop(program.clone(), current_system)?;
		let turned = (|| {
			if !self.journal.undoing {
				let gone = self.missing();
				for at in 0..self.journal.steps.len() {
					let Parts { old, .. } = self.parts(&self.journal.steps[at]);
					self.journal.steps[at].gone = gone.contains(&old);
				}
				// One that goes back half way has it written down already.
				if self.journal.done {
					self.foresee(true)?;
				}
				self.journal.undoing = true;
				self.journal.done = false;
				self.save_turned()?;
			}
			// Right before the first rename.
			stopped.check()?;
			for at in 0..self.journal.steps.len() {
				let step = self.journal.steps[at].clone();
				if step.undone {
					continue;
				}
				self.put_back(&step)
					.map_err(|e| format!("cannot put {} back: {e}", step.path.display()))?;
				let Parts { path, .. } = self.parts(&step);
				sync_dir(path.parent().unwrap_or(Path::new("/")));
			}
			Ok(())
		})();
		if let Err(e) = turned {
			if self.moved {
				return Err(self.stays(e));
			}
			let written = self.journal != before;
			self.journal = before;
			if written {
				let _ = self.save();
			}
			if self.journal.done {
				self.settle(false);
			}
			return Err(match stopped.release(&self.places) {
				Ok(()) if self.journal.done => format!("{e}; nothing was changed"),
				Ok(()) => self.stays(e),
				Err(other) => format!("{e}; {other}"),
			});
		}
		for step in &mut self.journal.steps {
			step.undone = true;
		}
		// Without this the names tell it.
		let _ = self.save();
		match stopped.again() {
			Ok(units) => self.disturbed.extend(units),
			Err(e) => {
				return Err(self.stays(format!("the data is back, but {e}")));
			}
		}
		Ok(())
	}

	fn put_back(&mut self, step: &Step) -> io::Result<()> {
		let Parts {
			path,
			new,
			old,
			undone,
		} = self.parts(step);
		if step.exists
			&& step.copy.is_some()
			&& exists(&new)
			&& !exists(&old)
			&& !is_ours(step, &new)
		{
			// They changed places, and the last rename is missing.
			move_to(&new, &old)?;
			self.moved = true;
		}
		if exists(&old) {
			let mut put = None;
			for _ in 0..3 {
				if exists(&path) {
					put = Some(aside(&path, &undone)?);
				}
				match move_to(&old, &path) {
					Ok(()) => {
						self.moved = true;
						return Ok(());
					}
					Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
					Err(e) => {
						if let Some(put) = &put {
							self.moved |= move_to(put, &path).is_err();
						}
						return Err(e);
					}
				}
			}
			self.moved = true;
			return Err(io::ErrorKind::AlreadyExists.into());
		}
		// Where nothing was, nothing is to be. Where something was, it is
		// back already or gone, and what is there stays.
		if !step.exists && exists(&path) && !(step.copy.is_some() && exists(&new)) {
			aside(&path, &undone)?;
			self.moved = true;
		}
		Ok(())
	}

	/// Remove the copies that are of no use any more. This reads them, so it
	/// comes when the units run again. Only what still has the content of the
	/// backup goes, and what a service used only while the backup is there as
	/// well. What cannot be read stays.
	fn tidy(&self) {
		for step in &self.journal.steps {
			let Parts { new, undone, .. } = self.parts(step);
			let Some(copy_in) = &step.copy else {
				continue;
			};
			if exists(&new) {
				if !step.staged || is_ours(step, &new) && is_copy(step, &new) {
					let _ = remove(&new);
				} else {
					let _ = aside(&new, &undone);
				}
			}
			let from = self.places.backups.join(&step.backup).join(copy_in);
			let mut good = None;
			for path in Self::found(&undone) {
				if is_copy(step, &path) && *good.get_or_insert_with(|| is_copy(step, &from)) {
					let _ = remove(&path);
				}
			}
		}
	}

	/// Start what was stopped for this. A unit that does not run afterwards
	/// stays written down.
	fn start(&self, program: &OsString) -> Result<(), String> {
		let mut paused = paused(&self.places)?;
		paused.units.extend(self.journal.stopped.iter().cloned());
		paused.start(program)?;
		// They run, whether this can be written or not. What is written
		// already names more of them, and is compared with how they are.
		let _ = self.places.save(&paused);
		if paused.broken.is_empty() {
			Ok(())
		} else {
			Err(pause::describe(&paused.broken))
		}
	}

	/// The backup stays in place. Start the units that ran, except those
	/// the system does not have any more.
	pub fn finish(&mut self, current_system: &Path) -> Result<(), String> {
		self.settle(false);
		let started = self.start(&units::service_manager(current_system)?);
		// This comes last: killed before it, whoever completes this names
		// the data that was put aside.
		self.journal.done = true;
		let saved = self.save();
		if saved.is_ok() {
			let _ = remove(&self.places.backups.join(TURNED));
		}
		saved.and(started)
	}

	/// The versions of the services' data now that the backup is in place,
	/// or now that it is `back`.
	pub fn versions(&self, back: bool) -> &BTreeMap<String, Version> {
		if back {
			&self.journal.replaced
		} else {
			&self.journal.restored
		}
	}

	/// What used the data after it had changed places and before the system
	/// that `current_system` leads to was there: the units that something
	/// started, and whether files were written.
	fn used(&self, program: &OsString, current_system: &Path) -> (Vec<String>, bool) {
		let there = current_system
			.symlink_metadata()
			.and_then(|link| link.modified());
		let (Some(at), Ok(there)) = (self.at, there) else {
			return (Vec::new(), false);
		};
		let between = |time: SystemTime| time > at && time < there;
		let names: Vec<&String> = self.journal.units.iter().collect();
		let units = recovery::show(program, &names).map_or_else(
			|_| Vec::new(),
			|states| {
				self.journal
					.units
					.iter()
					.filter(|unit| {
						states
							.get(*unit)
							.is_some_and(|unit| unit.is_active() && unit.began.is_some_and(between))
					})
					.cloned()
					.collect()
			},
		);
		let written =
			self.journal.steps.iter().any(|step| {
				data::written(&self.places.physical(&step.path), &between) == Some(true)
			});
		(units, written)
	}

	/// The activation of the system it is for is over. When that system
	/// `runs`, the backup stays; without its programs, its data is of no
	/// use and the other data goes back. Returns what to say about it, and
	/// whether it is a warning.
	pub fn conclude(&mut self, runs: bool, current_system: &Path) -> Vec<(bool, String)> {
		if !runs {
			let note = match self.back(current_system) {
				Ok(undone) => {
					undone.sentence("the system still runs as before, so its data was put back")
				}
				Err(e) => format!(
					"the data could not be put back: {e}; `noxi system data undo` tries again"
				),
			};
			return vec![(true, note)];
		}
		let mut notes = Vec::new();
		let program = units::service_manager(current_system);
		let (mut units, written) = program.as_ref().map_or_else(
			|_| (Vec::new(), false),
			|program| self.used(program, current_system),
		);
		units.extend(std::mem::take(&mut self.disturbed));
		if units.is_empty() && !written {
			notes.extend(self.lines().into_iter().map(|line| (false, line)));
		} else {
			let who = if units.is_empty() {
				"something wrote to it".to_owned()
			} else {
				format!("something started {}", units.join(", "))
			};
			let ids: BTreeSet<&str> = self
				.journal
				.steps
				.iter()
				.map(|it| it.backup.as_str())
				.collect();
			notes.push((
				true,
				format!(
					"the data may not be that of {} any more: {who} after it was put in place, and before the new system was there; {} puts it in place again",
					self.name(),
					ids.iter()
						.map(|id| format!("`noxi system data restore {id}`"))
						.collect::<Vec<_>>()
						.join(" and ")
				),
			));
			notes.extend(self.replaced_lines().into_iter().map(|line| (false, line)));
			self.doubt();
			// It runs the program of the system before.
			if let Ok(program) = &program
				&& let Err(e) = pause::systemctl(program, "restart", &units)
			{
				notes.push((true, e));
			}
		}
		if let Err(e) = self.finish(current_system) {
			notes.push((true, format!("after the data was restored, {e}")));
		}
		notes
	}

	/// Something else can have written to the data that was put in place.
	fn doubt(&mut self) {
		for version in self.journal.restored.values_mut() {
			version.besides.push(None);
		}
	}

	/// The backup it is about, or the backups.
	fn name(&self) -> String {
		let one = !self.journal.backup.contains(',');
		format!(
			"backup{} {}",
			if one { "" } else { "s" },
			self.journal.backup
		)
	}

	/// Where the data is that was replaced.
	pub fn replaced(&self) -> Vec<PathBuf> {
		let steps = self.journal.steps.iter();
		steps
			.flat_map(|step| Self::found(&self.parts(step).old))
			.collect()
	}

	pub fn json(&self) -> Value {
		json!({
			"backup": self.journal.backup,
			"paths": self.paths(),
			"replaced": self.replaced(),
		})
	}

	fn replaced_lines(&self) -> Vec<String> {
		self.replaced()
			.iter()
			.map(|path| format!("the data written since then is in {}", path.display()))
			.collect()
	}

	/// What a report says about it.
	pub fn lines(&self) -> Vec<String> {
		let mut lines = vec![format!("the data of {} is in place", self.name())];
		if !self.disturbed.is_empty() {
			lines.push(format!(
				"{} was started by something else while the data was replaced, and can have written to it; it was started again",
				self.disturbed.join(", ")
			));
		}
		lines.extend(self.replaced_lines());
		lines
	}
}

// After an interruption.

/// What a noxi that was killed left of its work on the data.
pub(crate) struct Leftover {
	places: Places,
	restoration: Option<Restoration>,
	/// Units that were stopped and not started again.
	paused: Paused,
}

impl Leftover {
	/// The error is also that of a noxi which is still at work. Units that
	/// run by now are not left over.
	pub fn find(current_system: &Path, tree: &Tree) -> Result<Option<Self>, String> {
		let places = Places::detect();
		let look = || -> Result<Option<(Option<Restoration>, Paused)>, String> {
			let restoration =
				Restoration::last(&places, tree)?.filter(|restoration| !restoration.is_done());
			let paused = paused(&places)?;
			Ok((restoration.is_some() || !paused.is_empty()).then_some((restoration, paused)))
		};
		if look()?.is_none() {
			return Ok(None);
		}
		let _lock = places.lock()?;
		let Some((restoration, mut paused)) = look()? else {
			return Ok(None);
		};
		if let Ok(program) = units::service_manager(current_system) {
			paused.settle(&program)?;
		}
		if restoration.is_none() && paused.is_empty() {
			// It only repeats what was just seen, so it may fail.
			let _ = places.save(&paused);
			return Ok(None);
		}
		Ok(Some(Leftover {
			places,
			restoration,
			paused,
		}))
	}

	/// Whether completing it for the system `to` means to go on, and not
	/// to put the data back.
	pub fn goes_on(&self, to: Option<&Path>) -> bool {
		self.restoration.as_ref().is_none_or(|restoration| {
			let journal = &restoration.journal;
			!journal.undoing
				&& journal
					.target
					.as_deref()
					.is_none_or(|target| Some(target) == to)
		})
	}

	pub fn is_restoration(&self) -> bool {
		self.restoration.is_some()
	}

	pub fn describe(&self) -> String {
		let mut text = match &self.restoration {
			Some(restoration) if restoration.journal.undoing => format!(
				"undoing the restoration of {} was interrupted",
				restoration.name()
			),
			Some(restoration) => format!("restoring {} was interrupted", restoration.name()),
			None if self.paused.partial.is_some() => {
				"making a backup of the data was interrupted".to_owned()
			}
			None if !self.paused.broken.is_empty() => {
				return format!(
					"after work on the data, {}",
					pause::describe(&self.paused.broken)
				);
			}
			None => "work on the data was interrupted".to_owned(),
		};
		if !self.paused.units.is_empty() {
			text.push_str(&format!(" with {} stopped", self.units().join(", ")));
		}
		if !self.paused.broken.is_empty() {
			text.push_str(&format!("; {}", pause::describe(&self.paused.broken)));
		}
		text
	}

	fn units(&self) -> Vec<&str> {
		self.paused.units.iter().map(String::as_str).collect()
	}

	/// What [`Leftover::settle`] does, in a few words.
	pub fn command(&self, on: bool) -> String {
		match &self.restoration {
			Some(_) if on => "finish restoring the data".to_owned(),
			Some(_) => "noxi system data undo".to_owned(),
			None if self.paused.units.is_empty() => "remove the incomplete backup".to_owned(),
			None => format!("systemctl start {}", self.units().join(" ")),
		}
	}

	/// Go on, or put the data back. A restoration that goes on is returned:
	/// its units stay stopped until it is finished or put back. The second
	/// value is what there is to say about one that went back.
	pub fn settle(
		self,
		on: bool,
		current_system: &Path,
		known: &Known,
	) -> Result<(Option<Restoration>, Vec<String>), String> {
		match self.restoration.map(|restoration| restoration.with(known)) {
			Some(mut restoration) if on => {
				restoration.forward(current_system)?;
				Ok((Some(restoration), Vec::new()))
			}
			Some(mut restoration) => {
				let undone = restoration.back(current_system)?;
				let mut notes = undone.notes();
				if let Err(e) = known.runs(&BTreeMap::new(), restoration.versions(true)) {
					notes.push(unwritten(&e));
				}
				match undone.trouble {
					Some(_) => Err(undone.sentence("the data is back as it was")),
					None => Ok((None, notes)),
				}
			}
			None => {
				let _guard = Guard::hold();
				let _lock = self.places.lock()?;
				let paused = resume(&self.places, &units::service_manager(current_system)?)?;
				if paused.broken.is_empty() {
					Ok((None, Vec::new()))
				} else {
					Err(pause::describe(&paused.broken))
				}
			}
		}
	}

	/// [`Leftover::settle`] when no activation follows.
	pub fn complete(
		self,
		on: bool,
		current_system: &Path,
		known: &Known,
	) -> Result<Vec<String>, String> {
		let (restoration, mut notes) = self.settle(on, current_system, known)?;
		if let Some(mut restoration) = restoration {
			let finished = restoration.finish(current_system);
			if let Err(e) = known.runs(&BTreeMap::new(), restoration.versions(false)) {
				notes.push(unwritten(&e));
			}
			finished.map_err(|e| format!("{}, but: {e}", restoration.lines().join("; ")))?;
			notes.extend(restoration.lines());
		}
		Ok(notes)
	}

	pub fn json(&self) -> Value {
		json!({
			"interrupted": match &self.restoration {
				Some(restoration) if restoration.journal.undoing => "undo",
				Some(_) => "restore",
				None => "backup",
			},
			"broken": self.paused.broken,
			"backup": self.restoration.as_ref().map(|it| &it.journal.backup),
			"paths": self.restoration.as_ref().map(Restoration::paths),
			"stopped": self.units(),
		})
	}
}

/// The versions of the data could not be written down.
pub(crate) fn unwritten(e: &str) -> String {
	format!("the versions of the data could not be written down: {e}")
}

#[cfg(test)]
mod tests {
	use std::os::unix::fs::PermissionsExt;

	use super::*;
	use crate::data::{DIGEST, create_private};

	const STAGES: [&str; 6] = [
		"copied",
		"exchanged",
		"moved away",
		"restored",
		"half undone",
		"put aside",
	];

	/// A machine whose restoration was interrupted at `stage`, with `fresh`
	/// data where a service found none after a reboot.
	fn interrupted(
		dir: &Path,
		stage: &str,
		earlier: bool,
	) -> (Restoration, OsString, [PathBuf; 4]) {
		let places = Places {
			root: dir.join("root"),
			backups: dir.join("backups"),
		};
		let systemctl = dir.join("systemctl");
		fs::write(&systemctl, "#!/bin/sh\nexit 0\n").unwrap();
		fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o755)).unwrap();
		let path = places.physical(Path::new("/var/lib/app"));
		fs::create_dir_all(&path).unwrap();
		fs::write(path.join("db"), "backup").unwrap();
		create_private(&places.backups.join("b")).unwrap();
		let mode = places.backups.metadata().unwrap().mode();
		assert_eq!(mode & 0o077, 0, "only the owner reads backups");
		copy(&path, &places.backups.join("b/0")).unwrap();
		let copied = digest(&path, DIGEST).unwrap().0;
		fs::write(path.join("db"), "data").unwrap();
		let [new, old, undone] =
			["restore", "replaced", "undone"].map(|what| beside(&path, what, "1"));
		copy(&places.backups.join("b/0"), &new).unwrap();
		let mut step = Step {
			path: "/var/lib/app".into(),
			backup: "b".to_owned(),
			copy: Some("0".into()),
			digest: copied,
			format: DIGEST,
			exists: true,
			staged: true,
			inode: inode(&new),
			was: inode(&path),
			gone: false,
			undone: false,
		};
		let undoing = matches!(stage, "half undone" | "put aside");
		match stage {
			"exchanged" | "half undone" => {
				candidate::rename_with(&new, &path, libc::RENAME_EXCHANGE)
					.unwrap()
					.unwrap();
			}
			"moved away" => fs::rename(&path, &old).unwrap(),
			"restored" => {
				fs::rename(&path, &old).unwrap();
				fs::rename(&new, &path).unwrap();
			}
			"put aside" => {
				fs::rename(&path, &old).unwrap();
				fs::rename(&new, &undone).unwrap();
			}
			_ => {}
		}
		if earlier {
			step.was = None;
			step.backup = String::new();
		}
		let mut steps = vec![step.clone()];
		if earlier {
			// It took a path twice for two services, and made the copy again.
			steps.insert(
				0,
				Step {
					inode: Some(1),
					..step
				},
			);
		}
		let journal = Journal {
			version: VERSION,
			id: "1".to_owned(),
			backup: "b".to_owned(),
			target: None,
			stopped: BTreeSet::new(),
			units: BTreeSet::new(),
			steps,
			restored: BTreeMap::new(),
			replaced: BTreeMap::new(),
			exchanging: (!earlier).then_some(stage != "copied"),
			undoing,
			done: false,
		};
		Restoration::new(&places, &Tree::default(), journal)
			.save()
			.unwrap();
		let restoration = Restoration::last(&places, &Tree::default())
			.unwrap()
			.unwrap();
		(restoration, systemctl.into(), [path, new, old, undone])
	}

	fn db(path: &Path) -> Option<String> {
		fs::read_to_string(path.join("db")).ok()
	}

	#[test]
	fn an_interrupted_restoration_goes_on_or_back_from_anywhere() {
		for earlier in [false, true] {
			for stage in STAGES {
				for forward in [true, false] {
					let dir = tempfile::tempdir().unwrap();
					let (mut restoration, systemctl, [path, new, old, undone]) =
						interrupted(dir.path(), stage, earlier);
					if restoration.journal.undoing && forward {
						continue;
					}
					// A reboot started the service, which writes to what it
					// finds, or begins anew.
					let found = db(&path);
					fs::create_dir_all(&path).unwrap();
					let text = format!("{}, since", found.as_deref().unwrap_or("fresh"));
					fs::write(path.join("db"), &text).unwrap();
					let what = format!("{stage}, forward: {forward}, earlier: {earlier}");
					if forward {
						restoration.take().unwrap();
						restoration.stage().unwrap();
						let stopped = restoration.stop(systemctl, None).unwrap();
						restoration.exchange(&stopped).unwrap();
						let live = db(&path).unwrap();
						assert!(live.starts_with("backup"), "{what}: {live}");
						let kept: Vec<String> = Restoration::found(&old)
							.iter()
							.filter_map(|it| db(it))
							.collect();
						assert!(kept.iter().any(|it| it.starts_with("data")), "{what}");
						assert!(live == text || kept.contains(&text), "{what}: {kept:?}");
					} else {
						let back = restoration.back_with(&systemctl, None).unwrap();
						let live = db(&path).unwrap();
						assert!(live.starts_with("data"), "{what}: {live}");
						let kept: Vec<String> = Restoration::found(&undone)
							.iter()
							.filter_map(|it| db(it))
							.collect();
						assert!(live == text || kept.contains(&text), "{what}: {kept:?}");
						assert_eq!(back.kept.len(), kept.len(), "{what}");
						assert!(!exists(&old), "{what}");
					}
					assert!(!exists(&new), "{what}");
				}
			}
		}
	}

	#[test]
	fn a_copy_that_is_the_only_one_is_kept() {
		for (backup, kept) in [("backup", 0), ("damaged", 1)] {
			let dir = tempfile::tempdir().unwrap();
			let (mut restoration, systemctl, [path, _, _, undone]) =
				interrupted(dir.path(), "restored", false);
			fs::write(dir.path().join("backups/b/0/db"), backup).unwrap();
			restoration.back_with(&systemctl, None).unwrap();
			assert_eq!(db(&path).as_deref(), Some("data"));
			assert_eq!(Restoration::found(&undone).len(), kept);
		}
	}

	#[test]
	fn an_earlier_restoration_that_changed_nothing_is_recognised() {
		let dir = tempfile::tempdir().unwrap();
		let (mut restoration, _, [path, _, old, _]) = interrupted(dir.path(), "copied", true);
		// It took the copy for the data, and put it aside.
		fs::rename(beside(&path, "restore", "1"), &old).unwrap();
		restoration.journal.done = true;
		assert!(restoration.never_happened());
	}
}
