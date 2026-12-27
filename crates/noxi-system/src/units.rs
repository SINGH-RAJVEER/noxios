//! What activating a system would do to the running services.
//!
//! [`compare`] reads the unit files of the running system and of a built
//! one and applies the rules of NixOS's own `switch-to-configuration`: which
//! differences restart a unit, which only reload it, and what
//! `restartIfChanged`, `reloadIfChanged`, `stopIfChanged`, reload triggers
//! and socket activation change about that. Nothing is activated and no
//! unit is touched. What cannot be known before activation is listed in
//! [`Comparison::unknown`] instead of being guessed.
//!
//! The rules follow `switch-to-configuration-ng` of the nixpkgs revision
//! named in `docs/system-commands.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

/// Where unit files are, below a system's toplevel.
pub(crate) const SYSTEM_UNITS: &str = "etc/systemd/system";
const USER_UNITS: &str = "etc/systemd/user";
/// The directory the units NixOS manages are loaded from.
pub(crate) const FRAGMENTS: &str = "/etc/systemd/system";

/// Resolves the symbolic links of systems whose store is not at its own
/// path, as with `local?root=DIR`.
#[derive(Clone, Debug)]
pub struct Tree {
	store: PathBuf,
	real: PathBuf,
}

impl Default for Tree {
	fn default() -> Self {
		Tree::new("/nix/store", "/nix/store")
	}
}

impl Tree {
	/// The paths below `store` are really below `real`.
	pub fn new(store: impl Into<PathBuf>, real: impl Into<PathBuf>) -> Self {
		Tree {
			store: store.into(),
			real: real.into(),
		}
	}

	/// Where a logical path is.
	pub fn physical(&self, path: &Path) -> PathBuf {
		match path.strip_prefix(&self.store) {
			Ok(rest) => self.real.join(rest),
			Err(_) => path.to_owned(),
		}
	}

	/// The path a physical one stands for.
	pub fn logical(&self, path: &Path) -> PathBuf {
		match path.strip_prefix(&self.real) {
			Ok(rest) => self.store.join(rest),
			Err(_) => path.to_owned(),
		}
	}

	/// Follow every symbolic link in `path`, like [`Path::canonicalize`].
	pub fn resolve(&self, path: &Path) -> io::Result<PathBuf> {
		if self.store == self.real {
			return path.canonicalize();
		}
		let mut left: Vec<OsString> = Vec::new();
		let push = |left: &mut Vec<OsString>, path: &Path| {
			left.extend(
				path.components()
					.rev()
					.filter(|part| !matches!(part, Component::RootDir | Component::CurDir))
					.map(|part| part.as_os_str().to_owned()),
			);
		};
		push(&mut left, &self.physical(path));
		let mut done = PathBuf::from("/");
		let mut links = 0;
		while let Some(part) = left.pop() {
			if part == ".." {
				done.pop();
				continue;
			}
			let next = done.join(&part);
			if !next.symlink_metadata()?.file_type().is_symlink() {
				done = next;
				continue;
			}
			links += 1;
			if links > 40 {
				return Err(io::Error::other(format!(
					"too many symbolic links in {}",
					path.display()
				)));
			}
			let target = next.read_link()?;
			if target.is_absolute() {
				done = PathBuf::from("/");
				push(&mut left, &self.physical(&target));
			} else {
				push(&mut left, &target);
			}
		}
		Ok(done)
	}

	pub fn exists(&self, path: &Path) -> bool {
		self.resolve(path).is_ok()
	}

	pub fn read(&self, path: &Path) -> io::Result<String> {
		let bytes = std::fs::read(self.resolve(path)?)?;
		Ok(String::from_utf8_lossy(&bytes).into_owned())
	}

	/// The names in a directory, sorted; none when it does not exist.
	pub fn names(&self, dir: &Path) -> io::Result<Vec<String>> {
		let dir = match self.resolve(dir) {
			Ok(dir) => dir,
			Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
			Err(e) => return Err(e),
		};
		let mut names = Vec::new();
		for entry in std::fs::read_dir(dir)? {
			if let Ok(name) = entry?.file_name().into_string() {
				names.push(name);
			}
		}
		names.sort();
		Ok(names)
	}
}

// The running units.

/// One loaded unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveUnit {
	/// `active`, `activating`, `failed` and so on, never `inactive`.
	pub state: String,
	/// The file it was loaded from.
	pub fragment: String,
}

/// The units that are not inactive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActiveUnits {
	Known(BTreeMap<String, ActiveUnit>),
	/// They could not be read, for this reason. A comparison then treats
	/// every unit of the running system as active and says so.
	Unknown(String),
}

/// The program that knows the units of the machine whose running system is
/// `current`: `systemctl`, or the one in `NOXI_SYSTEMCTL`. The units are
/// those of this machine, so for a system it does not run there is none.
pub(crate) fn service_manager(current: &Path) -> Result<OsString, String> {
	match std::env::var_os("NOXI_SYSTEMCTL").filter(|program| !program.is_empty()) {
		Some(program) => Ok(program),
		None if current == Path::new("/run/current-system") => Ok("systemctl".into()),
		None => Err(format!(
			"{} is not this machine's running system",
			current.display()
		)),
	}
}

impl ActiveUnits {
	/// Ask the service manager.
	pub fn read(current: &Path) -> Self {
		match service_manager(current) {
			Ok(program) => ActiveUnits::ask(&program),
			Err(reason) => ActiveUnits::Unknown(reason),
		}
	}

	fn ask(program: &OsString) -> Self {
		let output = Command::new(program)
			.args(["show", "*", "--no-pager"])
			.args(["-p", "Id,ActiveState,FragmentPath,Following"])
			.env("LC_ALL", "C")
			.output();
		match output {
			Ok(output) if output.status.success() => {
				ActiveUnits::Known(parse_show(&String::from_utf8_lossy(&output.stdout)))
			}
			Ok(output) => ActiveUnits::Unknown(format!(
				"{} {}: {}",
				program.display(),
				output.status,
				String::from_utf8_lossy(&output.stderr).trim()
			)),
			Err(e) => ActiveUnits::Unknown(format!("cannot run {}: {e}", program.display())),
		}
	}
}

/// Parse the blocks of `systemctl show`.
fn parse_show(text: &str) -> BTreeMap<String, ActiveUnit> {
	let mut units = BTreeMap::new();
	for block in text.split("\n\n") {
		let get = |key: &str| {
			block
				.lines()
				.find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
				.unwrap_or_default()
		};
		if !get("Id").is_empty() && get("Following").is_empty() && get("ActiveState") != "inactive"
		{
			units.insert(
				get("Id").to_owned(),
				ActiveUnit {
					state: get("ActiveState").to_owned(),
					fragment: get("FragmentPath").to_owned(),
				},
			);
		}
	}
	units
}

// Unit files.

type Section = BTreeMap<String, Vec<String>>;

/// A unit file with its drop-ins: every value of every key of every
/// section but `[Install]`, which activation does not consider.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnitFile {
	sections: BTreeMap<String, Section>,
}

impl UnitFile {
	fn parse(&mut self, text: &str) {
		let mut section: Option<String> = None;
		// The key a line ending in a backslash continues.
		let mut open: Option<String> = None;
		for line in text.lines() {
			if let Some(key) = open.take() {
				if line.ends_with('\\') {
					open = Some(key.clone());
				}
				if let Some(value) = section
					.as_ref()
					.and_then(|name| self.sections.get_mut(name)?.get_mut(&key)?.last_mut())
				{
					value.push('\n');
					value.push_str(line);
				}
				continue;
			}
			let line = line.trim();
			if line.is_empty() || line.starts_with(['#', ';']) {
				continue;
			}
			if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
				section = (name != "Install").then(|| {
					self.sections.entry(name.to_owned()).or_default();
					name.to_owned()
				});
				continue;
			}
			let (Some(name), Some((key, value))) = (&section, line.split_once('=')) else {
				continue;
			};
			let (key, value) = (key.trim(), value.trim());
			let values = self
				.sections
				.entry(name.clone())
				.or_default()
				.entry(key.to_owned())
				.or_default();
			if value.is_empty() {
				// An empty value drops the earlier ones.
				values.clear();
				continue;
			}
			let bare = ['"', '\'']
				.iter()
				.find_map(|quote| value.strip_prefix(*quote)?.strip_suffix(*quote))
				.unwrap_or(value);
			values.push(bare.to_owned());
			if value.ends_with('\\') {
				open = Some(key.to_owned());
			}
		}
	}

	/// The unit file at `base` with its drop-ins, and those of `unit` when
	/// that is an instance of the template `base`.
	pub(crate) fn read(tree: &Tree, unit: &Path, base: &Path) -> io::Result<Self> {
		let mut file = UnitFile::default();
		file.parse(&tree.read(base)?);
		let mut dirs = vec![base];
		if unit != base {
			dirs.push(unit);
		}
		for dir in dirs {
			for dropin in dropins(tree, dir)? {
				file.parse(&tree.read(&dropin)?);
			}
		}
		Ok(file)
	}

	fn flag(&self, section: &str, key: &str, default: bool) -> bool {
		self.sections
			.get(section)
			.and_then(|section| section.get(key)?.last())
			.map_or(default, |value| {
				matches!(value.as_str(), "1" | "yes" | "true" | "on")
			})
	}

	/// The words of a list-valued key.
	pub(crate) fn words(&self, section: &str, key: &str) -> Vec<String> {
		self.sections
			.get(section)
			.and_then(|section| section.get(key))
			.into_iter()
			.flatten()
			.flat_map(|value| value.split_whitespace())
			.map(str::to_owned)
			.collect()
	}

	/// The keys, as `Section.Key`, whose values differ from `other`'s.
	fn changed_keys(&self, other: &UnitFile) -> Vec<String> {
		let keys = |file: &UnitFile| -> BTreeSet<(String, String)> {
			file.sections
				.iter()
				.flat_map(|(name, section)| section.keys().map(|key| (name.clone(), key.clone())))
				.collect()
		};
		let get = |file: &UnitFile, name: &str, key: &str| {
			file.sections
				.get(name)
				.and_then(|section| section.get(key).cloned())
		};
		keys(self)
			.union(&keys(other))
			.filter(|(name, key)| get(self, name, key) != get(other, name, key))
			.map(|(name, key)| format!("{name}.{key}"))
			.collect()
	}
}

/// `<unit>.d/*.conf`.
fn dropins(tree: &Tree, unit: &Path) -> io::Result<Vec<PathBuf>> {
	let mut dir = unit.as_os_str().to_owned();
	dir.push(".d");
	let dir = PathBuf::from(dir);
	Ok(tree
		.names(&dir)?
		.into_iter()
		.filter(|name| name.ends_with(".conf") && !name.starts_with('.'))
		.map(|name| dir.join(name))
		.collect())
}

/// What a difference between two unit files asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Difference {
	None,
	Reload,
	Restart,
}

/// Keys of `[Unit]` whose change does not concern the running unit.
const IGNORED_KEYS: [&str; 13] = [
	"X-Reload-Triggers",
	"Description",
	"Documentation",
	"OnFailure",
	"OnSuccess",
	"OnFailureJobMode",
	"IgnoreOnIsolate",
	"StopWhenUnneeded",
	"RefuseManualStart",
	"RefuseManualStop",
	"AllowIsolate",
	"CollectMode",
	"SourcePath",
];

fn difference(old: &UnitFile, new: &UnitFile) -> Difference {
	let empty = Section::new();
	let mut result = Difference::None;
	for (name, before) in &old.sections {
		let after = new.sections.get(name);
		for (key, value) in before {
			let ignored = name == "Unit" && IGNORED_KEYS.contains(&key.as_str());
			match after.and_then(|after| after.get(key)) {
				Some(new) if new == value => {}
				Some(_) if name == "Unit" && key == "X-Reload-Triggers" => {
					result = Difference::Reload;
				}
				Some(_) if ignored => {}
				Some(_)
					if (name == "Service" && key == "ExecReload")
						|| (name == "Mount" && key == "Options") =>
				{
					result = Difference::Reload;
				}
				// Without `ExecReload` the new unit cannot be reloaded, and
				// the running process is unaffected.
				None if ignored || (name == "Service" && key == "ExecReload") => {}
				_ => return Difference::Restart,
			}
		}
		// A section other than these that disappears counts even when empty.
		if after.is_none() && name != "Unit" && !(name == "Service" && before.len() == 1) {
			return Difference::Restart;
		}
	}
	let added: Vec<&String> = new
		.sections
		.keys()
		.filter(|name| !old.sections.contains_key(*name))
		.collect();
	if added.len() > 1
		|| added
			.first()
			.is_some_and(|name| !matches!(name.as_str(), "Unit" | "Service"))
	{
		return Difference::Restart;
	}
	for (name, after) in &new.sections {
		let before = old.sections.get(name).unwrap_or(&empty);
		let new_keys: Vec<&str> = after
			.keys()
			.filter(|key| !before.contains_key(*key))
			.map(String::as_str)
			.collect();
		match name.as_str() {
			"Unit" => {
				for key in new_keys {
					if key == "X-Reload-Triggers" {
						result = Difference::Reload;
					} else if !IGNORED_KEYS.contains(&key) {
						return Difference::Restart;
					}
				}
			}
			"Service" if new_keys == ["ExecReload"] => result = Difference::Reload,
			"Service" if added.contains(&name) => return Difference::Restart,
			_ if new_keys.is_empty() => {}
			_ => return Difference::Restart,
		}
	}
	result
}

// The comparison.

/// What happens to a unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Action {
	Stop,
	Restart,
	Reload,
	Start,
	/// It changed, but keeps running as it is.
	Keep,
}

impl Action {
	pub const ALL: [Action; 5] = [
		Action::Stop,
		Action::Restart,
		Action::Reload,
		Action::Start,
		Action::Keep,
	];

	pub fn as_str(self) -> &'static str {
		match self {
			Action::Stop => "stop",
			Action::Restart => "restart",
			Action::Reload => "reload",
			Action::Start => "start",
			Action::Keep => "keep",
		}
	}
}

/// What activation does to one unit, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Effect {
	pub unit: String,
	pub action: Action,
	pub reason: String,
	/// The keys that differ, such as `Service.ExecStart`.
	pub changed: Vec<String>,
}

/// Something activation may do that cannot be told in advance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unknown {
	pub subject: String,
	pub reason: String,
}

/// The effect of activating a system on the running one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Comparison {
	/// Sorted by action, then by unit.
	pub effects: Vec<Effect>,
	pub unknown: Vec<Unknown>,
	/// Why the running units are not known. The effects are then those on
	/// a machine where every unit of the running system is active.
	pub assumed: Option<String>,
	/// The service manager re-executes itself.
	pub manager_restarts: bool,
	/// The new system cannot be switched to: its init is incompatible with
	/// the running one, and it takes effect at the next boot.
	pub reboot_required: bool,
}

impl Comparison {
	pub fn units(&self, action: Action) -> impl Iterator<Item = &Effect> {
		self.effects
			.iter()
			.filter(move |effect| effect.action == action)
	}

	pub fn json(&self) -> Value {
		let effects: Vec<Value> = self
			.effects
			.iter()
			.map(|effect| {
				json!({
					"unit": effect.unit,
					"action": effect.action.as_str(),
					"reason": effect.reason,
					"changed": effect.changed,
				})
			})
			.collect();
		let unknown: Vec<Value> = self
			.unknown
			.iter()
			.map(|unknown| json!({ "subject": unknown.subject, "reason": unknown.reason }))
			.collect();
		json!({
			"active_units_known": self.assumed.is_none(),
			"active_units_reason": self.assumed,
			"effects": effects,
			"unknown": unknown,
			"manager_restarts": self.manager_restarts,
			"reboot_required": self.reboot_required,
		})
	}
}

/// The unit name of a template's instance: `NAME@.TYPE`.
pub(crate) fn template(unit: &str) -> Option<String> {
	let (name, rest) = unit.rsplit_once('@')?;
	let (_, kind) = rest.split_once('.')?;
	Some(format!("{name}@.{kind}"))
}

/// Units that a daemon reload or their dependents update.
fn not_restarted_directly(unit: &str) -> bool {
	matches!(
		unit,
		"sysinit.target" | "basic.target" | "multi-user.target" | "graphical.target"
	) || unit.ends_with(".path")
		|| unit.ends_with(".slice")
}

/// The sets `switch-to-configuration` collects, with the reason for each
/// unit it put into one.
#[derive(Default)]
struct Plan {
	stop: BTreeSet<String>,
	start: BTreeSet<String>,
	restart: BTreeSet<String>,
	reload: BTreeSet<String>,
	skip: BTreeSet<String>,
	/// Active targets, which activation always starts again.
	targets: BTreeSet<String>,
	reasons: BTreeMap<String, (String, Vec<String>)>,
	unknown: Vec<Unknown>,
}

impl Plan {
	fn because(&mut self, unit: &str, reason: &str, changed: &[String]) {
		self.reasons
			.entry(unit.to_owned())
			.or_insert_with(|| (reason.to_owned(), changed.to_vec()));
	}

	fn unknown(&mut self, subject: &str, reason: impl Into<String>) {
		self.unknown.push(Unknown {
			subject: subject.to_owned(),
			reason: reason.into(),
		});
	}
}

struct Comparer<'a> {
	tree: &'a Tree,
	old: PathBuf,
	new: PathBuf,
	active: &'a BTreeMap<String, ActiveUnit>,
}

impl Comparer<'_> {
	/// Whether a unit file is there and not masked.
	fn present(&self, path: &Path) -> io::Result<bool> {
		match self.tree.resolve(path) {
			Ok(target) => Ok(target != Path::new("/dev/null")),
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
			Err(e) => Err(e),
		}
	}

	fn has_present_dropin(&self, unit: &Path) -> io::Result<bool> {
		for dropin in dropins(self.tree, unit)? {
			if self.present(&dropin)? {
				return Ok(true);
			}
		}
		Ok(false)
	}

	fn unit(&self, plan: &mut Plan, unit: &str, state: &ActiveUnit) -> io::Result<()> {
		let (old_file, new_file) = (self.old.join(unit), self.new.join(unit));
		let (mut old_base, mut new_base) = (old_file.clone(), new_file.clone());
		let mut base_unit = unit.to_owned();
		let mut dropins_removed = false;
		if let Some(name) = template(unit)
			&& !self.tree.exists(&old_file)
			&& !self.tree.exists(&new_file)
		{
			old_base = self.old.join(&name);
			new_base = self.new.join(&name);
			base_unit = name;
			// An instance that only exists as drop-ins is gone with them.
			dropins_removed =
				self.has_present_dropin(&old_file)? && !self.has_present_dropin(&new_file)?;
		}
		if !self.tree.exists(&old_base) || !matches!(state.state.as_str(), "active" | "activating")
		{
			return Ok(());
		}
		let old = UnitFile::read(self.tree, &old_file, &old_base)?;
		if dropins_removed || !self.present(&new_base)? {
			if old.flag("Unit", "X-StopOnRemoval", true) {
				plan.stop.insert(unit.to_owned());
				plan.because(unit, "not in the new configuration", &[]);
			} else {
				plan.skip.insert(unit.to_owned());
				plan.because(
					unit,
					"not in the new configuration, but keeps running (stopOnRemoval is off)",
					&[],
				);
			}
			return Ok(());
		}
		let new = UnitFile::read(self.tree, &new_file, &new_base)?;
		if unit.ends_with(".target") {
			let manual = matches!(
				unit,
				"suspend.target" | "hibernate.target" | "hybrid-sleep.target"
			) || new.flag("Unit", "RefuseManualStart", false)
				|| new.flag("Unit", "X-OnlyManualStart", false);
			// Stopping one first, for `X-StopOnReconfiguration`, only orders
			// the others.
			if !manual {
				plan.targets.insert(unit.to_owned());
			}
			return Ok(());
		}
		let changed = old.changed_keys(&new);
		match difference(&old, &new) {
			Difference::None => {}
			Difference::Reload => {
				plan.reload.insert(unit.to_owned());
				plan.because(unit, &describe(&changed), &changed);
			}
			Difference::Restart => self.modified(plan, unit, &base_unit, &new, &changed),
		}
		Ok(())
	}

	/// A unit whose difference asks for more than a reload.
	fn modified(
		&self,
		plan: &mut Plan,
		unit: &str,
		base_unit: &str,
		new: &UnitFile,
		changed: &[String],
	) {
		let because = describe(changed);
		if not_restarted_directly(unit) {
			return;
		}
		if unit.ends_with(".mount") {
			// The root and the store cannot be unmounted.
			if matches!(unit, "-.mount" | "nix.mount") {
				plan.reload.insert(unit.to_owned());
			} else {
				plan.restart.insert(unit.to_owned());
			}
			plan.because(unit, &because, changed);
			return;
		}
		if unit.ends_with(".socket") {
			plan.skip.insert(unit.to_owned());
			plan.because(
				unit,
				&format!("{because}; NixOS does not restart changed sockets on their own"),
				changed,
			);
			return;
		}
		if new.flag("Service", "X-ReloadIfChanged", false)
			&& !plan.restart.contains(unit)
			&& !plan.stop.contains(unit)
		{
			plan.reload.insert(unit.to_owned());
			plan.because(unit, &format!("{because}; reloadIfChanged is set"), changed);
			return;
		}
		for (section, key, wanted, name) in [
			(
				"Service",
				"X-RestartIfChanged",
				false,
				"restartIfChanged is off",
			),
			("Unit", "RefuseManualStop", true, "it refuses to be stopped"),
			(
				"Unit",
				"X-OnlyManualStart",
				true,
				"it is only started by hand",
			),
		] {
			if new.flag(section, key, !wanted) == wanted {
				plan.skip.insert(unit.to_owned());
				plan.because(unit, &format!("{because}, but {name}"), changed);
				return;
			}
		}
		plan.reload.remove(unit);
		if !new.flag("Service", "X-StopIfChanged", true) || !unit.ends_with(".service") {
			plan.restart.insert(unit.to_owned());
			plan.because(unit, &because, changed);
			return;
		}
		// Stop it with its old definition and start the new one, or let its
		// sockets start it.
		let mut sockets = new.words("Service", "Sockets");
		if sockets.is_empty() {
			let base = base_unit
				.rsplit_once('.')
				.map_or(base_unit, |(base, _)| base);
			sockets.push(format!("{}.socket", base.strip_suffix('@').unwrap_or(base)));
		}
		let mut activated = None;
		for socket in sockets {
			let kept = self.tree.exists(&self.new.join(&socket));
			if self.active.contains_key(&socket) {
				plan.stop.insert(socket.clone());
				if kept {
					plan.start.insert(socket.clone());
					plan.because(&socket, &format!("{unit} changed"), &[]);
				} else {
					plan.because(&socket, "not in the new configuration", &[]);
				}
			}
			if kept {
				activated = Some(socket);
			}
		}
		if new.flag("Service", "X-NotSocketActivated", false) {
			activated = None;
		}
		plan.stop.insert(unit.to_owned());
		match activated {
			Some(socket) => plan.because(
				unit,
				&format!("{because}; {socket} starts it again on the next connection"),
				changed,
			),
			None => {
				plan.start.insert(unit.to_owned());
				plan.because(unit, &because, changed);
			}
		}
	}

	/// The units that starting `roots` asks for, each with the unit that
	/// wants it.
	fn wanted(&self, roots: &BTreeSet<String>) -> BTreeMap<String, String> {
		let mut seen = BTreeMap::new();
		let mut queue: Vec<String> = roots.iter().cloned().collect();
		while let Some(unit) = queue.pop() {
			let file = self.new.join(&unit);
			let base = if self.tree.exists(&file) {
				file.clone()
			} else {
				match template(&unit) {
					Some(name) => self.new.join(name),
					None => continue,
				}
			};
			let mut wanted = Vec::new();
			if let Ok(info) = UnitFile::read(self.tree, &file, &base) {
				for key in ["Wants", "Requires", "BindsTo", "Upholds"] {
					wanted.extend(info.words("Unit", key));
				}
			}
			for suffix in [".wants", ".requires", ".upholds"] {
				for path in BTreeSet::from([&file, &base]) {
					let mut dir = path.as_os_str().to_owned();
					dir.push(suffix);
					wanted.extend(self.tree.names(Path::new(&dir)).unwrap_or_default());
				}
			}
			for name in wanted {
				if !name.contains('%') && !roots.contains(&name) && !seen.contains_key(&name) {
					seen.insert(name.clone(), unit.clone());
					queue.push(name);
				}
			}
		}
		seen
	}

	/// The definition of a unit in `dir`, if it has one there.
	fn definition(&self, dir: &Path, unit: &str) -> Option<UnitFile> {
		let file = dir.join(unit);
		let base = if self.present(&file).unwrap_or(false) {
			file.clone()
		} else {
			dir.join(template(unit)?)
		};
		(self.present(&base).ok()?).then_some(())?;
		UnitFile::read(self.tree, &file, &base).ok()
	}

	/// What the active targets start that is not running.
	fn started_by_targets(&self, plan: &mut Plan) {
		for (unit, by) in self.wanted(&plan.targets) {
			if self.active.contains_key(&unit)
				|| unit.ends_with(".target")
				|| [&plan.stop, &plan.start, &plan.restart]
					.iter()
					.any(|set| set.contains(&unit))
			{
				continue;
			}
			let Some(new) = self.definition(&self.new, &unit) else {
				continue;
			};
			let known = self.definition(&self.old, &unit).is_some();
			let conditional = new.sections.get("Unit").is_some_and(|section| {
				section
					.iter()
					.any(|(key, values)| key.starts_with("Condition") && !values.is_empty())
			});
			plan.because(
				&unit,
				&format!(
					"{}, wanted by {by}{}",
					if known { "not running" } else { "new" },
					if conditional {
						", if its conditions hold"
					} else {
						""
					}
				),
				&[],
			);
			plan.start.insert(unit);
		}
	}

	/// Active units that systemd itself stops along with others.
	fn propagated(&self, plan: &mut Plan) {
		let stopped: BTreeSet<String> = plan.stop.union(&plan.restart).cloned().collect();
		for unit in self.active.keys() {
			if [&plan.stop, &plan.restart, &plan.start]
				.iter()
				.any(|set| set.contains(unit))
				|| unit.ends_with(".target")
			{
				continue;
			}
			let Some(old) = self.definition(&self.old, unit) else {
				continue;
			};
			let found = ["PartOf", "Requires", "BindsTo"].iter().find_map(|key| {
				old.words("Unit", key)
					.into_iter()
					.find(|other| stopped.contains(other))
					.map(|other| (key, other))
			});
			if let Some((key, other)) = found {
				plan.unknown(
					unit,
					format!(
						"{key}={other}, which is stopped or restarted: systemd stops it too, and whether it runs again afterwards depends on what else wants it"
					),
				);
			}
		}
	}
}

fn describe(changed: &[String]) -> String {
	const SHOWN: usize = 3;
	let mut text = match changed {
		[] => return "its definition changed".to_owned(),
		_ => changed
			.iter()
			.take(SHOWN)
			.map(String::as_str)
			.collect::<Vec<_>>()
			.join(", "),
	};
	if changed.len() > SHOWN {
		text.push_str(&format!(" and {} more", changed.len() - SHOWN));
	}
	text.push_str(" changed");
	text
}

struct Filesystem {
	device: String,
	kind: String,
	options: String,
}

/// The file systems of an `fstab` by mount point, and its swap devices.
fn parse_fstab(text: &str) -> (BTreeMap<String, Filesystem>, BTreeSet<String>) {
	let (mut filesystems, mut swaps) = (BTreeMap::new(), BTreeSet::new());
	for line in text.lines().filter(|line| !line.contains('#')) {
		let mut words = line.split_whitespace().map(str::to_owned);
		let (Some(device), Some(mountpoint), Some(kind)) =
			(words.next(), words.next(), words.next())
		else {
			continue;
		};
		if kind == "swap" {
			swaps.insert(device);
		} else {
			filesystems.insert(
				mountpoint,
				Filesystem {
					device,
					kind,
					options: words.next().unwrap_or_default(),
				},
			);
		}
	}
	(filesystems, swaps)
}

/// `systemd-escape --path`.
fn escape_path(path: &str) -> String {
	let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
	if parts.is_empty() {
		return "-".to_owned();
	}
	let mut escaped = String::new();
	for (index, byte) in parts.join("/").bytes().enumerate() {
		match byte {
			b'/' => escaped.push('-'),
			b'.' if index == 0 => escaped.push_str("\\x2e"),
			b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b':' | b'_' | b'.' => {
				escaped.push(byte as char);
			}
			_ => escaped.push_str(&format!("\\x{byte:02x}")),
		}
	}
	escaped
}

/// Compare the file systems and swap devices.
fn mounts(plan: &mut Plan, old: &str, new: &str) {
	let ((old, old_swaps), (new, new_swaps)) = (parse_fstab(old), parse_fstab(new));
	for (point, before) in &old {
		let unit = format!("{}.mount", escape_path(point));
		let Some(after) = new.get(point) else {
			// Stopping the automount unit also stops the mount unit.
			let unit = if before.options.contains("x-systemd.automount") {
				format!("{}.automount", escape_path(point))
			} else {
				unit
			};
			plan.because(
				&unit,
				"its file system is not in the new configuration",
				&[],
			);
			plan.stop.insert(unit);
			continue;
		};
		if before.kind != after.kind || before.device != after.device {
			if !matches!(point.as_str(), "/" | "/nix") {
				plan.because(&unit, "its device or file system type changed", &[]);
				plan.restart.insert(unit);
			} else if before.options != after.options {
				plan.because(&unit, "its mount options changed", &[]);
				plan.reload.insert(unit);
			} else {
				plan.because(
					&unit,
					"its device or file system type changed, but it cannot be unmounted",
					&[],
				);
				plan.skip.insert(unit);
			}
		} else if before.options != after.options {
			plan.because(&unit, "its mount options changed", &[]);
			plan.reload.insert(unit);
		}
	}
	for (point, after) in &new {
		if old.contains_key(point) || after.options.split(',').any(|option| option == "noauto") {
			continue;
		}
		let kind = if after.options.contains("x-systemd.automount") {
			"automount"
		} else {
			"mount"
		};
		let unit = format!("{}.{kind}", escape_path(point));
		plan.because(&unit, "a new file system", &[]);
		plan.start.insert(unit);
	}
	for device in old_swaps.difference(&new_swaps) {
		plan.because(
			device,
			"a swap device that is not in the new configuration",
			&[],
		);
		plan.stop.insert(device.clone());
	}
	for device in new_swaps.difference(&old_swaps) {
		plan.because(device, "a new swap device", &[]);
		plan.start.insert(device.clone());
	}
}

/// The user units that differ. Every logged-in user has their own service
/// manager, so which of them run is not known here.
fn user_units(tree: &Tree, current: &Path, candidate: &Path, plan: &mut Plan) -> io::Result<()> {
	let (old, new) = (current.join(USER_UNITS), candidate.join(USER_UNITS));
	if tree.resolve(&old).ok() == tree.resolve(&new).ok() {
		return Ok(());
	}
	for unit in tree.names(&old)? {
		if unit.rsplit_once('.').is_none_or(|(_, kind)| {
			matches!(kind, "d" | "wants" | "requires" | "upholds" | "target")
		}) {
			continue;
		}
		let (before, after) = (old.join(&unit), new.join(&unit));
		let Ok(before) = UnitFile::read(tree, &before, &before) else {
			continue;
		};
		let what = match UnitFile::read(tree, &after, &after) {
			Ok(after) if difference(&before, &after) == Difference::None => continue,
			Ok(after) => describe(&before.changed_keys(&after)),
			Err(_) => "not in the new configuration".to_owned(),
		};
		plan.unknown(
			&unit,
			format!("a user unit: {what}, and whether it runs is up to each user's session"),
		);
	}
	Ok(())
}

/// What activating `candidate` would do on a machine that runs `current`
/// with the units in `active`. Both are system toplevels.
pub fn compare(
	current: &Path,
	candidate: &Path,
	active: &ActiveUnits,
	tree: &Tree,
) -> io::Result<Comparison> {
	let (old, new) = (current.join(SYSTEM_UNITS), candidate.join(SYSTEM_UNITS));
	tree.resolve(&old)?;
	tree.resolve(&new)?;
	let mut assumed = None;
	let units = match active {
		ActiveUnits::Known(units) => units.clone(),
		ActiveUnits::Unknown(reason) => {
			assumed = Some(reason.clone());
			let mut units = BTreeMap::new();
			for name in tree.names(&old)? {
				if name.contains("@.")
					|| name.rsplit_once('.').is_none_or(|(_, kind)| {
						matches!(kind, "d" | "wants" | "requires" | "upholds")
					}) {
					continue;
				}
				units.insert(
					name.clone(),
					ActiveUnit {
						state: "active".to_owned(),
						fragment: format!("{FRAGMENTS}/{name}"),
					},
				);
			}
			units
		}
	};
	let comparer = Comparer {
		tree,
		old,
		new,
		active: &units,
	};
	let mut plan = Plan::default();
	for (unit, state) in &units {
		// Units from elsewhere, such as generated ones, are left alone.
		if !state.fragment.starts_with(FRAGMENTS) {
			continue;
		}
		if let Err(e) = comparer.unit(&mut plan, unit, state) {
			plan.unknown(unit, format!("its unit file cannot be read: {e}"));
		}
	}
	let fstab = |system: &Path| tree.read(&system.join("etc/fstab")).unwrap_or_default();
	mounts(&mut plan, &fstab(current), &fstab(candidate));
	comparer.started_by_targets(&mut plan);
	comparer.propagated(&mut plan);
	user_units(tree, current, candidate, &mut plan)?;

	// What the activation script itself asks for.
	if let Ok(script) = tree.read(&candidate.join("activate"))
		&& ["activation-restart-list", "activation-reload-list"]
			.iter()
			.any(|list| script.contains(list))
	{
		plan.unknown(
			"activation script",
			"it can ask for more units to be restarted or reloaded while it runs",
		);
	}

	let mut effects = Vec::new();
	let all: BTreeSet<&String> = [
		&plan.stop,
		&plan.start,
		&plan.restart,
		&plan.reload,
		&plan.skip,
	]
	.into_iter()
	.flatten()
	.collect();
	for unit in all {
		let action = if plan.restart.contains(unit)
			|| (plan.stop.contains(unit) && plan.start.contains(unit))
		{
			Action::Restart
		} else if plan.stop.contains(unit) {
			Action::Stop
		} else if plan.reload.contains(unit) {
			Action::Reload
		} else if plan.start.contains(unit) {
			Action::Start
		} else {
			Action::Keep
		};
		let (reason, changed) = plan.reasons.get(unit).cloned().unwrap_or_default();
		effects.push(Effect {
			unit: unit.clone(),
			action,
			reason,
			changed,
		});
	}
	effects.sort_by(|a, b| (a.action, &a.unit).cmp(&(b.action, &b.unit)));

	let same = |path: &str| {
		tree.resolve(&current.join(path)).ok() == tree.resolve(&candidate.join(path)).ok()
	};
	let interface = |system: &Path| {
		tree.read(&system.join("init-interface-version"))
			.unwrap_or_default()
	};
	Ok(Comparison {
		effects,
		unknown: plan.unknown,
		assumed,
		manager_restarts: !same("systemd") || !same("etc/systemd/system.conf"),
		reboot_required: interface(current) != interface(candidate),
	})
}

#[cfg(test)]
mod tests {
	use std::fs;
	use std::os::unix::fs::symlink;

	use super::*;

	/// Two systems made of unit files, given as `(name, old, new)`. An
	/// empty text means the file is not there, and `mask` a masked unit.
	fn systems(files: &[(&str, &str, &str)]) -> (tempfile::TempDir, PathBuf, PathBuf) {
		let dir = tempfile::tempdir().unwrap();
		let paths = [dir.path().join("old"), dir.path().join("new")];
		for (index, path) in paths.iter().enumerate() {
			fs::create_dir_all(path.join(SYSTEM_UNITS)).unwrap();
			for (name, old, new) in files {
				let text = if index == 0 { old } else { new };
				let file = path.join(if name.starts_with("etc/") {
					(*name).to_owned()
				} else {
					format!("{SYSTEM_UNITS}/{name}")
				});
				fs::create_dir_all(file.parent().unwrap()).unwrap();
				match *text {
					"" => {}
					"mask" => symlink("/dev/null", file).unwrap(),
					text => fs::write(file, text).unwrap(),
				}
			}
		}
		let [old, new] = paths;
		(dir, old, new)
	}

	fn active(names: &[&str]) -> ActiveUnits {
		ActiveUnits::Known(
			names
				.iter()
				.map(|name| {
					let unit = ActiveUnit {
						state: "active".to_owned(),
						fragment: format!("{FRAGMENTS}/{name}"),
					};
					((*name).to_owned(), unit)
				})
				.collect(),
		)
	}

	fn effects(files: &[(&str, &str, &str)], names: &[&str]) -> Vec<(String, &'static str)> {
		let (_dir, old, new) = systems(files);
		compare(&old, &new, &active(names), &Tree::default())
			.unwrap()
			.effects
			.into_iter()
			.map(|effect| (effect.unit, effect.action.as_str()))
			.collect()
	}

	#[test]
	fn each_switch_rule_decides_as_nixos_does() {
		const OLD: &str = "[Unit]\nDescription=a\n[Service]\nExecStart=/old\n";
		let service =
			|extra: &str| format!("[Unit]\nDescription=a\n[Service]\nExecStart=/new\n{extra}");
		let cases: Vec<(&str, String, String, Option<&str>)> = vec![
			("a.service", OLD.into(), OLD.into(), None),
			("a.service", OLD.into(), service(""), Some("restart")),
			(
				"a.service",
				OLD.into(),
				service("X-RestartIfChanged=false\n"),
				Some("keep"),
			),
			(
				"a.service",
				OLD.into(),
				service("X-ReloadIfChanged=true\n"),
				Some("reload"),
			),
			(
				"a.service",
				OLD.into(),
				service("X-StopIfChanged=false\n"),
				Some("restart"),
			),
			(
				"a.service",
				OLD.into(),
				service("[Unit]\nRefuseManualStop=yes\n"),
				Some("keep"),
			),
			(
				"a.service",
				OLD.into(),
				service("[Unit]\nX-OnlyManualStart=true\n"),
				Some("keep"),
			),
			// Only documentation, only a reload trigger, only the reload command.
			("a.service", OLD.into(), OLD.replace("=a", "=b"), None),
			(
				"a.service",
				OLD.into(),
				format!("{OLD}[Unit]\nX-Reload-Triggers=/t\n"),
				Some("reload"),
			),
			(
				"a.service",
				OLD.into(),
				format!("{OLD}ExecReload=/r\n"),
				Some("reload"),
			),
			(
				"a.service",
				format!("{OLD}ExecReload=/r\n"),
				OLD.into(),
				None,
			),
			(
				"a.service",
				OLD.into(),
				format!("{OLD}[Unit]\nX-Restart-Triggers=/t\n"),
				Some("restart"),
			),
			// An empty assignment drops the values before it.
			(
				"a.service",
				OLD.into(),
				format!("{OLD}ExecStart=\nExecStart=/old\n"),
				None,
			),
			(
				"a.service",
				OLD.into(),
				format!("{OLD}[Install]\nWantedBy=b.target\n"),
				None,
			),
			("a.service", OLD.into(), String::new(), Some("stop")),
			("a.service", OLD.into(), "mask".into(), Some("stop")),
			(
				"a.service",
				format!("{OLD}[Unit]\nX-StopOnRemoval=false\n"),
				String::new(),
				Some("keep"),
			),
			(
				"a.timer",
				"[Timer]\nOnCalendar=daily\n".into(),
				"[Timer]\nOnCalendar=weekly\n".into(),
				Some("restart"),
			),
			(
				"a.socket",
				"[Socket]\nListenStream=1\n".into(),
				"[Socket]\nListenStream=2\n".into(),
				Some("keep"),
			),
			(
				"a.path",
				"[Path]\nPathExists=/1\n".into(),
				"[Path]\nPathExists=/2\n".into(),
				None,
			),
			(
				"a.mount",
				"[Mount]\nWhat=1\nOptions=ro\n".into(),
				"[Mount]\nWhat=1\nOptions=rw\n".into(),
				Some("reload"),
			),
			(
				"a.mount",
				"[Mount]\nWhat=1\n".into(),
				"[Mount]\nWhat=2\n".into(),
				Some("restart"),
			),
			(
				"nix.mount",
				"[Mount]\nWhat=1\n".into(),
				"[Mount]\nWhat=2\n".into(),
				Some("reload"),
			),
			(
				"basic.target",
				"[Unit]\nWants=a\n".into(),
				"[Unit]\nWants=b\n".into(),
				None,
			),
		];
		for (unit, old, new, wanted) in cases {
			let found = effects(&[(unit, &old, &new)], &[unit]);
			let wanted: Vec<_> = wanted
				.into_iter()
				.map(|action| (unit.to_owned(), action))
				.collect();
			assert_eq!(found, wanted, "{unit}:\n{old}\n->\n{new}");
			// A unit that is not running is not touched.
			assert_eq!(effects(&[(unit, &old, &new)], &[]), [], "{unit}");
		}
	}

	#[test]
	fn sockets_templates_and_targets_follow_their_own_rules() {
		let (old, new) = ("[Service]\nExecStart=/old\n", "[Service]\nExecStart=/new\n");
		let socket = "[Socket]\nListenStream=1\n";
		let owned = |list: &[(&str, &'static str)]| -> Vec<(String, &'static str)> {
			list.iter()
				.map(|(unit, action)| ((*unit).to_owned(), *action))
				.collect()
		};
		// The socket is restarted, and the service waits for a connection.
		assert_eq!(
			effects(
				&[("a.service", old, new), ("a.socket", socket, socket)],
				&["a.service", "a.socket"]
			),
			owned(&[("a.service", "stop"), ("a.socket", "restart")])
		);
		let not_activated = format!("{new}X-NotSocketActivated=true\n");
		assert_eq!(
			effects(
				&[
					("a.service", old, &not_activated),
					("a.socket", socket, socket)
				],
				&["a.service", "a.socket"]
			),
			owned(&[("a.service", "restart"), ("a.socket", "restart")])
		);
		// Instances use their template, and their own drop-ins.
		assert_eq!(
			effects(&[("w@.service", old, new)], &["w@1.service", "w@2.service"]),
			owned(&[("w@1.service", "restart"), ("w@2.service", "restart")])
		);
		assert_eq!(
			effects(
				&[
					("w@.service", old, old),
					("w@1.service.d/overrides.conf", new, "")
				],
				&["w@1.service", "w@2.service"]
			),
			owned(&[("w@1.service", "stop")])
		);
		// Active targets start what they want and is not running.
		assert_eq!(
			effects(
				&[
					(
						"multi-user.target",
						"[Unit]\nDescription=m\n",
						"[Unit]\nDescription=m\n"
					),
					("multi-user.target.wants/n.service", "", old),
					("n.service", "", old),
					("m.service", "", old),
				],
				&["multi-user.target"]
			),
			owned(&[("n.service", "start")])
		);
		assert_eq!(
			effects(
				&[(
					"etc/fstab",
					"/dev/a /data ext4 rw 0 0\n/dev/b /my-disk ext4 rw 0 0\n/dev/s none swap\n",
					"/dev/a /data ext4 ro 0 0\n/dev/c /new ext4 rw 0 0\n"
				)],
				&[]
			),
			owned(&[
				("/dev/s", "stop"),
				("my\\x2ddisk.mount", "stop"),
				("data.mount", "reload"),
				("new.mount", "start"),
			])
		);
	}

	#[test]
	fn unknown_units_are_said_to_be_unknown() {
		let (old, new) = ("[Service]\nExecStart=/old\n", "[Service]\nExecStart=/new\n");
		let (_dir, current, candidate) = systems(&[
			("a.service", old, new),
			(
				"b.service",
				"[Unit]\nPartOf=a.service\n",
				"[Unit]\nPartOf=a.service\n",
			),
			("etc/systemd/user/u.service", old, new),
		]);
		let comparison = compare(
			&current,
			&candidate,
			&ActiveUnits::Unknown("no systemctl".to_owned()),
			&Tree::default(),
		)
		.unwrap();
		assert_eq!(comparison.assumed.as_deref(), Some("no systemctl"));
		assert_eq!(comparison.effects.len(), 1);
		assert_eq!(comparison.effects[0].changed, ["Service.ExecStart"]);
		let subjects: Vec<&str> = comparison
			.unknown
			.iter()
			.map(|unknown| unknown.subject.as_str())
			.collect();
		assert_eq!(subjects, ["b.service", "u.service"]);
		// A system that is not there is an error, not an empty comparison.
		assert!(
			compare(
				&current,
				Path::new("/nonexistent"),
				&active(&[]),
				&Tree::default()
			)
			.is_err()
		);
	}
}
