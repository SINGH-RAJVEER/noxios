//! What the user chose, in `$XDG_CONFIG_HOME/noxi/telemetry.json`, and what
//! the administrator set in `/etc/noxi/telemetry.json`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Version of the disclosure. New data or a new recipient needs a new one,
/// which drops every opt-in and shows the notice again.
pub const VERSION: u32 = 5;

const SYSTEM_PATH: &str = "/etc/noxi/telemetry.json";

pub const BASIC_DISCLOSURE: &str = "Basic usage count, on unless you turn it off: that noxi or a noxios Settings app started, with its release, OS and CPU architecture. No IDs, names, paths, arguments or configuration. Counts are kept on this machine and sent at most once a day. The receiver sees your IP address while receiving them, does not store it, and keeps daily totals for 90 days. Nothing stored links counts to you, so sent counts cannot be deleted individually.";
pub const COMMANDS_DISCLOSURE: &str = "Which noxi commands and system operations ran, whether they succeeded, how long they took in coarse steps, and noxi's own error codes. No arguments, names or paths.";
pub const ACTIVATIONS_DISCLOSURE: &str = "Completed rebuilds and profile updates made in Settings, with target, outcome and coarse duration.";
pub const DIAGNOSTICS_DISCLOSURE: &str = "OpenTelemetry traces, metrics and events of your own commands, sent to the OTLP endpoint you choose and never to the noxi project.";
pub const NAMES_DISCLOSURE: &str = "Also put derivation and unit names into your own diagnostics.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
	/// Starts of noxi and the Settings apps.
	Basic,
	/// Commands and system operations with their outcomes.
	Commands,
	/// Rebuild outcomes from Settings.
	Activations,
	/// OpenTelemetry export to the user's own endpoint.
	Diagnostics,
	/// Derivation and unit names in diagnostics.
	Names,
}

impl Category {
	pub const ALL: [Self; 5] = [
		Self::Basic,
		Self::Commands,
		Self::Activations,
		Self::Diagnostics,
		Self::Names,
	];

	/// The stable name used on command lines.
	pub fn key(self) -> &'static str {
		match self {
			Self::Basic => "basic",
			Self::Commands => "commands",
			Self::Activations => "activations",
			Self::Diagnostics => "diagnostics",
			Self::Names => "diagnostics-names",
		}
	}

	pub fn from_key(key: &str) -> Option<Self> {
		Self::ALL.into_iter().find(|category| category.key() == key)
	}

	pub fn label(self) -> &'static str {
		match self {
			Self::Basic => "Basic usage count",
			Self::Commands => "Command outcomes",
			Self::Activations => "Rebuild outcomes",
			Self::Diagnostics => "Local diagnostics",
			Self::Names => "Names in diagnostics",
		}
	}

	pub fn disclosure(self) -> &'static str {
		match self {
			Self::Basic => BASIC_DISCLOSURE,
			Self::Commands => COMMANDS_DISCLOSURE,
			Self::Activations => ACTIVATIONS_DISCLOSURE,
			Self::Diagnostics => DIAGNOSTICS_DISCLOSURE,
			Self::Names => NAMES_DISCLOSURE,
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Consent {
	/// The disclosure the opt-ins below were given for.
	pub consent_version: u32,
	/// The disclosure whose notice has been shown.
	pub notice: u32,
	pub basic: bool,
	pub commands: bool,
	pub activations: bool,
	pub diagnostics: bool,
	pub diagnostics_names: bool,
	/// OTLP endpoint for diagnostics; `OTEL_EXPORTER_OTLP_ENDPOINT` wins.
	pub endpoint: Option<String>,
	/// System file only: diagnostics for every user's commands.
	pub all_users: bool,
}

impl Default for Consent {
	fn default() -> Self {
		Self {
			consent_version: 0,
			notice: 0,
			basic: true,
			commands: false,
			activations: false,
			diagnostics: false,
			diagnostics_names: false,
			endpoint: None,
			all_users: false,
		}
	}
}

impl Consent {
	/// Everything off: what an unreadable or malformed file means.
	pub fn none() -> Self {
		Self {
			basic: false,
			..Self::default()
		}
	}

	pub fn get(&self, category: Category) -> bool {
		let current = self.consent_version == VERSION;
		match category {
			// Opting out of the basic count survives a new disclosure.
			Category::Basic => self.basic,
			Category::Commands => current && self.commands,
			Category::Activations => current && self.activations,
			// The user's own endpoint, so no disclosure version applies.
			Category::Diagnostics => self.diagnostics,
			Category::Names => self.diagnostics_names,
		}
	}

	pub fn set(&mut self, category: Category, enabled: bool) {
		if self.consent_version != VERSION {
			self.commands = false;
			self.activations = false;
			self.consent_version = VERSION;
		}
		match category {
			Category::Basic => self.basic = enabled,
			Category::Commands => self.commands = enabled,
			Category::Activations => self.activations = enabled,
			Category::Diagnostics => self.diagnostics = enabled,
			Category::Names => self.diagnostics_names = enabled,
		}
		// Whoever sets the basic count has been told of it. The other switches
		// say nothing about it, so its notice stays due.
		if category == Category::Basic {
			self.notice = VERSION;
		}
	}
}

/// `$XDG_{name}_HOME/noxi`, or `~/{fallback}/noxi`.
pub(crate) fn user_dir(name: &str, fallback: &str) -> Option<PathBuf> {
	let absolute = |variable: &str| {
		std::env::var_os(variable)
			.map(PathBuf::from)
			.filter(|path| path.is_absolute())
	};
	absolute(name)
		.or_else(|| absolute("HOME").map(|home| home.join(fallback)))
		.map(|directory| directory.join("noxi"))
}

pub fn user_path() -> Option<PathBuf> {
	user_dir("XDG_CONFIG_HOME", ".config").map(|directory| directory.join("telemetry.json"))
}

pub(crate) fn euid() -> u32 {
	// SAFETY: `geteuid` has no preconditions.
	unsafe { libc::geteuid() }
}

/// Whether `path`, or the nearest directory that exists above it, belongs to
/// this user. A `sudo` that keeps `HOME` must neither act on the user's
/// choice nor leave root's files in the user's directories.
pub(crate) fn owned(path: &Path) -> bool {
	path.ancestors()
		.find_map(|ancestor| fs::metadata(ancestor).ok())
		.is_some_and(|metadata| metadata.uid() == euid())
}

fn read(path: &Path) -> io::Result<Option<Consent>> {
	match fs::read(path) {
		Ok(bytes) => serde_json::from_slice(&bytes)
			.map(Some)
			.map_err(io::Error::from),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
		Err(error) => Err(error),
	}
}

/// This user's choices: the defaults without a file, and everything off with a
/// file that cannot be trusted.
pub fn load() -> Consent {
	user_path().map_or_else(Consent::none, |path| load_at(&path))
}

pub fn load_at(path: &Path) -> Consent {
	if !owned(path) {
		return Consent::none();
	}
	match read(path) {
		Ok(consent) => consent.unwrap_or_else(|| unsaved(path)),
		Err(_) => Consent::none(),
	}
}

/// The choices without a saved file: the defaults, except that somebody who
/// turned usage data off in an earlier Settings release stays opted out. Its
/// `settings.json` recorded that as a disabled entry with a revision.
fn unsaved(path: &Path) -> Consent {
	let mut consent = Consent::default();
	let opted_out = path
		.parent()
		.and_then(Path::parent)
		.and_then(|config| fs::read(config.join("noxios-settings/settings.json")).ok())
		.and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
		.is_some_and(|settings| {
			let telemetry = &settings["telemetry"];
			telemetry["enabled"] == false && telemetry["revision"].as_u64() > Some(0)
		});
	consent.basic = !opted_out;
	consent
}

/// The administrator's file, if there is a readable one.
pub(crate) fn system() -> Option<Consent> {
	read(Path::new(SYSTEM_PATH)).ok().flatten()
}

pub(crate) fn lock(path: &Path, exclusive: bool) -> io::Result<File> {
	let file = OpenOptions::new()
		.read(true)
		.write(true)
		.create(true)
		.truncate(false)
		.mode(0o600)
		.open(path)?;
	if exclusive {
		file.lock()?;
	} else {
		file.lock_shared()?;
	}
	Ok(file)
}

/// Change the saved choices under a lock. A file that cannot be read is
/// replaced by one with everything off, then changed.
pub fn update(change: impl FnOnce(&mut Consent)) -> io::Result<Consent> {
	let path = user_path().ok_or_else(|| io::Error::other("no configuration directory"))?;
	update_at(&path, change)
}

pub fn update_at(path: &Path, change: impl FnOnce(&mut Consent)) -> io::Result<Consent> {
	let refused = || io::Error::other("the telemetry file belongs to another user");
	if !owned(path) {
		return Err(refused());
	}
	let parent = path.parent().ok_or_else(|| io::Error::other("no parent"))?;
	fs::create_dir_all(parent)?;
	let _lock = lock(&path.with_extension("lock"), true)?;
	let mut consent = match read(path) {
		Ok(consent) => consent.unwrap_or_else(|| unsaved(path)),
		Err(error) if error.kind() == io::ErrorKind::InvalidData => Consent::none(),
		Err(error) => return Err(error),
	};
	change(&mut consent);
	let temporary = path.with_extension("tmp");
	let mut file = OpenOptions::new()
		.write(true)
		.create(true)
		.truncate(true)
		.mode(0o600)
		.open(&temporary)?;
	file.write_all(&serde_json::to_vec_pretty(&consent)?)?;
	file.sync_all()?;
	fs::rename(&temporary, path)?;
	Ok(consent)
}

/// Turn a category on or off. Turning a usage category off also drops what
/// has not been sent yet.
pub fn set(category: Category, enabled: bool) -> io::Result<Consent> {
	let consent = update(|consent| consent.set(category, enabled))?;
	if !enabled {
		crate::usage::discard(category);
	}
	Ok(consent)
}

fn switched_on(name: &str) -> bool {
	std::env::var_os(name).is_some_and(|value| affirmative(&value))
}

/// Why usage counts are off whatever the file says.
pub fn suppressed() -> Option<&'static str> {
	if switched_on("NOXI_NO_TELEMETRY") {
		Some("NOXI_NO_TELEMETRY")
	} else if switched_on("NOXIOS_SETTINGS_NO_TELEMETRY") {
		Some("NOXIOS_SETTINGS_NO_TELEMETRY")
	} else if switched_on("DO_NOT_TRACK") {
		Some("DO_NOT_TRACK")
	} else if cfg!(debug_assertions) {
		Some("development build")
	} else if std::env::var_os("CI").is_some() {
		Some("CI environment")
	} else if std::env::var_os("NOXIOS_SETTINGS_VM_BUILD").is_some() {
		Some("VM development")
	} else {
		None
	}
}

/// Any value but an empty one, `0` and `false` switches usage counts off.
fn affirmative(value: &std::ffi::OsStr) -> bool {
	!(value.is_empty() || value == "0" || value.eq_ignore_ascii_case("false"))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_the_basic_count_is_on_by_default() {
		let consent = Consent::default();
		assert_eq!(
			Category::ALL.map(|category| consent.get(category)),
			[true, false, false, false, false]
		);
		assert_ne!(consent.notice, VERSION);
	}

	#[test]
	fn only_the_basic_switch_stands_for_its_notice() {
		for category in Category::ALL {
			for enabled in [false, true] {
				let mut consent = Consent::default();
				consent.set(category, enabled);
				assert_eq!(consent.notice == VERSION, category == Category::Basic);
			}
		}
	}

	#[test]
	fn opt_ins_do_not_outlive_their_disclosure_but_the_basic_opt_out_does() {
		let mut consent = Consent {
			consent_version: VERSION - 1,
			basic: false,
			commands: true,
			..Consent::default()
		};
		assert!(!consent.get(Category::Commands));
		assert!(!consent.get(Category::Basic));
		consent.set(Category::Activations, true);
		assert!(consent.get(Category::Activations));
		assert!(!consent.get(Category::Commands));
		assert!(!consent.get(Category::Basic));
	}

	#[test]
	fn a_malformed_file_turns_everything_off_and_a_change_replaces_it() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("telemetry.json");
		assert!(load_at(&path).basic);
		fs::write(&path, "{broken").unwrap();
		assert_eq!(load_at(&path), Consent::none());
		let changed = update_at(&path, |consent| consent.set(Category::Commands, true)).unwrap();
		assert!(changed.commands && !changed.basic);
		assert_eq!(load_at(&path), changed);
	}

	#[test]
	fn an_earlier_settings_opt_out_is_kept() {
		let config = tempfile::tempdir().unwrap();
		let settings = config.path().join("noxios-settings");
		fs::create_dir_all(&settings).unwrap();
		let path = config.path().join("noxi/telemetry.json");
		let saved = settings.join("settings.json");
		fs::write(&saved, r#"{"telemetry":{"enabled":false,"revision":2}}"#).unwrap();
		assert!(!load_at(&path).basic);
		assert!(
			!update_at(&path, |consent| consent.notice = VERSION)
				.unwrap()
				.basic
		);
		fs::remove_file(&path).unwrap();
		fs::write(&saved, r#"{"telemetry":{"enabled":false,"revision":0}}"#).unwrap();
		assert!(load_at(&path).basic);
	}

	#[test]
	fn an_off_switch_accepts_any_affirmative_value() {
		for (value, expected) in [
			("1", true),
			("true", true),
			("yes", true),
			("", false),
			("0", false),
			("False", false),
		] {
			assert_eq!(affirmative(value.as_ref()), expected, "{value}");
		}
	}
}
