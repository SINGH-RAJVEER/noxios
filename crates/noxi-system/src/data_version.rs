//! Which version the data of a service has, and what that is known from.
//!
//! A system declares the version it writes. That is only the version of the
//! data while no other system used it, so the declaration of the running
//! system alone is no evidence:
//!
//! 1. A `schemaFile` decides alone. One that cannot be read leaves the
//!    version unknown.
//! 2. Otherwise noxi writes down which system it put in place, in which boot
//!    and behind which link ([`Seat`]). While both are the same, nothing
//!    else ran.
//! 3. When they are not, systems ran without noxi: one chosen in the boot
//!    menu, or one that `nixos-rebuild` or a reboot put in place. The
//!    systemd journal names them ([`ran_since`]), and their declarations are
//!    followed one after another ([`Kept::pass`]).
//! 4. Where the journal does not go back that far, every generation of the
//!    profile can have run.
//!
//! A system that writes a newer version is taken to convert what it finds,
//! as every upgrade does. One that writes an older version, and does not
//! declare to read the newer one, is not: the data keeps its version, and
//! can have been written to by a program that does not know it. Versions are
//! only compared for equality, so which one is the newer is told by the
//! generation of the profile that wrote it first. noxi remembers that order,
//! with the versions of systems that were only tried or are deleted.
//!
//! The result is a [`Version`]: the one the data should have, and all others
//! it can have. Data is incompatible with a system that does not read the
//! first, and compatible only with one that reads them all.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use noxi_store::profiles;
use serde::{Deserialize, Serialize};

use crate::data::{
	Declaration, Declarations, Places, create_private, declared_by, read_json, readable, write_json,
};
use crate::recovery;
use crate::units::Tree;

const KEPT: &str = "versions.json";
const VERSION: u32 = 1;
/// Environment variable naming the program that is asked for the journal.
const JOURNALCTL_ENV: &str = "NOXI_JOURNALCTL";

/// A version of data, which is only compared for equality.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum Schema {
	Number(i64),
	Text(String),
}

impl std::fmt::Display for Schema {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Schema::Number(number) => write!(f, "{number}"),
			Schema::Text(text) => f.write_str(text),
		}
	}
}

pub(crate) fn same(a: &Schema, b: &Schema) -> bool {
	a.to_string() == b.to_string()
}

/// What is known of the version the data of a service has.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Stored")]
pub(crate) struct Version {
	/// The version it should have; `None` when nothing says it.
	pub has: Option<Schema>,
	/// The versions it can have besides. `None` is one that nobody can name.
	pub besides: Vec<Option<Schema>>,
}

/// An earlier noxi wrote the version alone.
#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
	Whole {
		has: Option<Schema>,
		besides: Vec<Option<Schema>>,
	},
	Plain(Option<Schema>),
}

impl From<Stored> for Version {
	fn from(stored: Stored) -> Self {
		match stored {
			Stored::Whole { has, besides } => Version { has, besides },
			Stored::Plain(has) => Version {
				has,
				besides: Vec::new(),
			},
		}
	}
}

impl Version {
	pub fn certain(has: Option<Schema>) -> Self {
		Version {
			has,
			besides: Vec::new(),
		}
	}

	/// Whether `declaration` reads every version the data can have.
	pub fn is_read_by(&self, declaration: &Declaration) -> bool {
		std::iter::once(&self.has)
			.chain(&self.besides)
			.all(|version| {
				version
					.as_ref()
					.is_some_and(|version| declaration.reads(version))
			})
	}

	/// Why it is not certain, for the middle of a sentence.
	pub fn doubt(&self) -> Option<String> {
		(!self.besides.is_empty()).then(|| {
			let names: BTreeSet<String> = self
				.besides
				.iter()
				.map(|version| match version {
					Some(version) => format!("version {version}"),
					None => "another version".to_owned(),
				})
				.collect();
			format!(
				"it can have {} by now, because another system used it since or can have",
				names.into_iter().collect::<Vec<_>>().join(" or ")
			)
		})
	}

	pub fn also(&mut self, version: Option<Schema>) {
		let there = |other: &Option<Schema>| match (other, &version) {
			(Some(a), Some(b)) => same(a, b),
			(None, None) => true,
			_ => false,
		};
		if !there(&self.has) && !self.besides.iter().any(there) {
			self.besides.push(version);
		}
	}
}

/// How the running system came to run: the boot, and the link that was made
/// for it. Whatever puts another system in place makes another link.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Seat {
	boot: Option<String>,
	inode: u64,
	/// In nanoseconds since 1970.
	changed: u64,
}

/// When a link was made, in nanoseconds since 1970.
fn made(link: &Path) -> Option<u64> {
	let metadata = link.symlink_metadata().ok()?;
	u64::try_from(metadata.mtime())
		.ok()?
		.checked_mul(1_000_000_000)?
		.checked_add(u64::try_from(metadata.mtime_nsec()).ok()?)
}

impl Seat {
	fn of(current_system: &Path) -> Option<Self> {
		Some(Seat {
			boot: Some(recovery::boot_id()?),
			inode: current_system.symlink_metadata().ok()?.ino(),
			changed: made(current_system)?,
		})
	}
}

// The systemd journal.

/// The systems that were booted or activated since `since`, in nanoseconds
/// since 1970, oldest first. `None` when the journal does not tell: there is
/// none for this machine, it cannot be read, or it does not go back so far.
fn ran_since(current_system: &Path, since: u64) -> Option<Vec<PathBuf>> {
	let program: OsString = match std::env::var_os(JOURNALCTL_ENV).filter(|it| !it.is_empty()) {
		Some(program) => program,
		None if current_system == Path::new("/run/current-system") => "journalctl".into(),
		None => return None,
	};
	let ask = |arguments: &[&str]| -> Option<String> {
		let output = Command::new(&program)
			.args(["-q", "-a", "--no-pager", "-o", "json"])
			.args(arguments)
			.env("LC_ALL", "C")
			.output()
			.ok()?;
		// It exits with 1 when nothing matches.
		(output.status.success() || output.stdout.is_empty() && output.stderr.is_empty())
			.then(|| String::from_utf8_lossy(&output.stdout).into_owned())
	};
	// The oldest entries go first, so one from before says that all of them
	// are there. Only the kernel's show that this may read the system's.
	let seconds = since / 1_000_000_000;
	let before = ask(&[
		"-n",
		"1",
		"--output-fields=_BOOT_ID",
		&format!("--until=@{seconds}"),
		"_TRANSPORT=kernel",
	])?;
	entries(&before).next()?;
	let text = ask(&[
		"--output-fields=MESSAGE,_BOOT_ID,_TRANSPORT",
		&format!("--since=@{seconds}"),
		"--grep=^(Kernel command line: |switching to system configuration )",
		"_TRANSPORT=kernel",
		"PRIORITY=5",
		"+",
		"SYSLOG_IDENTIFIER=nixos",
	])?;
	systems(&text, since, recovery::boot_id().as_deref())
}

fn entries(text: &str) -> impl Iterator<Item = serde_json::Value> + '_ {
	text.lines()
		.filter_map(|line| serde_json::from_str(line).ok())
}

/// The systems that the entries name. `None` when the present boot began
/// after `since` and is not among them: then others can be missing, too.
fn systems(text: &str, since: u64, boot: Option<&str>) -> Option<Vec<PathBuf>> {
	let plain = |id: &str| id.replace('-', "");
	let (mut found, mut booted) = (Vec::new(), BTreeSet::new());
	for entry in entries(text) {
		let field = |name: &str| entry.get(name).and_then(serde_json::Value::as_str);
		let (Some(message), Some(time)) = (
			field("MESSAGE"),
			field("__REALTIME_TIMESTAMP").and_then(|time| time.parse::<u64>().ok()),
		) else {
			continue;
		};
		if time.saturating_mul(1000) <= since {
			continue;
		}
		if let Some(line) = message.strip_prefix("Kernel command line: ") {
			booted.insert(plain(field("_BOOT_ID").unwrap_or_default()));
			// The last one counts, as it does for the kernel.
			let init = line
				.split_whitespace()
				.filter_map(|word| word.strip_prefix("init="))
				.next_back()?;
			found.push(PathBuf::from(init).parent()?.to_owned());
		} else if let Some(system) = message.strip_prefix("switching to system configuration ") {
			found.push(PathBuf::from(OsString::from_vec(system.trim().into())));
		}
	}
	let uptime = fs::read_to_string("/proc/stat").ok().and_then(|text| {
		text.lines()
			.find_map(|line| line.strip_prefix("btime ")?.trim().parse::<u64>().ok())
	});
	let rebooted = uptime.is_none_or(|began| began.saturating_mul(1_000_000_000) > since);
	if rebooted && !boot.is_some_and(|boot| booted.contains(&plain(boot))) {
		return None;
	}
	found.dedup();
	Some(found)
}

// What is known.

/// What `versions.json` has: the system noxi saw last, and the services
/// whose data has another version than that system declares, or can have.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Kept {
	version: u32,
	/// The system that ran when this was written.
	system: PathBuf,
	#[serde(default)]
	seat: Option<Seat>,
	/// The version by service; `None` when it is not known.
	services: BTreeMap<String, Option<Schema>>,
	/// The versions the data can have besides.
	#[serde(default)]
	besides: BTreeMap<String, Vec<Option<Schema>>>,
	/// What `system` declares to write, for when it is deleted.
	#[serde(default)]
	wrote: BTreeMap<String, Schema>,
	/// The versions that were seen, in the order they appeared.
	#[serde(default)]
	order: Order,
}

/// The versions of each service in the order the generations of the profile
/// wrote them first.
type Order = BTreeMap<String, Vec<Schema>>;

/// Where a version comes in that order. One that is not in it is newer than
/// all of them.
fn position(order: &Order, name: &str, schema: &Schema) -> usize {
	order
		.get(name)
		.and_then(|all| all.iter().position(|one| same(one, schema)))
		.unwrap_or(usize::MAX)
}

/// These declarations come next: a version that was not there is the newest.
fn learn(order: &mut Order, declarations: &Declarations) {
	for (name, declaration) in declarations {
		if let Some(schema) = &declaration.schema
			&& position(order, name, schema) == usize::MAX
		{
			order.entry(name.clone()).or_default().push(schema.clone());
		}
	}
}

/// Whether the system with this declaration makes data of `version` its own:
/// it declares to read whatever the data can be, or writes a newer version.
fn converts(order: &Order, name: &str, version: &Version, declaration: &Declaration) -> bool {
	let Some(own) = &declaration.schema else {
		return false;
	};
	let at = position(order, name, own);
	std::iter::once(&version.has)
		.chain(&version.besides)
		.all(|schema| match schema {
			Some(schema) => {
				same(schema, own) || declaration.reads(schema) || position(order, name, schema) < at
			}
			// Nothing writes a newer version than this one.
			None => order
				.get(name)
				.is_none_or(|all| at.saturating_add(1) >= all.len()),
		})
}

impl Kept {
	fn of(&self, name: &str, declaration: Option<&Declaration>) -> Version {
		let own = declaration.and_then(|it| it.schema.clone());
		let mut version = match self.services.get(name) {
			None => Version::certain(own.clone()),
			Some(has) => Version::certain(has.clone()),
		};
		if version.has.is_some() {
			for other in self.besides.get(name).into_iter().flatten() {
				version.also(other.clone());
			}
			if self.services.contains_key(name) {
				// The running system has used it, and writes this.
				version.also(own);
			}
		}
		version
	}

	/// The system with this declaration runs with data of `version` now.
	fn put(
		&mut self,
		order: &Order,
		name: &str,
		mut version: Version,
		declaration: Option<&Declaration>,
	) {
		self.services.remove(name);
		self.besides.remove(name);
		if declaration.is_some_and(|it| converts(order, name, &version, it)) {
			return;
		}
		if declaration.is_none_or(|it| it.schema.is_none()) {
			if version.has.is_none() {
				// Nothing would be taken for the version.
				return;
			}
			// Whatever uses it now, nobody declares what it writes.
			version.also(None);
		}
		self.services.insert(name.to_owned(), version.has);
		if !version.besides.is_empty() {
			self.besides.insert(name.to_owned(), version.besides);
		}
	}

	/// The system `to` ran after `self.system`.
	fn pass(
		&mut self,
		order: &Order,
		was: &Declarations,
		to: &Path,
		will: &Declarations,
		looked_at: &BTreeMap<String, Version>,
	) {
		let names: BTreeSet<String> = was
			.keys()
			.chain(self.services.keys())
			.chain(self.besides.keys())
			.chain(looked_at.keys())
			.cloned()
			.collect();
		for name in names {
			let version = match looked_at.get(&name) {
				Some(version) => version.clone(),
				None if !was.contains_key(&name) && !self.services.contains_key(&name) => continue,
				None => self.of(&name, was.get(&name)),
			};
			let again = self.system == to && !looked_at.contains_key(&name);
			if !again {
				self.put(order, &name, version, will.get(&name));
			}
		}
		to.clone_into(&mut self.system);
	}
}

/// What is known about the data under the system that runs.
#[derive(Clone, Debug)]
pub(crate) struct Known {
	places: Places,
	current_system: PathBuf,
	tree: Tree,
	order: Order,
	/// The running system's declarations.
	declared: Declarations,
	kept: Result<Kept, String>,
	/// What the file has.
	written: Option<Kept>,
}

impl Known {
	/// Look at it. This has to be done before a system is activated: what
	/// ran until then cannot be told afterwards.
	pub fn look(places: &Places, current_system: &Path, profile: &Path, tree: &Tree) -> Self {
		let running = fs::read_link(current_system).unwrap_or_default();
		let declared = |system: &Path| {
			declared_by(system, tree).map_or_else(|_| Declarations::new(), |(found, _)| found)
		};
		let mut known = Known {
			places: places.clone(),
			current_system: current_system.to_owned(),
			tree: tree.clone(),
			order: Order::new(),
			declared: declared(&running),
			kept: Ok(Kept::default()),
			written: None,
		};
		let there = if running.as_os_str().is_empty() {
			Ok(())
		} else {
			readable(&running, tree)
		};
		match there.and_then(|()| read_json::<Kept>(&places.backups.join(KEPT))) {
			Ok(written) => known.written = written,
			Err(reason) => {
				known.kept = Err(reason);
				return known;
			}
		}
		let last = known.written.clone();
		let was = last.as_ref().map_or_else(Declarations::new, |last| {
			if tree.exists(&last.system) {
				declared(&last.system)
			} else {
				last.wrote
					.iter()
					.map(|(name, schema)| (name.clone(), Declaration::writes(schema.clone())))
					.collect()
			}
		});
		let versioned = |all: &Declarations| {
			all.values()
				.any(|it| it.schema.is_some() && it.schema_file.is_none())
		};
		let matters = versioned(&known.declared)
			|| versioned(&was)
			|| last.as_ref().is_some_and(|last| !last.services.is_empty());
		let seat = Seat::of(current_system);
		let kept = Kept {
			version: VERSION,
			system: running.clone(),
			seat: seat.clone(),
			..last.clone().unwrap_or_default()
		};
		if !matters {
			known.kept = Ok(kept);
			return known;
		}
		if let Some(last) = &last {
			known.order.clone_from(&last.order);
		}
		let generations = generations(profile, &declared, &mut known.order);
		if last
			.as_ref()
			.is_some_and(|last| last.system == running && last.seat.is_some() && last.seat == seat)
		{
			known.kept = Ok(kept);
			return known;
		}
		// Generations with a version that the running system does not make
		// its own, if one of them ran.
		let others: Vec<(&String, &Schema, u64)> = generations
			.iter()
			.flat_map(|(made, theirs)| {
				theirs
					.iter()
					.filter_map(|(name, it)| Some((name, it.schema.as_ref()?, *made)))
			})
			.filter(|(name, schema, _)| {
				known.declared.get(*name).is_some_and(|own| {
					let version = Version::certain(Some((*schema).clone()));
					own.schema_file.is_none() && !converts(&known.order, name, &version, own)
				})
			})
			.collect();
		let since = match &last {
			Some(last) => last.seat.as_ref().map(|seat| seat.changed),
			// Nothing was written down. They cannot have run before they
			// were made.
			None => others.iter().map(|(_, _, made)| *made).min(),
		};
		// Where to begin.
		let mut state = Kept {
			version: VERSION,
			..last.clone().unwrap_or_else(|| Kept {
				system: running.clone(),
				..Kept::default()
			})
		};
		let ran = since.and_then(|since| ran_since(current_system, since));
		let complete = ran.is_some() || since.is_none() && last.is_none();
		let mut before = if last.is_some() {
			was
		} else {
			known.declared.clone()
		};
		learn(&mut known.order, &before);
		for system in ran.into_iter().flatten().chain([running.clone()]) {
			let theirs = declared(&system);
			learn(&mut known.order, &theirs);
			if tree.exists(&system) {
				state.pass(&known.order, &before, &system, &theirs, &BTreeMap::new());
			} else {
				// Deleted since. What it wrote cannot be told.
				let names: Vec<String> = before.keys().cloned().collect();
				for name in names {
					let mut version = state.of(&name, before.get(&name));
					version.also(None);
					state.besides.insert(name, version.besides);
				}
				continue;
			}
			before = theirs;
		}
		if !complete {
			for (name, schema, _) in others {
				if !state.services.contains_key(name) {
					let mut version = state.of(name, known.declared.get(name));
					version.also(Some(schema.clone()));
					state.besides.insert(name.clone(), version.besides);
				}
			}
		}
		state.seat = seat;
		known.kept = Ok(state);
		known
	}

	/// The version the data of a service has. It is an error, and nothing is
	/// put in its place, when a file that is declared to say it does not.
	pub fn version(
		&self,
		name: &str,
		now: Option<&Declaration>,
		then: Option<&Declaration>,
	) -> Result<Version, String> {
		let files: BTreeSet<&PathBuf> = [now, then]
			.into_iter()
			.flatten()
			.filter_map(|declaration| declaration.schema_file.as_ref())
			.collect();
		let mut found: Option<(Schema, &PathBuf)> = None;
		for file in files {
			let text = fs::read_to_string(self.places.physical(file)).map_err(|e| {
				format!(
					"{} is to say which version the data has, and cannot be read: {e}",
					file.display()
				)
			})?;
			let schema = Schema::Text(text.trim().to_owned());
			if text.trim().is_empty() {
				return Err(format!(
					"{} is to say which version the data has, and is empty",
					file.display()
				));
			}
			if let Some((other, first)) = &found
				&& !same(other, &schema)
			{
				return Err(format!(
					"{} says that the data has version {other}, and {} that it has {schema}",
					first.display(),
					file.display()
				));
			}
			found = Some((schema, file));
		}
		if let Some((schema, _)) = found {
			return Ok(Version::certain(Some(schema)));
		}
		let kept = self.kept.as_ref().map_err(Clone::clone)?;
		if kept.services.get(name).is_some_and(Option::is_none) {
			return Err(
				"it was kept over an earlier rollback, and nothing says which version it has"
					.to_owned(),
			);
		}
		Ok(kept.of(name, now))
	}

	/// The system that was running is another one now, or runs with other
	/// data. Write down what that means. `kept` has what was found out about
	/// the data before, and `placed` what is known of data that was put in
	/// place. That has not been converted yet, so it can still have the version
	/// it had, until the next activation.
	pub fn runs(
		&self,
		kept: &BTreeMap<String, Version>,
		placed: &BTreeMap<String, Version>,
	) -> Result<(), String> {
		let mut looked_at = kept.clone();
		looked_at.extend(placed.clone());
		let running = fs::read_link(&self.current_system)
			.map_err(|e| format!("cannot read {}: {e}", self.current_system.display()))?;
		readable(&running, &self.tree)?;
		let mut kept = self.kept.clone()?;
		let (will, _) = declared_by(&running, &self.tree)?;
		if self.declared.is_empty() && will.is_empty() && self.written.is_none() {
			return Ok(());
		}
		// What is activated now comes last, unless an earlier generation wrote
		// the same version.
		let mut order = self.order.clone();
		learn(&mut order, &self.declared);
		learn(&mut order, &will);
		kept.pass(&order, &self.declared, &running, &will, &looked_at);
		for (name, version) in placed {
			let Some(declaration) = will.get(name) else {
				continue;
			};
			if kept.services.contains_key(name) {
				continue;
			}
			let mut own = kept.of(name, Some(declaration));
			for other in std::iter::once(&version.has).chain(&version.besides) {
				own.also(other.clone());
			}
			if own.has.is_some() && !own.besides.is_empty() {
				kept.besides.insert(name.clone(), own.besides);
			}
		}
		kept.order = order;
		kept.seat = Seat::of(&self.current_system);
		kept.wrote = will
			.iter()
			.filter_map(|(name, declaration)| Some((name.clone(), declaration.schema.clone()?)))
			.collect();
		// It can have been written since it was looked at.
		let path = self.places.backups.join(KEPT);
		if read_json::<Kept>(&path).is_ok_and(|written| written.as_ref() == Some(&kept)) {
			return Ok(());
		}
		create_private(&self.places.backups)?;
		write_json(&path, &kept)
	}
}

/// What the generations of the profile declare, with the time each was made.
/// Versions that were not seen before come after the others in `order`.
fn generations(
	profile: &Path,
	declared: &dyn Fn(&Path) -> Declarations,
	order: &mut Order,
) -> Vec<(u64, Declarations)> {
	let mut all = Vec::new();
	let (generations, _) = profiles::find_generations(profile).unwrap_or_default();
	for generation in generations {
		let Ok(system) = fs::read_link(&generation.path) else {
			continue;
		};
		let theirs = declared(&system);
		learn(order, &theirs);
		all.push((made(&generation.path).unwrap_or(0), theirs));
	}
	all
}

#[cfg(test)]
mod tests {
	use super::*;

	fn declares(schema: i64, reads: Option<&[i64]>) -> Declaration {
		Declaration {
			reads: reads.map(|all| all.iter().map(|one| Schema::Number(*one)).collect()),
			..Declaration::writes(Schema::Number(schema))
		}
	}

	#[test]
	fn a_newer_system_converts_what_it_finds_and_an_older_one_does_not() {
		let order = Order::from([("app".to_owned(), [1, 2, 3].map(Schema::Number).to_vec())]);
		let has = |version: i64| Version::certain(Some(Schema::Number(version)));
		let converts = |version: &Version, declaration: &Declaration| {
			super::converts(&order, "app", version, declaration)
		};
		assert!(converts(&has(1), &declares(2, None)));
		assert!(converts(&has(1), &declares(3, Some(&[3]))));
		assert!(!converts(&has(2), &declares(1, None)));
		assert!(converts(&has(2), &declares(1, Some(&[1, 2]))));
		// One that no generation has is newer than all.
		assert!(!converts(&has(9), &declares(3, None)));
		let mut unsure = has(1);
		unsure.also(Some(Schema::Number(3)));
		assert!(!converts(&unsure, &declares(2, None)));
		// Nobody can say what it has, and only the newest is newer than that.
		assert!(!converts(&Version::default(), &declares(2, None)));
		assert!(converts(&Version::default(), &declares(3, None)));
	}

	#[test]
	fn the_journal_is_only_evidence_when_it_has_the_present_boot() {
		let entry = |time: u64, boot: &str, message: &str| {
			serde_json::json!({
				"MESSAGE": message,
				"_BOOT_ID": boot,
				"__REALTIME_TIMESTAMP": time.to_string(),
			})
			.to_string()
		};
		let text = [
			entry(5, "a", "Kernel command line: init=/s/old/init"),
			entry(
				20,
				"b",
				"Kernel command line: init=/s/one/init quiet init=/s/two/init",
			),
			entry(30, "b", "switching to system configuration /s/three"),
			entry(
				31,
				"b",
				"finished switching to system configuration /s/three",
			),
			entry(40, "cc", "Kernel command line: root=fstab init=/s/two/init"),
		]
		.join("\n");
		let found = systems(&text, 10_000, Some("c-c")).unwrap();
		assert_eq!(found, ["/s/two", "/s/three", "/s/two"].map(PathBuf::from));
		assert_eq!(systems(&text, 10_000, Some("d")), None);
		assert_eq!(systems("", 10_000, Some("d")), None);
	}

	#[test]
	fn what_an_earlier_noxi_wrote_is_read() {
		for (text, has) in [
			("2", Some(Schema::Number(2))),
			("\"x\"", Some(Schema::Text("x".to_owned()))),
			("null", None),
		] {
			let version: Version = serde_json::from_str(text).unwrap();
			assert_eq!(version, Version::certain(has));
		}
		let mut version = Version::certain(Some(Schema::Number(2)));
		version.also(None);
		let text = serde_json::to_string(&version).unwrap();
		assert_eq!(serde_json::from_str::<Version>(&text).unwrap(), version);
	}
}
