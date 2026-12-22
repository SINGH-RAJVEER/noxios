//! What a built system changes compared with the running one: packages and
//! versions, services, and disk space.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use nix_compat::store_path::StorePath;
use noxi_commands::user_env::DrvName;
use noxi_events::format_bytes;
use noxi_events::status::plural;
use noxi_store::Store;
use serde_json::{Value, json};

use crate::units::{self, Action, ActiveUnits, Comparison, Tree};

/// One package whose versions or size differ.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackageChange {
	pub name: String,
	/// The versions only the running system has, then those only the
	/// candidate has. A package without a version has an empty one.
	pub old: Vec<String>,
	pub new: Vec<String>,
	/// It is in both systems.
	pub kept: bool,
	pub size_difference: i64,
}

impl PackageChange {
	pub fn kind(&self) -> &'static str {
		match (self.kept, self.old.is_empty(), self.new.is_empty()) {
			(false, true, false) => "added",
			(false, false, true) => "removed",
			(true, true, true) => "resized",
			_ => "changed",
		}
	}

	fn text(&self) -> String {
		let versions = |versions: &[String]| {
			versions
				.iter()
				.map(|version| {
					if version.is_empty() {
						"(no version)"
					} else {
						version
					}
				})
				.collect::<Vec<_>>()
				.join(", ")
		};
		let detail = match self.kind() {
			"added" | "removed" => {
				let list = if self.old.is_empty() {
					&self.new
				} else {
					&self.old
				};
				if list.iter().all(String::is_empty) {
					String::new()
				} else {
					format!(" {}", versions(list))
				}
			}
			"resized" => " (same version)".to_owned(),
			_ => match (&self.old[..], &self.new[..]) {
				([], new) => format!(" {} added", versions(new)),
				(old, []) => format!(" {} removed", versions(old)),
				(old, new) => format!(" {} -> {}", versions(old), versions(new)),
			},
		};
		format!("{}{detail}, {}", self.name, signed(self.size_difference))
	}
}

/// The space the two systems take, in bytes of unpacked store paths.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Disk {
	/// Only the candidate refers to them.
	pub added: u64,
	/// Of those, what this operation put into the store.
	pub new_in_store: u64,
	/// Only the running system refers to them. Older generations may share
	/// them, and they stay until those are deleted and collected.
	pub released: u64,
}

impl Disk {
	pub fn net(&self) -> i64 {
		self.added as i64 - self.released as i64
	}
}

/// The differences between two systems.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Changes {
	pub running: PathBuf,
	pub candidate: PathBuf,
	pub packages: Vec<PackageChange>,
	/// Packages whose paths differ, but neither version nor, noticeably,
	/// size.
	pub rebuilt: Vec<String>,
	pub disk: Disk,
	/// The unit comparison, or why the systems have none.
	pub services: Result<Comparison, String>,
}

fn signed(bytes: i64) -> String {
	let sign = if bytes < 0 { "-" } else { "+" };
	format!("{sign}{}", format_bytes(bytes.unsigned_abs()))
}

/// `path` without the output it may end in, split into name and version.
fn package(path: &StorePath) -> DrvName {
	const OUTPUTS: [&str; 12] = [
		"bin", "dev", "lib", "man", "doc", "info", "data", "out", "debug", "devdoc", "static",
		"terminfo",
	];
	let name = path.name();
	let base = OUTPUTS
		.iter()
		.find_map(|output| name.strip_suffix(output)?.strip_suffix('-'))
		.unwrap_or(name);
	DrvName::new(base)
}

/// The paths of a closure by package name and version, with their sizes.
type Grouped = BTreeMap<String, BTreeMap<String, BTreeMap<StorePath, u64>>>;

impl Changes {
	/// Compare two systems in `store`. Paths registered since `started`, in
	/// seconds of the epoch, are the ones this operation added.
	pub fn between(
		store: &dyn Store,
		running: &Path,
		candidate: &Path,
		active: &ActiveUnits,
		started: i64,
	) -> Result<Self, String> {
		let parse = |path: &Path| {
			StorePath::from_absolute_path(path.as_os_str().as_encoded_bytes())
				.map_err(|_| format!("{} is not a store path", path.display()))
		};
		let (old_top, new_top) = (parse(running)?, parse(candidate)?);
		let closure = |top: &StorePath| {
			store
				.compute_closure(&BTreeSet::from([top.clone()]))
				.map_err(|e| e.to_string())
		};
		let (old, new) = (closure(&old_top)?, closure(&new_top)?);
		let mut disk = Disk::default();
		let mut group = |paths: &BTreeSet<StorePath>, other: &BTreeSet<StorePath>, is_new: bool| {
			let mut grouped = Grouped::new();
			for path in paths {
				let info = store
					.query_path_info(path)
					.map_err(|e| e.to_string())?
					.ok_or_else(|| format!("{} is not in the store", path.to_absolute_path()))?;
				if !other.contains(path) {
					if is_new {
						disk.added += info.nar_size;
						if info.registration_time >= started {
							disk.new_in_store += info.nar_size;
						}
					} else {
						disk.released += info.nar_size;
					}
				}
				let name = package(path);
				grouped
					.entry(name.name)
					.or_default()
					.entry(name.version)
					.or_default()
					.insert(path.clone(), info.nar_size);
			}
			Ok::<_, String>(grouped)
		};
		let (before, after) = (group(&old, &new, false)?, group(&new, &old, true)?);
		let (packages, rebuilt) = package_changes(&before, &after);
		let tree = store.local_store().map_or_else(Tree::default, |local| {
			Tree::new(
				nix_compat::store_path::store_dir(),
				local.config().real_store_dir.clone(),
			)
		});
		let services = units::compare(running, candidate, active, &tree)
			.map_err(|e| format!("the units of the two systems cannot be compared: {e}"));
		Ok(Changes {
			running: running.to_owned(),
			candidate: candidate.to_owned(),
			packages,
			rebuilt,
			disk,
			services,
		})
	}

	/// The changes in at most a few lines, for a status report.
	pub fn summary(&self) -> String {
		let mut lines = Vec::new();
		if self.running == self.candidate {
			return "nothing: this is the running system".to_owned();
		}
		let count = |kind: &str| {
			self.packages
				.iter()
				.filter(|package| package.kind() == kind)
				.count()
		};
		lines.push(format!(
			"{} added, {} removed, {} changed, {} rebuilt; disk {}",
			plural(count("added"), "package", "packages"),
			count("removed"),
			count("changed") + count("resized"),
			self.rebuilt.len(),
			signed(self.disk.net())
		));
		match &self.services {
			Ok(services) => {
				if let Some(reason) = &services.assumed {
					lines.push(format!(
						"which units run is not known ({reason}); if they do:"
					));
				}
				for action in Action::ALL {
					let units: Vec<&str> = services
						.units(action)
						.map(|effect| effect.unit.as_str())
						.collect();
					if !units.is_empty() {
						lines.push(format!("{}: {}", action.as_str(), units.join(", ")));
					}
				}
				if services.reboot_required {
					lines.push("the new init needs a reboot; no unit is changed before".to_owned());
				}
				if !services.unknown.is_empty() {
					lines.push(format!(
						"not known: {}",
						services
							.unknown
							.iter()
							.map(|unknown| unknown.subject.as_str())
							.collect::<Vec<_>>()
							.join(", ")
					));
				}
			}
			Err(reason) => lines.push(format!("services: not known, {reason}")),
		}
		lines.join("\n")
	}

	/// The changes in full, as lines of text.
	pub fn lines(&self) -> Vec<String> {
		let mut lines = Vec::new();
		if self.running == self.candidate {
			lines.push("Changes: none, this is the running system".to_owned());
			return lines;
		}
		lines.push(format!(
			"Packages:{}",
			if self.packages.is_empty() && self.rebuilt.is_empty() {
				" no change"
			} else {
				""
			}
		));
		for (kind, mark) in [
			("added", "+"),
			("removed", "-"),
			("changed", "~"),
			("resized", "~"),
		] {
			for change in self.packages.iter().filter(|change| change.kind() == kind) {
				lines.push(format!("  {mark} {}", change.text()));
			}
		}
		if !self.rebuilt.is_empty() {
			lines.push(format!(
				"  {} rebuilt at the same version: {}",
				plural(self.rebuilt.len(), "package", "packages"),
				self.rebuilt.join(", ")
			));
		}
		match &self.services {
			Ok(services) => lines.extend(service_lines(services)),
			Err(reason) => lines.push(format!("Services: not known, {reason}")),
		}
		lines.push(format!(
			"Disk: {} ({} added, of which {} are new in the store; {} are released once no generation needs them and garbage is collected)",
			signed(self.disk.net()),
			format_bytes(self.disk.added),
			format_bytes(self.disk.new_in_store),
			format_bytes(self.disk.released)
		));
		lines
	}

	pub fn json(&self) -> Value {
		let packages: Vec<Value> = self
			.packages
			.iter()
			.map(|package| {
				json!({
					"name": package.name,
					"kind": package.kind(),
					"old": package.old,
					"new": package.new,
					"size_difference": package.size_difference,
				})
			})
			.collect();
		json!({
			"running": self.running.to_string_lossy(),
			"candidate": self.candidate.to_string_lossy(),
			"packages": packages,
			"rebuilt": self.rebuilt,
			"services": self.services.as_ref().map(Comparison::json).ok(),
			"services_unknown": self.services.as_ref().err(),
			"disk": {
				"added": self.disk.added,
				"new_in_store": self.disk.new_in_store,
				"released": self.disk.released,
				"net": self.disk.net(),
			},
		})
	}
}

fn service_lines(services: &Comparison) -> Vec<String> {
	let mut lines = Vec::new();
	let quiet = services.effects.is_empty() && services.unknown.is_empty();
	lines.push(match &services.assumed {
		Some(reason) => format!(
			"Services: which units run is not known ({reason}); on a machine where all of them do:"
		),
		None if quiet => "Services: no change".to_owned(),
		None => "Services:".to_owned(),
	});
	let width = services
		.effects
		.iter()
		.map(|effect| effect.unit.len())
		.max()
		.unwrap_or(0);
	for effect in &services.effects {
		lines.push(format!(
			"  {:<7} {:<width$}  {}",
			effect.action.as_str(),
			effect.unit,
			effect.reason
		));
	}
	if services.manager_restarts {
		lines.push("  systemd itself is re-executed".to_owned());
	}
	if services.reboot_required {
		lines.push(
			"  the new init is incompatible with the running one: the system takes effect after a reboot"
				.to_owned(),
		);
	}
	for unknown in &services.unknown {
		lines.push(format!("  unknown {}: {}", unknown.subject, unknown.reason));
	}
	lines
}

fn package_changes(before: &Grouped, after: &Grouped) -> (Vec<PackageChange>, Vec<String>) {
	/// Differences below this are not worth a line, as in
	/// `nix store diff-closures`.
	const NOTICEABLE: u64 = 8 * 1024;
	let empty = BTreeMap::new();
	let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
	let (mut changes, mut rebuilt) = (Vec::new(), Vec::new());
	for name in names {
		let old = before.get(name).unwrap_or(&empty);
		let new = after.get(name).unwrap_or(&empty);
		if old == new {
			continue;
		}
		let size = |versions: &BTreeMap<String, BTreeMap<StorePath, u64>>| -> i64 {
			versions
				.values()
				.flat_map(BTreeMap::values)
				.map(|size| *size as i64)
				.sum()
		};
		let only = |a: &BTreeMap<String, _>, b: &BTreeMap<String, _>| -> Vec<String> {
			a.keys()
				.filter(|key| !b.contains_key(*key))
				.cloned()
				.collect()
		};
		let change = PackageChange {
			name: name.clone(),
			old: only(old, new),
			new: only(new, old),
			kept: !old.is_empty() && !new.is_empty(),
			size_difference: size(new) - size(old),
		};
		if change.kind() == "resized" && change.size_difference.unsigned_abs() < NOTICEABLE {
			rebuilt.push(name.clone());
		} else {
			changes.push(change);
		}
	}
	(changes, rebuilt)
}
