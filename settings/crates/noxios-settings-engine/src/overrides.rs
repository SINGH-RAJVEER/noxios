//! The generated module for packages that need more than `pkgs.<name>`:
//! packages given priority over another that provides the same file, and
//! packages pinned to an older nixpkgs while the current one fails to build
//! them.
//!
//! What the module holds is stored as JSON on its marker line, so reading it
//! back never parses Nix.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::preflight::LockedNixpkgs;

const HEADER: &str = "# Managed by noxios-settings. Do not edit by hand.";
const MARKER: &str = "# noxios-settings:overrides ";

/// Every override for one target.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Overrides {
	/// Packages that win file collisions (`lib.hiPrio`). They stay in the
	/// package manifest; this only adds the priority.
	#[serde(default)]
	pub priorities: BTreeSet<String>,
	/// Packages taken from an older nixpkgs, by attribute. They are left out
	/// of the package manifest while pinned.
	#[serde(default)]
	pub pins: BTreeMap<String, LockedNixpkgs>,
}

impl Overrides {
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.priorities.is_empty() && self.pins.is_empty()
	}
}

/// Renders the module. `home` picks `home.packages` over
/// `environment.systemPackages`.
#[must_use]
pub fn render(overrides: &Overrides, home: bool) -> String {
	let option = if home {
		"home.packages"
	} else {
		"environment.systemPackages"
	};
	let json = serde_json::to_string(overrides).unwrap_or_else(|_| "{}".into());
	let mut sources: Vec<&LockedNixpkgs> = Vec::new();
	for locked in overrides.pins.values() {
		if !sources.contains(&locked) {
			sources.push(locked);
		}
	}
	let mut bindings = String::new();
	for (index, locked) in sources.iter().enumerate() {
		bindings.push_str(&format!("\tpinned{index} = {};\n", locked.import_expr()));
	}
	let mut entries = String::new();
	for attr in &overrides.priorities {
		entries.push_str(&format!("\t\t(lib.hiPrio pkgs.{attr})\n"));
	}
	for (attr, locked) in &overrides.pins {
		let index = sources
			.iter()
			.position(|source| *source == locked)
			.unwrap_or_default();
		entries.push_str(&format!("\t\tpinned{index}.{attr}\n"));
	}
	let body = if bindings.is_empty() {
		format!("{{\n\t{option} = [\n{entries}\t];\n}}\n")
	} else {
		format!("let\n{bindings}in\n{{\n\t{option} = [\n{entries}\t];\n}}\n")
	};
	format!("{HEADER}\n{MARKER}{json}\n{{ lib, pkgs, ... }}:\n{body}")
}

/// Reads what a rendered module holds.
pub fn parse(raw: &str) -> Result<Overrides> {
	let json = raw
		.lines()
		.find_map(|line| line.strip_prefix(MARKER))
		.with_context(|| format!("it has no `{}` line", MARKER.trim_end()))?;
	serde_json::from_str(json)
		.with_context(|| format!("its `{}` line is not valid", MARKER.trim_end()))
}

pub struct OverridesFile {
	path: PathBuf,
}

impl OverridesFile {
	pub fn new(path: impl Into<PathBuf>) -> Self {
		Self { path: path.into() }
	}

	pub fn path(&self) -> &Path {
		&self.path
	}

	pub fn load(&self) -> Result<Overrides> {
		if !self.path.exists() {
			return Ok(Overrides::default());
		}
		let raw = fs::read_to_string(&self.path)
			.with_context(|| format!("reading {}", self.path.display()))?;
		parse(&raw).with_context(|| format!("reading {}", self.path.display()))
	}

	/// Reads the module before changing it, with the bytes it had. Refuses a
	/// module that would not be written back exactly as it is, because
	/// rewriting it would lose whatever made it differ.
	pub fn load_for_edit(
		&self,
		home: bool,
		style: &noxios_settings_config::NixFormat,
	) -> Result<(Overrides, Option<Vec<u8>>)> {
		let raw = match fs::read(&self.path) {
			Ok(raw) => raw,
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
				return Ok((Overrides::default(), None));
			}
			Err(error) => {
				return Err(error).with_context(|| format!("reading {}", self.path.display()));
			}
		};
		let overrides = parse(&String::from_utf8_lossy(&raw)).with_context(|| {
			format!(
				"{} cannot be read back, so changing it would lose its pins; fix or delete the file",
				self.path.display()
			)
		})?;
		let expected = crate::dendritic::rendered(&self.path, render(&overrides, home), style)?;
		anyhow::ensure!(
			expected.as_bytes() == raw,
			"{} was edited by hand; move those edits to another module or delete the file, because this change would overwrite them",
			self.path.display()
		);
		Ok((overrides, Some(raw)))
	}

	/// Writes the module if it still has the bytes `previous` that
	/// [`Self::load_for_edit`] returned.
	pub fn write_over(
		&self,
		previous: Option<&[u8]>,
		overrides: &Overrides,
		home: bool,
		style: &noxios_settings_config::NixFormat,
	) -> Result<()> {
		anyhow::ensure!(
			fs::read(&self.path).ok().as_deref() == previous,
			"{} changed while this change was prepared; run it again",
			self.path.display()
		);
		self.write(overrides, home, style)
	}

	pub fn write(
		&self,
		overrides: &Overrides,
		home: bool,
		style: &noxios_settings_config::NixFormat,
	) -> Result<()> {
		crate::dendritic::write(&self.path, render(overrides, home), style)
			.with_context(|| format!("writing {}", self.path.display()))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn priorities_and_pins_render_and_read_back() {
		let locked = LockedNixpkgs {
			owner: "NixOS".into(),
			repo: "nixpkgs".into(),
			rev: "ef34".into(),
			nar_hash: "sha256-x=".into(),
		};
		let overrides = Overrides {
			priorities: ["fd".to_string()].into(),
			pins: [
				("zed-editor".to_string(), locked.clone()),
				("python3Packages.foo".to_string(), locked),
			]
			.into(),
		};
		let rendered = render(&overrides, false);
		assert_eq!(parse(&rendered).unwrap(), overrides);
		assert!(rendered.contains("\t\t(lib.hiPrio pkgs.fd)\n"));
		assert!(rendered.contains("\t\tpinned0.zed-editor\n"));
		assert!(rendered.contains("\t\tpinned0.python3Packages.foo\n"));
		assert_eq!(rendered.matches("fetchTree").count(), 1);
		assert!(rendered.contains("environment.systemPackages = ["));
		assert!(render(&Overrides::default(), true).contains("home.packages = [\n\t];"));
	}

	#[test]
	fn a_module_that_would_not_render_back_is_refused() {
		let dir = tempfile::tempdir().unwrap();
		let file = OverridesFile::new(dir.path().join("overrides.nix"));
		let style = noxios_settings_config::NixFormat::default();
		let locked = LockedNixpkgs {
			owner: "NixOS".into(),
			repo: "nixpkgs".into(),
			rev: "ef34".into(),
			nar_hash: "sha256-x=".into(),
		};
		let overrides = Overrides {
			pins: [("finder".to_string(), locked)].into(),
			..Overrides::default()
		};
		assert_eq!(
			file.load_for_edit(false, &style).unwrap(),
			(Overrides::default(), None)
		);
		file.write(&overrides, false, &style).unwrap();
		let (read, previous) = file.load_for_edit(false, &style).unwrap();
		assert_eq!(read, overrides);
		let written = std::fs::read_to_string(file.path()).unwrap();

		let edited = written.replace(
			"\t\tpinned0.finder\n",
			"\t\tpinned0.finder\n\t\tpkgs.viewer # mine\n",
		);
		assert_ne!(edited, written);
		std::fs::write(file.path(), &edited).unwrap();
		let error = file.load_for_edit(false, &style).unwrap_err().to_string();
		assert!(error.contains("edited by hand"), "{error}");
		// Nor is a module that changed after it was read overwritten.
		let error = file
			.write_over(previous.as_deref(), &overrides, false, &style)
			.unwrap_err()
			.to_string();
		assert!(error.contains("changed while"), "{error}");
		assert_eq!(std::fs::read_to_string(file.path()).unwrap(), edited);

		let broken = written.replace("{\"priorities\"", "{\"priorities\"!");
		assert_ne!(broken, written);
		std::fs::write(file.path(), &broken).unwrap();
		let error = format!("{:#}", file.load_for_edit(false, &style).unwrap_err());
		assert!(error.contains("cannot be read back"), "{error}");
		assert!(file.load().is_err());
	}
}
