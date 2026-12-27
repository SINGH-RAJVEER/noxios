//! Whether the files a new generation puts on the boot partition fit there.
//!
//! The store and the boot partition are different file systems, and a boot
//! loader installer that runs out of space stops after the profile has
//! moved. [`assess`] finds out before that. It reads which installer the new
//! system uses and how it is configured from the system itself, lists the
//! files the installer would copy for every generation it puts in the menu,
//! counts a file that several generations share once, and follows the
//! installer's own order of copying and removing:
//!
//! - systemd-boot's builder removes the files of generations that are not in
//!   the menu any more, and then copies the missing ones.
//! - GRUB's installer copies the missing files first and removes the others
//!   last, so their space does not help.
//!
//! What cannot be read is reported as unknown. Another installer is not
//! guessed at.
//!
//! "It fits" is only said when the installer succeeds. The sizes of files
//! are not all that a file system needs, so a margin is kept for its own
//! use, and what is short of that does not fit. No suggestion names a
//! generation that runs, was booted or is current, also when that is one of
//! its specialisations.
//!
//! The rules follow `systemd-boot-builder.py` and `install-grub.pl` of the
//! nixpkgs revision named in `docs/system-commands.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use noxi_events::{Styling, codes, format_bytes};
use noxi_store::profiles;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::rebuild::{self, Builder as _, CompatBuilder, RebuildOptions};
use crate::snapshot::SnapshotStore;
use crate::units::Tree;

pub const USAGE: &str = "usage: noxi system boot-space [--store-path PATH] [--profile-name NAME | --profile PATH] [--json]";
pub const FALLBACK_USAGE: &str = "usage: noxi system fallback [list | add GENERATION... | remove GENERATION...] [--profile-name NAME | --profile PATH] [--json]";

/// Environment variable naming the link to the booted system.
pub const BOOTED_SYSTEM_ENV: &str = "NOXI_BOOTED_SYSTEM";
const BOOTED_SYSTEM: &str = "/run/booted-system";
/// The chosen fallback generations, next to the snapshots.
const FALLBACKS: &str = "fallbacks.json";

// The installer.

/// The boot loader installer of a system.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Loader {
	SystemdBoot(SystemdBoot),
	Grub(Vec<Grub>),
	/// Why nothing can be said, and whether that is worth a notice: a system
	/// that names no installer has none.
	Unknown {
		reason: String,
		named: bool,
	},
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SystemdBoot {
	esp: PathBuf,
	boot: PathBuf,
	/// Below `boot`.
	files: String,
	/// 0 for no limit.
	limit: usize,
	/// The systemd package whose boot loader is installed.
	systemd: Option<PathBuf>,
	/// Files the configuration adds, with their names below `boot`.
	extra: Vec<(PathBuf, String)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Grub {
	boot: PathBuf,
	copy_kernels: bool,
	/// 0 for no generation but the new one.
	limit: usize,
	/// Packages with the modules for a platform.
	packages: Vec<(PathBuf, String)>,
	/// Files that are copied before the kernels, by their name.
	decoration: Vec<(PathBuf, String)>,
	theme: Option<PathBuf>,
	extra: Vec<(PathBuf, PathBuf)>,
}

/// The first string literal after `NAME = ` in a Python program.
fn constant(text: &str, name: &str) -> Option<String> {
	let start = text
		.match_indices(name)
		.find(|(at, _)| {
			text[..*at].chars().next_back().is_none_or(|c| c == '\n')
				&& text[at + name.len()..].starts_with(" = ")
		})
		.map(|(at, _)| at + name.len())?;
	let rest = &text[start..];
	let open = rest.find('"')?;
	let value = &rest[open + 1..];
	Some(value[..value.find('"')?].to_owned())
}

/// The words of one line of a shell script, without their quotes. Nothing is
/// expanded.
fn words(line: &str) -> Vec<String> {
	let mut words = Vec::new();
	let mut word: Option<String> = None;
	let mut quote = None;
	let mut chars = line.chars();
	while let Some(c) = chars.next() {
		match (quote, c) {
			(Some(open), _) if c == open => quote = None,
			(Some('\''), _) => word.get_or_insert_default().push(c),
			(_, '\\') => word.get_or_insert_default().extend(chars.next()),
			(Some(_), _) => word.get_or_insert_default().push(c),
			(None, '"' | '\'') => {
				quote = Some(c);
				word.get_or_insert_default();
			}
			(None, c) if c.is_whitespace() => words.extend(word.take()),
			(None, _) => word.get_or_insert_default().push(c),
		}
	}
	words.extend(word);
	words
}

/// The sources and destinations of the `install -Dp SOURCE DESTINATION`
/// lines of a script, and whether it has other commands.
fn installs(script: &str) -> (Vec<(PathBuf, PathBuf)>, bool) {
	let mut files = Vec::new();
	let mut others = false;
	for line in script.lines().map(str::trim) {
		if line.is_empty() || line.starts_with('#') {
			continue;
		}
		let words = words(line);
		match &words[..] {
			[program, flag, from, to] if program.ends_with("/install") && flag == "-Dp" => {
				files.push((from.into(), to.into()));
			}
			// The builder's list of what it copied, in empty files.
			[program, flag, from, _]
				if program.ends_with("/install") && flag == "-D" && from == "/dev/null" => {}
			_ => others = true,
		}
	}
	(files, others)
}

/// The value of an attribute in what `builtins.toXML` made of an attribute
/// set of strings, numbers and booleans.
fn attribute(xml: &str, name: &str) -> Option<String> {
	let start = xml.find(&format!("<attr name=\"{name}\">"))?;
	let end = start + xml[start..].find("</attr>")?;
	let value = &xml[start..end];
	let value = &value[value.find(" value=\"")? + " value=\"".len()..];
	let value = &value[..value.find('"')?];
	Some(
		value
			.replace("&quot;", "\"")
			.replace("&lt;", "<")
			.replace("&gt;", ">")
			.replace("&apos;", "'")
			.replace("&#xA;", "\n")
			.replace("&#xa;", "\n")
			.replace("&#10;", "\n")
			.replace("&amp;", "&"),
	)
}

impl Loader {
	/// The installer of the system `closure`, and what it does that cannot
	/// be told.
	fn of(closure: &Path, tree: &Tree) -> (Self, Vec<String>) {
		let mut unknown = Vec::new();
		let none = |reason: String, named: bool| Loader::Unknown { reason, named };
		let program = closure.join("bin/switch-to-configuration");
		let installer = match tree.read(&program) {
			Ok(text) => text.lines().find_map(|line| {
				let value = line.split_once("INSTALL_BOOTLOADER=")?.1;
				words(value).into_iter().next().filter(|v| !v.is_empty())
			}),
			Err(e) => {
				let reason = format!("{} cannot be read: {e}", program.display());
				return (none(reason, false), unknown);
			}
		};
		let Some(installer) = installer else {
			let reason = "the system does not say which boot loader installer it uses".to_owned();
			return (none(reason, false), unknown);
		};
		let script = match tree.read(Path::new(&installer)) {
			Ok(script) => script,
			Err(e) => {
				let reason = format!("the boot loader installer {installer} cannot be read: {e}");
				return (none(reason, true), unknown);
			}
		};
		let mut extra = false;
		let mut grub = Vec::new();
		for line in script.lines().map(str::trim) {
			let words = words(line);
			let read = |word: &String| {
				word.starts_with('/')
					.then(|| tree.read(Path::new(word)).ok())
					.flatten()
			};
			if let Some(builder) = words
				.first()
				.and_then(read)
				.filter(|text| constant(text, "EFI_SYS_MOUNT_POINT").is_some())
			{
				let rest = script
					.lines()
					.map(str::trim)
					.filter(|other| *other != line)
					.any(|other| {
						!(other.is_empty() || other.starts_with(['#']) || other.starts_with("set "))
					});
				if rest {
					unknown.push(
						"what boot.loader.systemd-boot.extraInstallCommands writes".to_owned(),
					);
				}
				return match SystemdBoot::parse(&builder, tree, &mut unknown) {
					Some(loader) => (Loader::SystemdBoot(loader), unknown),
					None => {
						let reason = format!(
							"the systemd-boot builder of {installer} is not one this version knows"
						);
						(none(reason, true), unknown)
					}
				};
			}
			match words
				.iter()
				.find(|word| word.ends_with("-grub-config.xml"))
				.and_then(read)
			{
				Some(xml) => match Grub::parse(&xml, &mut unknown) {
					Some(config) => grub.push(config),
					None => {
						let reason = format!(
							"the GRUB configuration of {installer} is not one this version knows"
						);
						return (none(reason, true), unknown);
					}
				},
				None => {
					extra |= !(line.is_empty()
						|| line.starts_with('#')
						|| line.starts_with("set ")
						|| line.starts_with("export "));
				}
			}
		}
		if grub.is_empty() {
			let reason = format!("{installer} is neither the systemd-boot nor the GRUB installer");
			return (none(reason, true), unknown);
		}
		if extra {
			unknown.push("what boot.loader.grub.extraInstallCommands writes".to_owned());
		}
		(Loader::Grub(grub), unknown)
	}

	fn name(&self) -> Option<&'static str> {
		match self {
			Loader::SystemdBoot(_) => Some("systemd-boot"),
			Loader::Grub(_) => Some("grub"),
			Loader::Unknown { .. } => None,
		}
	}
}

impl SystemdBoot {
	fn parse(builder: &str, tree: &Tree, unknown: &mut Vec<String>) -> Option<Self> {
		let esp = PathBuf::from(constant(builder, "EFI_SYS_MOUNT_POINT")?);
		let boot = constant(builder, "BOOT_MOUNT_POINT").map_or_else(|| esp.clone(), PathBuf::from);
		let mut extra = Vec::new();
		if let Some(script) = constant(builder, "COPY_EXTRA_FILES") {
			match tree.read(Path::new(&script)) {
				Ok(text) => {
					let (files, others) = installs(&text);
					extra.extend(files.into_iter().filter_map(|(from, to)| {
						Some((from, to.strip_prefix(&boot).ok()?.to_str()?.to_owned()))
					}));
					if others {
						unknown.push(format!("what {script} writes"));
					}
				}
				Err(e) => unknown.push(format!("what {script} writes: {e}")),
			}
		}
		Some(SystemdBoot {
			files: constant(builder, "NIXOS_DIR")?.trim_matches('/').to_owned(),
			limit: constant(builder, "CONFIGURATION_LIMIT")?.parse().ok()?,
			systemd: constant(builder, "SYSTEMD").map(PathBuf::from),
			esp,
			boot,
			extra,
		})
	}
}

impl Grub {
	fn parse(xml: &str, unknown: &mut Vec<String>) -> Option<Self> {
		let get = |name: &str| attribute(xml, name).filter(|value| !value.is_empty());
		let mut decoration = Vec::new();
		if let Some(font) = get("font") {
			decoration.push((font.into(), "converted-font.pf2".to_owned()));
		}
		if let Some(image) = get("splashImage") {
			let suffix = Path::new(&image)
				.extension()
				.map_or_else(String::new, |suffix| {
					let suffix = suffix.to_string_lossy();
					format!(".{}", if suffix == "jpg" { "jpeg" } else { &suffix })
				});
			decoration.push((image.into(), format!("background{suffix}")));
		}
		let packages = [("grub", "grubTarget"), ("grubEfi", "grubTargetEfi")]
			.iter()
			.filter_map(|(package, target)| Some((get(package)?.into(), get(target)?)))
			.collect();
		let (extra, others) = installs(&get("extraPrepareConfig").unwrap_or_default());
		if others {
			unknown.push("what boot.loader.grub.extraPrepareConfig writes".to_owned());
		}
		if get("useOSProber").as_deref() == Some("true") {
			unknown.push("the entries os-prober adds to grub.cfg".to_owned());
		}
		Some(Grub {
			boot: get("bootPath")?.into(),
			copy_kernels: get("copyKernels")? == "true",
			limit: get("configurationLimit")?.parse().ok()?,
			packages,
			decoration,
			theme: get("theme").map(PathBuf::from),
			extra,
		})
	}
}

// Generations.

/// A generation that can be in the boot menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Generation {
	/// The profile, and its name below `system-profiles`.
	pub profile: PathBuf,
	pub number: u64,
	pub closure: PathBuf,
	/// It does not exist yet.
	pub new: bool,
	/// The installer puts it in the menu.
	pub listed: bool,
	/// Why it is not suggested for removal.
	pub kept: Vec<&'static str>,
	/// What only this generation has on the boot partition.
	pub only: u64,
}

/// A generation the user chose to be able to return to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fallback {
	pub profile: PathBuf,
	pub generation: u64,
	/// What it was, since a number can be used again.
	pub closure: PathBuf,
}

#[derive(Default, Serialize, Deserialize)]
struct Fallbacks {
	version: u32,
	fallbacks: Vec<Fallback>,
}

/// The chosen fallback generations in the journal's directory.
pub fn fallbacks(journal: &SnapshotStore) -> Result<Vec<Fallback>, String> {
	let path = journal.dir().join(FALLBACKS);
	match fs::read(&path) {
		Ok(bytes) => serde_json::from_slice::<Fallbacks>(&bytes)
			.map(|file| file.fallbacks)
			.map_err(|e| format!("{} is not valid: {e}", path.display())),
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
		Err(e) => Err(format!("cannot read {}: {e}", path.display())),
	}
}

/// Whether GRUB's installer makes a menu for `profile`. It passes over the
/// ones in `system-profiles` whose name has anything but `\w`.
fn grub_reads(profile: &Path) -> bool {
	let named = profile
		.parent()
		.and_then(Path::file_name)
		.is_some_and(|dir| dir == "system-profiles");
	let name = profile.file_name().unwrap_or_default().as_bytes();
	!named
		|| name
			.iter()
			.all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

/// The profiles a boot loader installer looks at, given one of them.
fn installer_profiles(profile: &Path) -> Vec<PathBuf> {
	let dir = profile.parent().unwrap_or(Path::new("/"));
	let base = if dir
		.file_name()
		.is_some_and(|name| name == "system-profiles")
	{
		dir.parent().unwrap_or(dir)
	} else {
		dir
	};
	let mut found = vec![base.join("system")];
	let mut others: Vec<PathBuf> = fs::read_dir(base.join("system-profiles"))
		.into_iter()
		.flatten()
		.flatten()
		.map(|entry| entry.path())
		.filter(|path| !path.to_string_lossy().ends_with("-link"))
		.collect();
	others.sort();
	found.extend(others);
	if !found.iter().any(|other| other == profile) {
		found.push(profile.to_owned());
	}
	found
}

// The files.

/// One file on the boot partition.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Wanted {
	/// Its name below the boot directory.
	name: String,
	size: u64,
	/// It is written again even when it is there.
	rewritten: bool,
}

/// What one system and its specialisations need.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Needs {
	files: Vec<Wanted>,
	/// One entry of the menu for each.
	entries: Vec<Entry>,
}

/// An entry of the boot menu.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
	/// The `init` it starts, by which the one that is there is known. Its
	/// file is named after a hash of its content.
	init: String,
	/// No less than what the installer writes.
	size: u64,
}

/// The files of the menu entries in `dir`, by the `init` they start.
fn entries_in(dir: &Path) -> BTreeMap<String, Vec<u64>> {
	let mut found: BTreeMap<String, Vec<u64>> = BTreeMap::new();
	for (name, size) in files_in(dir).unwrap_or_default() {
		if !name.starts_with("nixos-") || !name.ends_with(".conf") {
			continue;
		}
		let text = fs::read(dir.join(&name)).unwrap_or_default();
		let text = String::from_utf8_lossy(&text);
		let init = text
			.lines()
			.find_map(|line| line.strip_prefix("options "))
			.and_then(|options| {
				options
					.split_whitespace()
					.find_map(|word| word.strip_prefix("init="))
			})
			.unwrap_or_default();
		found.entry(init.to_owned()).or_default().push(size);
	}
	found
}

/// The name `boot_path` gives a store file.
fn systemd_name(file: &Path, dir: &str) -> Option<String> {
	let mut parts = file.strip_prefix("/nix/store").ok()?.components();
	let store = parts.next()?.as_os_str().to_str()?;
	let name = file.file_name()?.to_str()?;
	Some(if name == store {
		format!("{dir}/{name}.efi")
	} else {
		format!("{dir}/{store}-{name}.efi")
	})
}

/// The files of a system and its specialisations, from its `boot.json`.
fn systemd_needs(closure: &Path, dir: &str, tree: &Tree) -> Result<Needs, String> {
	let path = closure.join("boot.json");
	let text = match tree.read(&path) {
		Ok(text) => text,
		// The builder leaves such a generation out.
		Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Needs::default()),
		Err(e) => return Err(format!("{} cannot be read: {e}", path.display())),
	};
	let spec: Value =
		serde_json::from_str(&text).map_err(|e| format!("{} is not valid: {e}", path.display()))?;
	let mut wanted = Vec::new();
	let mut entries = Vec::new();
	let specialisations = spec["org.nixos.specialisation.v1"]
		.as_object()
		.into_iter()
		.flatten()
		.map(|(name, spec)| (name.as_str(), spec));
	for (specialisation, spec) in std::iter::once(("", &spec)).chain(specialisations) {
		let main = &spec["org.nixos.bootspec.v1"];
		let first = wanted.len();
		let store_file = |value: &Value| -> Result<Option<(String, u64)>, String> {
			let Some(file) = value.as_str() else {
				return Ok(None);
			};
			let found = tree
				.resolve(Path::new(file))
				.and_then(|file| Ok((tree.logical(&file), file.metadata()?.len())))
				.map_err(|e| format!("{file} cannot be read: {e}"))?;
			let name =
				systemd_name(&found.0, dir).ok_or_else(|| format!("{file} is not in the store"))?;
			Ok(Some((name, found.1)))
		};
		let plain = |(name, size)| Wanted {
			name,
			size,
			rewritten: false,
		};
		wanted.extend(store_file(&main["kernel"])?.map(plain));
		if let Some((name, size)) = store_file(&main["initrd"])? {
			wanted.push(match store_file(&main["initrdSecrets"])? {
				None => plain((name, size)),
				Some((secrets, _)) => {
					let hash = Sha256::digest(format!("{name}\n{secrets}"));
					let hash: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
					Wanted {
						name: format!("{dir}/{hash}-initrd.efi"),
						size,
						rewritten: true,
					}
				}
			});
		}
		wanted.extend(store_file(&spec["org.nixos.systemd-boot"]["devicetree"])?.map(plain));
		let length = |value: &Value| value.as_str().map_or(0, str::len);
		let parameters = main["kernelParams"].as_array();
		// The words around these are 176 bytes long.
		let size = 256
			+ specialisation.len()
			+ length(&main["label"])
			+ length(&main["init"])
			+ parameters
				.into_iter()
				.flatten()
				.map(|parameter| length(parameter) + 1)
				.sum::<usize>()
			+ wanted[first..]
				.iter()
				.map(|file| file.name.len())
				.sum::<usize>();
		entries.push(Entry {
			init: main["init"].as_str().unwrap_or_default().to_owned(),
			size: size as u64,
		});
	}
	Ok(Needs {
		files: wanted,
		entries,
	})
}

/// The files of a system and its specialisations, from its links.
fn grub_needs(closure: &Path, tree: &Tree) -> Result<Needs, String> {
	let mut systems = vec![closure.to_owned()];
	let specialisations = closure.join("specialisation");
	systems.extend(
		tree.names(&specialisations)
			.map_err(|e| format!("{} cannot be read: {e}", specialisations.display()))?
			.into_iter()
			.map(|name| specialisations.join(name)),
	);
	let mut wanted = Vec::new();
	let mut entries = Vec::new();
	for system in systems {
		if !tree.exists(&system.join("kernel")) || !tree.exists(&system.join("initrd")) {
			continue;
		}
		entries.push(Entry {
			init: system.join("init").to_string_lossy().into_owned(),
			size: 1024
				+ tree
					.read(&system.join("kernel-params"))
					.map_or(0, |text| text.len() as u64),
		});
		if has_grub_secrets(&system, tree)
			&& let Ok(system) = tree.resolve(&system)
			&& let Some(name) = tree.logical(&system).file_name()
		{
			// How large it is, is known when it was made before.
			wanted.push(Wanted {
				name: format!("kernels/{}-secrets", name.to_string_lossy()),
				size: 0,
				rewritten: true,
			});
		}
		for link in ["kernel", "initrd", "xen.gz"] {
			let link = system.join(link);
			let file = match tree.resolve(&link) {
				Ok(file) => file,
				Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
				Err(e) => return Err(format!("{} cannot be read: {e}", link.display())),
			};
			let size = file
				.metadata()
				.map_err(|e| format!("{} cannot be read: {e}", link.display()))?
				.len();
			let name = tree
				.logical(&file)
				.strip_prefix("/nix/store")
				.ok()
				.and_then(Path::to_str)
				.map(|name| format!("kernels/{}", name.replace('/', "-")))
				.ok_or_else(|| format!("{} is not in the store", link.display()))?;
			wanted.push(Wanted {
				name,
				size,
				rewritten: false,
			});
		}
	}
	Ok(Needs {
		files: wanted,
		entries,
	})
}

/// Whether the initrd of a system gets secrets that are only known when the
/// installer runs.
fn has_grub_secrets(closure: &Path, tree: &Tree) -> bool {
	tree.resolve(&closure.join("append-initrd-secrets"))
		.and_then(|file| file.metadata())
		.is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
}

// The partition.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Space {
	free: u64,
	total: u64,
	block: u64,
	/// Directories and the like take space of it, too.
	overhead: bool,
}

impl Space {
	/// The space to keep for what the file system itself needs. On FAT the
	/// installers used 3 to 17 blocks more than their files, 17 the first
	/// time, when they make the directories. Each new name takes space in a
	/// directory, and does so twice, because files are written under another
	/// name first.
	fn margin(&self, steps: &[Step], changes: &Changes) -> u64 {
		if !self.overhead || !steps.iter().any(|step| matches!(step, Step::Write { .. })) {
			return 0;
		}
		let blocks = if changes.names == 0 { 3 } else { 17 };
		(blocks + changes.names.div_ceil(self.block)) * self.block
	}
}

/// The space of the file system `path` is on, for the root user, whom the
/// installers run as.
fn space(path: &Path) -> io::Result<Space> {
	const EXT: i64 = 0xEF53;
	const TMPFS: i64 = 0x0102_1994;
	let raw = std::ffi::CString::new(path.as_os_str().as_bytes())?;
	let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
	// SAFETY: `raw` is NUL-terminated and `stat` is a valid out parameter,
	// which is only read after statfs filled it.
	let stat = unsafe {
		if libc::statfs(raw.as_ptr(), stat.as_mut_ptr()) != 0 {
			return Err(io::Error::last_os_error());
		}
		stat.assume_init()
	};
	let block = u64::try_from(stat.f_frsize)
		.ok()
		.filter(|size| *size > 0)
		.unwrap_or(4096);
	// Blocks an ext file system reserves are root's to use.
	#[allow(clippy::unnecessary_cast)]
	let free = if stat.f_type as i64 == EXT {
		stat.f_bfree
	} else {
		stat.f_bavail
	};
	Ok(Space {
		free: free * block,
		total: stat.f_blocks * block,
		block,
		#[allow(clippy::unnecessary_cast)]
		overhead: stat.f_type as i64 != TMPFS,
	})
}

/// The bytes root can still write to the file system `path` is on.
pub(crate) fn free(path: &Path) -> io::Result<u64> {
	space(path).map(|space| space.free)
}

/// Whether something is mounted at `path`.
fn is_mounted(path: &Path) -> bool {
	let Ok(path) = path.canonicalize() else {
		return false;
	};
	let escaped = path
		.to_string_lossy()
		.replace('\\', "\\134")
		.replace(' ', "\\040");
	fs::read_to_string("/proc/self/mountinfo").is_ok_and(|mounts| {
		mounts
			.lines()
			.any(|line| line.split(' ').nth(4) == Some(escaped.as_str()))
	})
}

/// The regular files directly in `dir`, by name; none when it is not there.
fn files_in(dir: &Path) -> io::Result<BTreeMap<String, u64>> {
	let mut files = BTreeMap::new();
	let entries = match fs::read_dir(dir) {
		Ok(entries) => entries,
		Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(files),
		Err(e) => return Err(e),
	};
	for entry in entries {
		let entry = entry?;
		let metadata = entry.path().metadata()?;
		if metadata.is_file() {
			files.insert(
				entry.file_name().to_string_lossy().into_owned(),
				metadata.len(),
			);
		}
	}
	Ok(files)
}

/// The files at any depth below `dir`, with their sizes.
fn files_below(dir: &Path) -> Vec<(PathBuf, u64)> {
	let mut found = Vec::new();
	let mut queue = vec![dir.to_owned()];
	while let Some(next) = queue.pop() {
		for entry in fs::read_dir(&next).into_iter().flatten().flatten() {
			let path = entry.path();
			match path.metadata() {
				Ok(metadata) if metadata.is_dir() => queue.push(path),
				Ok(metadata) => found.push((path, metadata.len())),
				Err(_) => {}
			}
		}
	}
	found
}

/// What the installer does to one file system, in its order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
	/// Write a file of this size, which replaces one of the other size once
	/// it is complete.
	Write {
		size: u64,
		replaces: u64,
	},
	Free(u64),
}

/// The lowest free space during `steps`, below zero when it does not
/// suffice, and the free space afterwards.
fn follow(space: Space, steps: &[Step]) -> (i128, i128) {
	let round = |size: u64| i128::from(size.div_ceil(space.block) * space.block);
	let mut free = i128::from(space.free);
	let mut lowest = free;
	for step in steps {
		match *step {
			Step::Write { size, replaces } => {
				free -= round(size);
				lowest = lowest.min(free);
				free += round(replaces);
			}
			Step::Free(size) => free += round(size),
		}
	}
	(lowest, free)
}

/// The estimate for one boot partition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Partition {
	pub path: PathBuf,
	pub mounted: bool,
	pub total: u64,
	pub free: u64,
	/// The files that are copied, each counted once.
	pub added: Vec<(String, u64)>,
	/// Space of files the installer removes.
	pub removed: u64,
	/// Files of generations that are gone, which it removes too late.
	pub stale: u64,
	/// The free space at the fullest moment, and at the end; below zero when
	/// it does not suffice.
	pub lowest: i128,
	pub after: i128,
	/// What has to stay free at the fullest moment, for the file system.
	pub margin: u64,
}

impl Partition {
	pub fn is_short(&self) -> bool {
		self.lowest < i128::from(self.margin)
	}

	pub fn short_by(&self) -> u64 {
		u64::try_from(i128::from(self.margin) - self.lowest).unwrap_or(0)
	}

	fn json(&self) -> Value {
		json!({
			"path": self.path.to_string_lossy(),
			"mounted": self.mounted,
			"total": self.total,
			"free": self.free,
			"added": self.added.iter().map(|(file, size)| json!({ "file": file, "size": size })).collect::<Vec<_>>(),
			"added_size": self.added.iter().map(|(_, size)| size).sum::<u64>(),
			"removed_size": self.removed,
			"stale_size": self.stale,
			"lowest_free": i64::try_from(self.lowest).unwrap_or(i64::MIN),
			"free_after": i64::try_from(self.after).unwrap_or(i64::MIN),
			"margin": self.margin,
			"short_by": self.short_by(),
		})
	}
}

/// How to make room.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Remedy {
	/// Generations to delete, by profile.
	pub delete: BTreeMap<PathBuf, Vec<u64>>,
	/// The files of deleted generations go only when the installer runs.
	pub clean: bool,
	/// Deleting every generation that may go is not enough.
	pub insufficient: bool,
}

impl Remedy {
	/// What to run, in order, for the profile the switch is about.
	pub fn commands(&self, profile: &Path) -> Vec<String> {
		let mut commands: Vec<String> = self
			.delete
			.iter()
			.map(|(profile, numbers)| {
				format!(
					"nix-env --profile {} --delete-generations {}",
					profile.display(),
					numbers
						.iter()
						.map(u64::to_string)
						.collect::<Vec<_>>()
						.join(" ")
				)
			})
			.collect();
		if self.clean {
			commands.push(format!(
				"{}/bin/switch-to-configuration boot",
				profile.display()
			));
		}
		commands
	}
}

/// What is known about the boot partitions before a system is installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assessment {
	pub loader: Option<&'static str>,
	/// Why there is no estimate, and whether that is worth a notice.
	pub reason: Option<(String, bool)>,
	pub partitions: Vec<Partition>,
	pub generations: Vec<Generation>,
	pub remedy: Option<Remedy>,
	/// The chosen fallbacks that the menu would lose, and why.
	pub lost: Vec<String>,
	pub warnings: Vec<String>,
	/// What the installer writes that is not in the estimate.
	pub unknown: Vec<String>,
	profile: PathBuf,
}

/// Where the state of the machine is.
#[derive(Clone, Debug)]
pub struct Machine<'a> {
	pub profile: &'a Path,
	pub current_system: &'a Path,
	pub booted_system: &'a Path,
	pub tree: &'a Tree,
	pub fallbacks: Result<Vec<Fallback>, String>,
}

/// Whether `closure` or one of its specialisations is `system`, and whether
/// that is certain. A generation that cannot be looked into may be the one
/// that runs.
fn contains(closure: &Path, system: Option<&PathBuf>, tree: &Tree) -> Result<bool, ()> {
	let Some(system) = system else {
		return Ok(false);
	};
	if closure == system {
		return Ok(true);
	}
	let dir = closure.join("specialisation");
	let names = match tree.names(&dir) {
		Ok(names) => names,
		Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
		Err(_) => return Err(()),
	};
	Ok(names.iter().any(|name| {
		let link = dir.join(name);
		tree.resolve(&link)
			.is_ok_and(|found| tree.logical(&found) == *system)
			|| fs::read_link(tree.physical(&link)).is_ok_and(|found| found == *system)
	}))
}

fn number_of(profile: &Path, closure: &Path) -> (u64, bool) {
	rebuild::proposed_generation(profile, closure)
}

/// The generations of every profile, with `closure` as the newest of
/// `machine.profile`, and why each is kept.
fn generations(machine: &Machine<'_>, closure: &Path) -> Vec<Generation> {
	let running = fs::read_link(machine.current_system).ok();
	let booted = fs::read_link(machine.booted_system).ok();
	let empty = Vec::new();
	let fallbacks = machine.fallbacks.as_ref().unwrap_or(&empty);
	let mut all = Vec::new();
	for profile in installer_profiles(machine.profile) {
		let (found, current) = profiles::find_generations(&profile).unwrap_or_default();
		let mut of_profile: Vec<Generation> = found
			.into_iter()
			.filter_map(|generation| {
				let closure = fs::read_link(&generation.path).ok()?;
				let mut kept = Vec::new();
				if current == Some(generation.number) {
					kept.push("current");
				}
				Some(Generation {
					profile: profile.clone(),
					number: generation.number,
					closure,
					new: false,
					listed: false,
					kept,
					only: 0,
				})
			})
			.collect();
		if profile == machine.profile {
			let (number, exists) = number_of(&profile, closure);
			match of_profile
				.iter_mut()
				.find(|generation| exists && generation.number == number)
			{
				Some(generation) => generation.kept.push("selected"),
				None => of_profile.push(Generation {
					profile: profile.clone(),
					number,
					closure: closure.to_owned(),
					new: true,
					listed: false,
					kept: vec!["selected"],
					only: 0,
				}),
			}
		}
		of_profile.sort_by_key(|generation| generation.number);
		for generation in &mut of_profile {
			for (system, is) in [(&running, "running"), (&booted, "booted")] {
				match contains(&generation.closure, system.as_ref(), machine.tree) {
					Ok(true) => generation.kept.push(is),
					Ok(false) => {}
					Err(()) if generation.kept.contains(&"unreadable") => {}
					Err(()) => generation.kept.push("unreadable"),
				}
			}
			if fallbacks.iter().any(|fallback| {
				fallback.profile == generation.profile
					&& fallback.generation == generation.number
					&& fallback.closure == generation.closure
			}) {
				generation.kept.push("fallback");
			}
		}
		all.extend(of_profile);
	}
	all
}

/// The estimate for one partition, given the generations that are left.
struct Estimate<'a> {
	loader: &'a Loader,
	/// Which of the GRUB configurations.
	index: usize,
	needs: &'a BTreeMap<PathBuf, Needs>,
	closure: &'a Path,
	tree: &'a Tree,
	space: Space,
	/// What is there now, by name below the boot directory.
	existing: BTreeMap<String, u64>,
	/// GRUB copies kernels to the boot directory.
	copies: bool,
}

/// Which generations the installer puts in the menu, by index.
fn listed(loader: &Loader, index: usize, generations: &[Generation]) -> BTreeSet<usize> {
	let mut by_profile: BTreeMap<&Path, Vec<usize>> = BTreeMap::new();
	for (at, generation) in generations.iter().enumerate() {
		if matches!(loader, Loader::Grub(_)) && !grub_reads(&generation.profile) {
			continue;
		}
		by_profile.entry(&generation.profile).or_default().push(at);
	}
	by_profile
		.into_values()
		.flat_map(|all| {
			let keep = match loader {
				// `configurations[-0:]` is all of them.
				Loader::SystemdBoot(SystemdBoot { limit: 0, .. }) => all.len(),
				Loader::SystemdBoot(loader) => loader.limit,
				Loader::Grub(configs) => configs[index].limit,
				Loader::Unknown { .. } => 0,
			};
			all[all.len().saturating_sub(keep)..].to_vec()
		})
		.collect()
}

impl Estimate<'_> {
	fn boot(&self) -> &Path {
		match self.loader {
			Loader::SystemdBoot(loader) => &loader.boot,
			Loader::Grub(configs) => &configs[self.index].boot,
			Loader::Unknown { .. } => Path::new("/"),
		}
	}

	/// What each system in the menu needs, in the order it is written.
	fn menu(&self, generations: &[Generation]) -> Vec<&Needs> {
		let listed = listed(self.loader, self.index, generations);
		// GRUB's menu starts with the system that is installed.
		let first = matches!(self.loader, Loader::Grub(_)).then_some(self.closure);
		first
			.into_iter()
			.chain(listed.iter().map(|at| generations[*at].closure.as_path()))
			.filter_map(|closure| self.needs.get(closure))
			.collect()
	}

	/// The files that are needed for `generations`, in the order they are
	/// copied, each once.
	fn wanted(&self, generations: &[Generation]) -> Vec<Wanted> {
		let mut seen = BTreeSet::new();
		let mut wanted = Vec::new();
		for file in self
			.menu(generations)
			.into_iter()
			.flat_map(|needs| &needs.files)
		{
			// Secrets are written to the boot directory in any case.
			let copied = self.copies || matches!(self.loader, Loader::SystemdBoot(_));
			if (copied || file.rewritten) && seen.insert(file.name.clone()) {
				wanted.push(file.clone());
			}
		}
		wanted
	}

	/// The installer's steps. With `clean`, the files of generations that are
	/// not in the menu have been removed before.
	fn steps(&self, generations: &[Generation], clean: bool) -> (Vec<Step>, Changes) {
		let wanted = self.wanted(generations);
		let keep: BTreeSet<&str> = wanted.iter().map(|file| file.name.as_str()).collect();
		let unused: u64 = self
			.existing
			.iter()
			.filter(|(name, _)| !keep.contains(name.as_str()))
			.map(|(_, size)| size.div_ceil(self.space.block) * self.space.block)
			.sum();
		let mut changes = Changes::default();
		let mut steps = Vec::new();
		let mut copies = Vec::new();
		for file in &wanted {
			let old = self.existing.get(&file.name).copied();
			match old {
				Some(_) if !file.rewritten => {}
				Some(old) => copies.push(Step::Write {
					// What is there has the secrets, too.
					size: old.max(file.size),
					replaces: old,
				}),
				// Secrets of a size that is not known.
				None if file.size == 0 => {}
				None => {
					changes.add(file.name.clone(), file.size);
					copies.push(Step::Write {
						size: file.size,
						replaces: 0,
					});
				}
			}
		}
		match self.loader {
			Loader::SystemdBoot(loader) => {
				if clean {
					steps.push(Step::Free(unused));
				}
				if loader.esp == loader.boot {
					self.boot_loader(loader, &mut steps, &mut changes);
				}
				if !clean {
					steps.push(Step::Free(unused));
				}
				changes.removed = unused;
				// A generation has one entry, and one more for each of its
				// specialisations.
				let mut there = entries_in(&loader.boot.join("loader/entries"));
				let mut missing = Vec::new();
				for entry in self
					.menu(generations)
					.into_iter()
					.flat_map(|needs| &needs.entries)
				{
					if there.get_mut(&entry.init).and_then(Vec::pop).is_none() {
						missing.push(entry.size);
					}
				}
				steps.extend(there.into_values().flatten().map(Step::Free));
				steps.extend(copies);
				for size in missing {
					changes.name("nixos-.conf".len() + 64);
					steps.push(Step::Write { size, replaces: 0 });
				}
				if loader.esp == loader.boot {
					steps.push(loader_conf(loader));
				}
				let recorded = loader.boot.join(&loader.files).join(".extra-files");
				for (file, _) in files_below(&recorded) {
					let size = file
						.strip_prefix(&recorded)
						.ok()
						.and_then(|name| loader.boot.join(name).metadata().ok())
						.map_or(0, |metadata| metadata.len());
					steps.push(Step::Free(size));
					changes.removed += size.div_ceil(self.space.block) * self.space.block;
				}
				for (from, name) in &loader.extra {
					let recorded = recorded.join(name).exists();
					let old = (!recorded).then(|| loader.boot.join(name));
					self.copy(from, name, old.as_deref(), &mut steps, &mut changes);
				}
			}
			Loader::Grub(configs) => {
				let config = &configs[self.index];
				if clean {
					steps.push(Step::Free(unused));
				} else {
					changes.stale = unused;
				}
				changes.removed = unused;
				for (from, name) in &config.decoration {
					let old = config.boot.join(name);
					self.copy(from, name, Some(&old), &mut steps, &mut changes);
				}
				let old_theme: u64 = files_below(&config.boot.join("theme"))
					.iter()
					.map(|(_, size)| size.div_ceil(self.space.block) * self.space.block)
					.sum();
				steps.push(Step::Free(old_theme));
				if let Some(theme) = &config.theme
					&& let Ok(theme) = self.tree.resolve(theme)
				{
					for (_, size) in files_below(&theme) {
						steps.push(Step::Write { size, replaces: 0 });
					}
				}
				steps.extend(copies);
				for (from, to) in &config.extra {
					let name = to.to_string_lossy();
					self.copy(from, &name, Some(to), &mut steps, &mut changes);
				}
				let menu = config.boot.join("grub/grub.cfg");
				let old = menu.metadata().map_or(0, |metadata| metadata.len());
				let entries: u64 = self
					.menu(generations)
					.into_iter()
					.flat_map(|needs| &needs.entries)
					.map(|entry| entry.size)
					.sum();
				steps.push(Step::Write {
					size: old.max(4096 + entries),
					replaces: old,
				});
				if !clean {
					steps.push(Step::Free(unused));
				}
				for (package, target) in &config.packages {
					self.grub_data(package, &config.boot, &mut steps, &mut changes);
					// The modules replace the ones that are there.
					if config.boot.join("grub").join(target).exists() {
						continue;
					}
					let modules = package.join("lib/grub").join(target);
					let Ok(modules) = self.tree.resolve(&modules) else {
						continue;
					};
					let size: u64 = files_below(&modules)
						.iter()
						.filter(|(file, _)| {
							file.extension().is_some_and(|kind| {
								matches!(kind.to_str(), Some("mod" | "lst" | "img" | "efi"))
							})
						})
						.map(|(_, size)| size.div_ceil(self.space.block) * self.space.block)
						.sum();
					changes.add(format!("grub/{target}"), size);
					steps.push(Step::Write { size, replaces: 0 });
				}
			}
			Loader::Unknown { .. } => {}
		}
		(steps, changes)
	}

	/// The font and the translations `grub-install` copies the first time.
	fn grub_data(&self, package: &Path, boot: &Path, steps: &mut Vec<Step>, changes: &mut Changes) {
		for (from, name, wanted) in [
			("share/grub", "grub/fonts", "unicode.pf2"),
			("share/locale", "grub/locale", "grub.mo"),
		] {
			if boot.join(name).exists() || changes.added.iter().any(|(added, _)| added == name) {
				continue;
			}
			let Ok(dir) = self.tree.resolve(&package.join(from)) else {
				continue;
			};
			let size: u64 = files_below(&dir)
				.iter()
				.filter(|(file, _)| file.file_name().is_some_and(|name| name == wanted))
				.map(|(_, size)| size.div_ceil(self.space.block) * self.space.block)
				.sum();
			if size > 0 {
				changes.add(name.to_owned(), size);
				steps.push(Step::Write { size, replaces: 0 });
			}
		}
	}

	fn copy(
		&self,
		from: &Path,
		name: &str,
		old: Option<&Path>,
		steps: &mut Vec<Step>,
		changes: &mut Changes,
	) {
		let Ok(size) = self
			.tree
			.resolve(from)
			.and_then(|file| Ok(file.metadata()?.len()))
		else {
			changes.unreadable.push(from.to_owned());
			return;
		};
		let old = old
			.and_then(|old| old.metadata().ok())
			.map(|metadata| metadata.len());
		// `copy` and `install` remove what is there before they write.
		steps.push(Step::Free(old.unwrap_or(0)));
		steps.push(Step::Write { size, replaces: 0 });
		if old.is_none() {
			changes.add(name.to_owned(), size);
		}
	}

	/// `bootctl update`, which copies the boot loader to two places when it is
	/// of another version.
	fn boot_loader(&self, loader: &SystemdBoot, steps: &mut Vec<Step>, changes: &mut Changes) {
		boot_loader_steps(loader, self.tree, steps, changes);
	}
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Changes {
	added: Vec<(String, u64)>,
	removed: u64,
	stale: u64,
	unreadable: Vec<PathBuf>,
	/// The bytes the names of new files take in their directories.
	names: u64,
}

impl Changes {
	fn add(&mut self, name: String, size: u64) {
		self.name(name.rsplit('/').next().map_or(0, str::len));
		self.added.push((name, size));
	}

	/// FAT has 32 bytes for each 13 characters, and one more such record.
	fn name(&mut self, length: usize) {
		self.names += 2 * 32 * (length as u64 / 13 + 2);
	}
}

/// Its settings, which are always written again.
fn loader_conf(loader: &SystemdBoot) -> Step {
	let there = loader.esp.join("loader/loader.conf").exists();
	Step::Write {
		size: 1,
		replaces: u64::from(there),
	}
}

/// The version a systemd-boot binary states.
fn loader_info(binary: &[u8]) -> Option<&[u8]> {
	const START: &[u8] = b"#### LoaderInfo: ";
	let at = binary
		.windows(START.len())
		.position(|window| window == START)?;
	let rest = &binary[at + START.len()..];
	let end = rest.windows(5).position(|window| window == b" ####")?;
	Some(&rest[..end])
}

fn boot_loader_steps(
	loader: &SystemdBoot,
	tree: &Tree,
	steps: &mut Vec<Step>,
	changes: &mut Changes,
) {
	let Some(systemd) = &loader.systemd else {
		return;
	};
	let dir = systemd.join("lib/systemd/boot/efi");
	for name in tree.names(&dir).unwrap_or_default() {
		let Some(arch) = name
			.strip_prefix("systemd-boot")
			.and_then(|name| name.strip_suffix(".efi"))
		else {
			continue;
		};
		let Some(new) = tree
			.resolve(&dir.join(&name))
			.ok()
			.and_then(|file| fs::read(file).ok())
		else {
			continue;
		};
		let targets = [
			format!("EFI/systemd/{name}"),
			format!("EFI/BOOT/BOOT{}.EFI", arch.to_uppercase()),
		];
		for target in targets {
			let old = fs::read(loader.esp.join(&target)).ok();
			if let Some(old) = &old
				&& (*old == new
					|| loader_info(old).is_some() && loader_info(old) == loader_info(&new))
			{
				continue;
			}
			steps.push(Step::Write {
				size: new.len() as u64,
				replaces: old.as_ref().map_or(0, |old| old.len() as u64),
			});
			if old.is_none() {
				changes.add(target, new.len() as u64);
			}
		}
	}
}

/// Estimate what installing `closure` as the newest generation of the
/// machine's profile does to the boot partitions. Nothing is written.
pub fn assess(machine: &Machine<'_>, closure: &Path) -> Assessment {
	let (loader, unknown) = Loader::of(closure, machine.tree);
	let mut assessment = Assessment {
		loader: loader.name(),
		reason: None,
		partitions: Vec::new(),
		generations: generations(machine, closure),
		remedy: None,
		lost: Vec::new(),
		warnings: Vec::new(),
		unknown,
		profile: machine.profile.to_owned(),
	};
	if let Err(e) = &machine.fallbacks {
		assessment.warnings.push(format!(
			"the chosen fallback generations are not known: {e}"
		));
	}
	let count = match &loader {
		Loader::Unknown { reason, named } => {
			assessment.reason = Some((reason.clone(), *named));
			return assessment;
		}
		Loader::SystemdBoot(_) => 1,
		Loader::Grub(configs) => configs.len(),
	};

	if let Loader::Grub(configs) = &loader {
		assessment.generations.retain(|generation| {
			generation.profile == machine.profile || grub_reads(&generation.profile)
		});
		if !grub_reads(machine.profile) {
			assessment.warnings.push(format!(
				"GRUB's installer passes over profile {}, because of the characters in its name: only the system that is installed is in the menu",
				machine.profile.display()
			));
		}
		if configs
			.iter()
			.flat_map(|config| &config.packages)
			.any(|(_, target)| target.ends_with("-efi"))
		{
			assessment
				.unknown
				.push("the EFI program of GRUB, when it is on a partition of its own".to_owned());
		}
	}

	let mut needs: BTreeMap<PathBuf, Needs> = BTreeMap::new();
	for generation in &assessment.generations {
		if needs.contains_key(&generation.closure) {
			continue;
		}
		let of = match &loader {
			Loader::SystemdBoot(loader) => {
				systemd_needs(&generation.closure, &loader.files, machine.tree)
			}
			_ => grub_needs(&generation.closure, machine.tree),
		};
		match of {
			Ok(of) => {
				if of.files.iter().any(|file| file.rewritten) {
					assessment.unknown.push(format!(
						"the size of the initrd secrets of generation {}",
						generation.number
					));
				}
				needs.insert(generation.closure.clone(), of);
			}
			Err(e) if generation.closure == closure => {
				assessment.reason = Some((e, true));
				return assessment;
			}
			Err(e) => {
				assessment.unknown.push(format!(
					"the boot files of generation {}: {e}",
					generation.number
				));
				needs.insert(generation.closure.clone(), Needs::default());
			}
		}
	}

	let mut estimates = Vec::new();
	for index in 0..count {
		let (boot, dir) = match &loader {
			Loader::SystemdBoot(loader) => (loader.boot.clone(), loader.files.clone()),
			Loader::Grub(configs) => (configs[index].boot.clone(), "kernels".to_owned()),
			Loader::Unknown { .. } => continue,
		};
		let read = fs::metadata(&boot)
			.and_then(|metadata| Ok((metadata.dev(), files_in(&boot.join(&dir))?, space(&boot)?)));
		let (device, files, space) = match read {
			Ok(read) => read,
			Err(e) => {
				assessment.partitions.clear();
				assessment.reason = Some((format!("{} cannot be read: {e}", boot.display()), true));
				return assessment;
			}
		};
		let copies = match &loader {
			Loader::Grub(configs) => {
				configs[index].copy_kernels
					|| fs::metadata(machine.tree.physical(Path::new("/nix/store")))
						.is_ok_and(|store| store.dev() != device)
			}
			_ => true,
		};
		estimates.push(Estimate {
			loader: &loader,
			index,
			needs: &needs,
			closure,
			tree: machine.tree,
			space,
			existing: files
				.into_iter()
				.map(|(name, size)| (format!("{dir}/{name}"), size))
				.collect(),
			copies,
		});
	}

	for estimate in &estimates {
		let (steps, changes) = estimate.steps(&assessment.generations, false);
		let (lowest, after) = follow(estimate.space, &steps);
		let path = estimate.boot().to_owned();
		let mounted = is_mounted(&path);
		if !mounted && matches!(loader, Loader::SystemdBoot(_)) {
			assessment.warnings.push(format!(
				"nothing is mounted at {}, which the installer refuses; mount the boot partition first",
				path.display()
			));
		}
		assessment.unknown.extend(
			changes
				.unreadable
				.iter()
				.map(|file| format!("the size of {}, which cannot be read", file.display())),
		);
		assessment.partitions.push(Partition {
			mounted,
			path,
			total: estimate.space.total,
			free: estimate.space.free,
			margin: estimate.space.margin(&steps, &changes),
			added: changes.added,
			removed: changes.removed,
			stale: changes.stale,
			lowest,
			after,
		});
	}
	if let Loader::SystemdBoot(loader) = &loader
		&& loader.esp != loader.boot
	{
		match space(&loader.esp) {
			Ok(space) => {
				let (mut steps, mut changes) = (Vec::new(), Changes::default());
				boot_loader_steps(loader, machine.tree, &mut steps, &mut changes);
				steps.push(loader_conf(loader));
				let (lowest, after) = follow(space, &steps);
				assessment.partitions.push(Partition {
					path: loader.esp.clone(),
					mounted: is_mounted(&loader.esp),
					total: space.total,
					free: space.free,
					margin: space.margin(&steps, &changes),
					added: changes.added,
					removed: 0,
					stale: 0,
					lowest,
					after,
				});
			}
			Err(e) => assessment.unknown.push(format!(
				"the space of {}, which cannot be read: {e}",
				loader.esp.display()
			)),
		}
	}

	// What each generation has for itself.
	let menu: BTreeSet<usize> = (0..count)
		.flat_map(|index| listed(&loader, index, &assessment.generations))
		.collect();
	let mut users: BTreeMap<&str, BTreeSet<usize>> = BTreeMap::new();
	for at in &menu {
		let closure = &assessment.generations[*at].closure;
		for file in needs.get(closure).into_iter().flat_map(|of| &of.files) {
			users.entry(&file.name).or_default().insert(*at);
		}
	}
	let mut only = vec![0; assessment.generations.len()];
	for at in &menu {
		let mut seen = BTreeSet::new();
		let closure = &assessment.generations[*at].closure;
		for file in needs.get(closure).into_iter().flat_map(|of| &of.files) {
			if users
				.get(file.name.as_str())
				.is_some_and(|by| by.len() == 1)
				&& seen.insert(&file.name)
				&& estimates.iter().any(|estimate| estimate.copies)
			{
				only[*at] += file.size;
			}
		}
	}
	for (at, generation) in assessment.generations.iter_mut().enumerate() {
		generation.listed = menu.contains(&at);
		generation.only = only[at];
	}

	for generation in &assessment.generations {
		let passed_over = matches!(loader, Loader::Grub(_)) && !grub_reads(&generation.profile);
		if generation.listed || generation.kept.is_empty() || passed_over {
			continue;
		}
		let text = format!(
			"generation {} ({}) would not be in the boot menu any more, because the configuration limits how many are",
			generation.number,
			generation.kept.join(", ")
		);
		if generation.kept.contains(&"fallback") {
			assessment.lost.push(text);
		} else {
			assessment.warnings.push(text);
		}
	}
	for fallback in machine.fallbacks.iter().flatten() {
		if fallback.profile == machine.profile
			&& !assessment.generations.iter().any(|generation| {
				generation.number == fallback.generation && generation.closure == fallback.closure
			}) {
			assessment.warnings.push(format!(
				"generation {}, a chosen fallback, does not exist any more",
				fallback.generation
			));
		}
	}

	let short = |generations: &[Generation], clean: bool| {
		estimates.iter().any(|estimate| {
			let (steps, changes) = estimate.steps(generations, clean);
			let margin = estimate.space.margin(&steps, &changes);
			follow(estimate.space, &steps).0 < i128::from(margin)
		})
	};
	if assessment.is_short() {
		assessment.remedy = Some(remedy(&loader, &assessment.generations, &short));
	} else {
		// The next kernel needs as much again.
		let next: u64 = needs
			.get(closure)
			.into_iter()
			.flat_map(|of| &of.files)
			.map(|file| file.size)
			.sum();
		for partition in assessment.partitions.iter().take(count) {
			if next > 0 && partition.after < i128::from(next) && !partition.added.is_empty() {
				assessment.warnings.push(format!(
					"{} will have {} left, which is less than another kernel and initrd of this size need",
					partition.path.display(),
					signed(partition.after)
				));
			}
		}
	}
	assessment
}

/// The oldest generations that have to go for the rest to fit.
fn remedy(
	loader: &Loader,
	generations: &[Generation],
	short: &dyn Fn(&[Generation], bool) -> bool,
) -> Remedy {
	// The files of a deleted generation are in GRUB's way until it is
	// installed once more; systemd-boot's builder removes them first.
	let clean = matches!(loader, Loader::Grub(_));
	let without = |gone: &BTreeSet<usize>| -> Vec<Generation> {
		generations
			.iter()
			.enumerate()
			.filter(|(at, _)| !gone.contains(at))
			.map(|(_, generation)| generation.clone())
			.collect()
	};
	let mut gone = BTreeSet::new();
	let mut candidates: Vec<usize> = (0..generations.len())
		.filter(|at| generations[*at].kept.is_empty())
		.collect();
	candidates.sort_by_key(|at| generations[*at].number);
	let mut insufficient = short(&without(&gone), clean);
	for at in candidates {
		if !insufficient {
			break;
		}
		gone.insert(at);
		insufficient = short(&without(&gone), clean);
	}
	if !insufficient {
		// One whose files another generation shares made no difference.
		for at in gone.clone() {
			gone.remove(&at);
			if short(&without(&gone), clean) {
				gone.insert(at);
			}
		}
	}
	let mut delete: BTreeMap<PathBuf, Vec<u64>> = BTreeMap::new();
	for at in gone {
		delete
			.entry(generations[at].profile.clone())
			.or_default()
			.push(generations[at].number);
	}
	Remedy {
		delete,
		clean,
		insufficient,
	}
}

fn signed(bytes: i128) -> String {
	match u64::try_from(bytes) {
		Ok(bytes) => format_bytes(bytes),
		Err(_) => "nothing".to_owned(),
	}
}

impl Assessment {
	pub fn is_short(&self) -> bool {
		self.partitions.iter().any(Partition::is_short)
	}

	/// Whether installing the system has to be refused.
	pub fn refuses(&self) -> bool {
		self.is_short() || !self.lost.is_empty()
	}

	fn status(&self) -> &'static str {
		if self.reason.is_some() {
			"unknown"
		} else if self.is_short() {
			"short"
		} else {
			"fits"
		}
	}

	/// What to say when the system is activated all the same, because it is
	/// the way back.
	pub fn warning(&self) -> Option<String> {
		if self.reason.is_some() || !self.refuses() {
			return None;
		}
		let (message, help) = self.explain();
		Some(format!(
			"{message}; this does not stop here, but installing the boot loader can fail; {}",
			help.join("; ")
		))
	}

	/// The refusal, and what to do about it.
	pub fn refusal(&self) -> (String, String) {
		let (message, mut help) = self.explain();
		help.push("--ignore-boot-space goes on anyway".to_owned());
		(message, help.join("; "))
	}

	fn explain(&self) -> (String, Vec<String>) {
		let mut message: Vec<String> = self
			.partitions
			.iter()
			.filter(|partition| partition.is_short())
			.map(|partition| {
				let mut text = format!(
					"{} is {} short of the space for the new generation: {} are free and {} are copied there",
					partition.path.display(),
					format_bytes(partition.short_by()),
					format_bytes(partition.free),
					format_bytes(partition.added.iter().map(|(_, size)| size).sum()),
				);
				if partition.stale > 0 {
					text.push_str(&format!(
						", before {} of files that are not needed any more are removed",
						format_bytes(partition.stale)
					));
				}
				if partition.margin > 0 {
					text.push_str(&format!(
						", and {} are kept for the file system itself",
						format_bytes(partition.margin)
					));
				}
				text
			})
			.collect();
		message.extend(self.lost.iter().cloned());
		let mut help = Vec::new();
		if let Some(remedy) = &self.remedy {
			let commands = remedy.commands(&self.profile);
			if remedy.insufficient {
				help.push(format!(
					"deleting every generation that is not running, booted, current or a chosen fallback does not make enough room; {}",
					if commands.is_empty() {
						"nothing else can be removed here, so the partition has to be larger or the kernel and initrd smaller".to_owned()
					} else {
						format!("it takes `{}` and a larger partition, a smaller initrd, or one fallback less", commands.join("`, then `"))
					}
				));
			} else {
				help.push(format!(
					"make room with `{}`, then run the command again",
					commands.join("`, then `")
				));
			}
		}
		if !self.lost.is_empty() {
			help.push(
				"raise the configurationLimit of the boot loader, or give up the fallback with `noxi system fallback remove`"
					.to_owned(),
			);
		}
		(message.join("; "), help)
	}

	pub fn json(&self) -> Value {
		json!({
			"status": self.status(),
			"loader": self.loader,
			"reason": self.reason.as_ref().map(|(reason, _)| reason),
			"partitions": self.partitions.iter().map(Partition::json).collect::<Vec<_>>(),
			"generations": self.generations.iter().map(|generation| json!({
				"profile": generation.profile.to_string_lossy(),
				"generation": generation.number,
				"closure": generation.closure.to_string_lossy(),
				"new": generation.new,
				// Without an estimate nobody asked what the menu gets.
				"in_menu": self.reason.is_none().then_some(generation.listed),
				"kept_because": generation.kept,
				"own_size": generation.only,
			})).collect::<Vec<_>>(),
			"remedy": self.remedy.as_ref().map(|remedy| json!({
				"sufficient": !remedy.insufficient,
				"delete": remedy.delete.iter().map(|(profile, generations)| json!({
					"profile": profile.to_string_lossy(),
					"generations": generations,
				})).collect::<Vec<_>>(),
				"commands": remedy.commands(&self.profile),
			})),
			"fallbacks_lost": self.lost,
			"warnings": self.warnings,
			"not_included": self.unknown,
		})
	}

	/// The report as lines of text.
	pub fn lines(&self) -> Vec<String> {
		let mut lines = Vec::new();
		if let Some((reason, _)) = &self.reason {
			lines.push(format!("Boot partition: not known, {reason}"));
			return lines;
		}
		for partition in &self.partitions {
			lines.push(format!(
				"Boot partition {}: {} of {} free, {} left after the installation{}",
				partition.path.display(),
				format_bytes(partition.free),
				format_bytes(partition.total),
				signed(partition.after),
				if partition.is_short() {
					format!(
						"; it is {} short while files are copied{}",
						format_bytes(partition.short_by()),
						if partition.margin > 0 {
							format!(
								", with {} for the file system itself",
								format_bytes(partition.margin)
							)
						} else {
							String::new()
						}
					)
				} else {
					String::new()
				}
			));
			for (file, size) in &partition.added {
				lines.push(format!("  + {file}, {}", format_bytes(*size)));
			}
			if partition.removed > 0 {
				lines.push(format!(
					"  - files that are not needed any more, {}",
					format_bytes(partition.removed)
				));
			}
		}
		for text in self.lost.iter().chain(&self.warnings) {
			lines.push(format!("  {text}"));
		}
		if self.is_short() {
			lines.push(format!("  {}", self.refusal().1));
		}
		for text in &self.unknown {
			lines.push(format!("  not included: {text}"));
		}
		lines
	}

	/// The generations, with what each has for itself.
	fn generation_lines(&self) -> Vec<String> {
		self.generations
			.iter()
			.map(|generation| {
				let mut text = format!("  {}", generation.number);
				if generation.profile != self.profile {
					text.push_str(&format!(" of {}", generation.profile.display()));
				}
				if self.reason.is_none() {
					text.push_str(&if generation.listed {
						format!(": {} of its own", format_bytes(generation.only))
					} else {
						": not in the menu".to_owned()
					});
				}
				if generation.new {
					text.push_str(", new");
				}
				if !generation.kept.is_empty() {
					text.push_str(&format!(" ({})", generation.kept.join(", ")));
				}
				text
			})
			.collect()
	}
}

/// The link to the booted system.
pub fn booted_system() -> PathBuf {
	std::env::var_os(BOOTED_SYSTEM_ENV)
		.filter(|path| !path.is_empty())
		.map_or_else(|| BOOTED_SYSTEM.into(), PathBuf::from)
}

/// [`assess`] for the machine of a rebuild.
pub(crate) fn of_rebuild(
	options: &RebuildOptions,
	journal: Option<&SnapshotStore>,
	closure: &Path,
) -> Assessment {
	assess(
		&Machine {
			profile: &options.profile,
			current_system: &options.current_system,
			booted_system: &booted_system(),
			tree: &options.builder.tree(),
			fallbacks: journal.map_or_else(|| Ok(Vec::new()), fallbacks),
		},
		closure,
	)
}

// The command line.

struct Arguments {
	json: bool,
	store_path: Option<PathBuf>,
	operands: Vec<String>,
	options: Box<RebuildOptions>,
}

/// Parse the flags both commands take. The profile and the environment mean
/// what they mean to `noxi system switch`.
fn parse(args: Vec<String>, operands: bool) -> Result<Option<Arguments>, String> {
	let mut passed = Vec::new();
	let (mut json, mut store_path, mut rest) = (false, None, Vec::new());
	let mut args = args.into_iter();
	while let Some(arg) = args.next() {
		let mut value = || {
			args.next()
				.ok_or_else(|| format!("flag '{arg}' requires an argument"))
		};
		match arg.as_str() {
			"--help" | "-h" => return Ok(None),
			"--json" => json = true,
			"--profile" | "--profile-name" | "-p" => {
				let value = value()?;
				passed.extend([arg, value]);
			}
			"--store-path" if !operands => store_path = Some(PathBuf::from(value()?)),
			flag if flag.starts_with('-') => return Err(format!("unknown flag '{flag}'")),
			_ if operands => rest.push(arg),
			operand => return Err(format!("unexpected argument '{operand}'")),
		}
	}
	Ok(Some(Arguments {
		json,
		store_path,
		operands: rest,
		options: rebuild::machine_options(passed)?,
	}))
}

fn usage(message: &str, usage: &str, err: &mut dyn Write) -> ExitCode {
	let _ = writeln!(err, "error: {message}\n{usage}");
	ExitCode::from(2)
}

/// Run `noxi system boot-space`.
pub fn main(args: Vec<String>, out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
	let args = match parse(args, false) {
		Ok(Some(args)) => args,
		Ok(None) => {
			let _ = writeln!(out, "{USAGE}");
			return ExitCode::SUCCESS;
		}
		Err(message) => return usage(&message, USAGE, err),
	};
	let options = &args.options;
	let styling = Styling::for_stderr();
	let closure = match args
		.store_path
		.clone()
		.or_else(|| rebuild::profile_target(&options.profile))
	{
		Some(closure) => closure,
		None => {
			return crate::fail(
				err,
				&styling,
				Some(codes::BOOT_SPACE),
				&format!("profile {} has no system", options.profile.display()),
			);
		}
	};
	let program = closure.join("bin/switch-to-configuration");
	if !CompatBuilder.tree().exists(&program) {
		return crate::fail(
			err,
			&styling,
			Some(codes::BOOT_SPACE),
			&format!("{} is not a system", closure.display()),
		);
	}
	let journal = rebuild::open_journal(&options.journal).and_then(Result::ok);
	let assessment = of_rebuild(options, journal.as_ref(), &closure);
	let written = if args.json {
		writeln!(out, "{}", assessment.json())
	} else {
		assessment
			.lines()
			.into_iter()
			.chain(std::iter::once("Generations:".to_owned()))
			.chain(assessment.generation_lines())
			.try_for_each(|line| writeln!(out, "{line}"))
	};
	if written.is_err() || assessment.refuses() {
		return ExitCode::FAILURE;
	}
	ExitCode::SUCCESS
}

/// Run `noxi system fallback`.
pub fn fallback_main(args: Vec<String>, out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
	let args = match parse(args, true) {
		Ok(Some(args)) => args,
		Ok(None) => {
			let _ = writeln!(out, "{FALLBACK_USAGE}");
			return ExitCode::SUCCESS;
		}
		Err(message) => return usage(&message, FALLBACK_USAGE, err),
	};
	let (command, operands) = match args.operands.split_first() {
		None => ("list", &[][..]),
		Some((command, operands)) => (command.as_str(), operands),
	};
	let numbers = operands
		.iter()
		.map(|number| {
			number
				.parse::<u64>()
				.map_err(|_| format!("'{number}' is not a generation number"))
		})
		.collect::<Result<Vec<_>, _>>();
	let numbers = match (command, numbers) {
		(_, Err(message)) => return usage(&message, FALLBACK_USAGE, err),
		("list", Ok(numbers)) if numbers.is_empty() => numbers,
		("add" | "remove", Ok(numbers)) if !numbers.is_empty() => numbers,
		("add" | "remove", _) => return usage("name a generation", FALLBACK_USAGE, err),
		("list", _) => return usage("'list' takes no generation", FALLBACK_USAGE, err),
		_ => {
			return usage(&format!("unknown command '{command}'"), FALLBACK_USAGE, err);
		}
	};
	match change_fallbacks(&args.options, command, &numbers) {
		Ok(all) => {
			let mine = all
				.iter()
				.filter(|fallback| fallback.profile == args.options.profile);
			let written = if args.json {
				let list: Vec<Value> = mine
					.map(|fallback| {
						json!({
							"profile": fallback.profile.to_string_lossy(),
							"generation": fallback.generation,
							"closure": fallback.closure.to_string_lossy(),
							"exists": exists(fallback),
						})
					})
					.collect();
				writeln!(out, "{}", json!({ "fallbacks": list }))
			} else {
				let lines: Vec<String> = mine
					.map(|fallback| {
						format!(
							"generation {}: {}{}",
							fallback.generation,
							fallback.closure.display(),
							if exists(fallback) {
								""
							} else {
								" (does not exist any more)"
							}
						)
					})
					.collect();
				if lines.is_empty() {
					writeln!(out, "no fallback generation is chosen")
				} else {
					writeln!(out, "{}", lines.join("\n"))
				}
			};
			if written.is_ok() {
				ExitCode::SUCCESS
			} else {
				ExitCode::FAILURE
			}
		}
		Err(message) => crate::fail(
			err,
			&Styling::for_stderr(),
			Some(codes::ROLLBACK_TARGET),
			&message,
		),
	}
}

fn exists(fallback: &Fallback) -> bool {
	generation_closure(&fallback.profile, fallback.generation).as_ref() == Some(&fallback.closure)
}

fn generation_closure(profile: &Path, number: u64) -> Option<PathBuf> {
	fs::read_link(rebuild::generation_link(profile, number)).ok()
}

fn change_fallbacks(
	options: &RebuildOptions,
	command: &str,
	numbers: &[u64],
) -> Result<Vec<Fallback>, String> {
	let journal = match rebuild::open_journal(&options.journal) {
		Some(Ok(journal)) => journal,
		Some(Err(e)) => return Err(e.to_string()),
		None => return Err("there is no snapshot journal".to_owned()),
	};
	if command == "list" {
		return fallbacks(&journal);
	}
	let profile = &options.profile;
	journal
		.locked(|| {
			let mut all = fallbacks(&journal)?;
			for number in numbers {
				let same = |fallback: &Fallback| {
					fallback.profile == *profile && fallback.generation == *number
				};
				if command == "add" {
					let closure = generation_closure(profile, *number).ok_or_else(|| {
						format!(
							"generation {number} of profile {} does not exist",
							profile.display()
						)
					})?;
					all.retain(|fallback| !same(fallback));
					all.push(Fallback {
						profile: profile.clone(),
						generation: *number,
						closure,
					});
				} else {
					let before = all.len();
					all.retain(|fallback| !same(fallback));
					if all.len() == before {
						return Err(format!("generation {number} is not a chosen fallback"));
					}
				}
			}
			all.sort_by(|a, b| (&a.profile, a.generation).cmp(&(&b.profile, b.generation)));
			let file = Fallbacks {
				version: 1,
				fallbacks: all,
			};
			journal
				.write_json(FALLBACKS, &file)
				.map_err(|e| e.to_string())?;
			Ok(file.fallbacks)
		})
		.map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_installers_state_their_configuration() {
		let builder = "EFI_SYS_MOUNT_POINT = Path(\"/efi\")\nBOOT_MOUNT_POINT = Path(\"/boot\")\nLOADER_CONF = EFI_SYS_MOUNT_POINT / \"loader/loader.conf\"\nNIXOS_DIR = Path(\n    \"/EFI/nixos\".strip(\"/\")\n)\nCONFIGURATION_LIMIT = int(\"5\")\nSYSTEMD = \"/nix/store/x-systemd\"\n";
		let loader = SystemdBoot::parse(builder, &Tree::default(), &mut Vec::new()).unwrap();
		assert_eq!(loader.esp, Path::new("/efi"));
		assert_eq!(loader.boot, Path::new("/boot"));
		assert_eq!((loader.files.as_str(), loader.limit), ("EFI/nixos", 5));
		// The builder of older releases has the same names without `Path`.
		let older = "EFI_SYS_MOUNT_POINT = \"/boot\"\nNIXOS_DIR = \"/EFI/nixos\"\nCONFIGURATION_LIMIT = int(\"0\")\n";
		let loader = SystemdBoot::parse(older, &Tree::default(), &mut Vec::new()).unwrap();
		assert_eq!(loader.boot, Path::new("/boot"));

		let xml = "<expr>\n  <attrs>\n    <attr name=\"bootPath\">\n      <string value=\"/boot\" />\n    </attr>\n    <attr name=\"configurationLimit\">\n      <int value=\"100\" />\n    </attr>\n    <attr name=\"copyKernels\">\n      <bool value=\"false\" />\n    </attr>\n    <attr name=\"splashImage\">\n      <string value=\"/nix/store/x-a&amp;b.jpg\" />\n    </attr>\n    <attr name=\"extraPrepareConfig\">\n      <string value=\"/nix/store/c/bin/install -Dp '/nix/store/m.bin' '/boot'/'m.bin'&#xA;\" />\n    </attr>\n  </attrs>\n</expr>\n";
		let mut unknown = Vec::new();
		let grub = Grub::parse(xml, &mut unknown).unwrap();
		assert_eq!((grub.limit, grub.copy_kernels), (100, false));
		assert_eq!(
			grub.decoration,
			[(
				PathBuf::from("/nix/store/x-a&b.jpg"),
				"background.jpeg".to_owned()
			)]
		);
		assert_eq!(
			grub.extra,
			[(
				PathBuf::from("/nix/store/m.bin"),
				PathBuf::from("/boot/m.bin")
			)]
		);
		assert!(unknown.is_empty(), "{unknown:?}");
	}

	#[test]
	fn files_are_named_as_the_builder_names_them() {
		let name = |path: &str| systemd_name(Path::new(path), "EFI/nixos").unwrap();
		assert_eq!(
			name("/nix/store/abc-linux-6.1/bzImage"),
			"EFI/nixos/abc-linux-6.1-bzImage.efi"
		);
		assert_eq!(name("/nix/store/abc-initrd"), "EFI/nixos/abc-initrd.efi");
	}

	#[test]
	fn a_file_system_needs_space_for_itself() {
		let mut space = Space {
			free: 0,
			total: 0,
			block: 512,
			overhead: true,
		};
		let write = [Step::Write {
			size: 1,
			replaces: 0,
		}];
		let mut changes = Changes::default();
		assert_eq!(space.margin(&[], &changes), 0, "nothing is written");
		assert_eq!(space.margin(&write, &changes), 3 * 512);
		// The first installation took 17 blocks more than its files.
		changes.add("EFI/nixos/abc-linux-6.1-bzImage.efi".to_owned(), 1);
		assert_eq!(space.margin(&write, &changes), 18 * 512);
		space.overhead = false;
		assert_eq!(space.margin(&write, &changes), 0);

		let partition = |lowest, margin| Partition {
			path: PathBuf::new(),
			mounted: true,
			total: 0,
			free: 0,
			added: Vec::new(),
			removed: 0,
			stale: 0,
			lowest,
			after: lowest,
			margin,
		};
		assert!(partition(511, 512).is_short());
		assert_eq!(partition(500, 512).short_by(), 12);
		assert!(!partition(512, 512).is_short());
	}

	#[test]
	fn grub_reads_the_profiles_its_installer_does() {
		for (path, read) in [
			("/nix/var/nix/profiles/system", true),
			("/nix/var/nix/profiles/system-profiles/test_1", true),
			("/nix/var/nix/profiles/system-profiles/with-dash", false),
		] {
			assert_eq!(grub_reads(Path::new(path)), read, "{path}");
		}
	}

	#[test]
	fn a_file_that_is_replaced_needs_its_space_twice_for_a_moment() {
		let space = Space {
			free: 10,
			total: 100,
			block: 1,
			overhead: false,
		};
		let write = |size, replaces| Step::Write { size, replaces };
		assert_eq!(follow(space, &[write(8, 8)]), (2, 10));
		assert_eq!(follow(space, &[write(12, 12)]), (-2, 10));
		// The order decides.
		assert_eq!(follow(space, &[Step::Free(5), write(12, 0)]), (3, 3));
		assert_eq!(follow(space, &[write(12, 0), Step::Free(5)]), (-2, 3));
	}
}
