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
use rnix::{SyntaxKind as Kind, SyntaxNode};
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

/// Reads what the Nix code of a rendered module holds, for a module whose
/// marker line is damaged. The caller has to check that the result renders
/// to the same code.
fn from_code(raw: &str) -> Overrides {
	let root = rnix::Root::parse(raw).syntax();
	let string = |binding: &SyntaxNode, wanted: &str| {
		binding
			.descendants()
			.filter(|node| node.kind() == Kind::NODE_ATTRPATH_VALUE)
			.find_map(|node| {
				let mut parts = node.children();
				(parts.next()?.to_string() == wanted)
					.then(|| parts.next())?
					.map(|value| value.to_string().trim_matches('"').to_owned())
			})
	};
	let sources: BTreeMap<String, LockedNixpkgs> = root
		.descendants()
		.filter(|node| node.kind() == Kind::NODE_ATTRPATH_VALUE)
		.filter_map(|node| {
			let name = node.children().next()?.to_string();
			name.starts_with("pinned").then_some(())?;
			Some((
				name,
				LockedNixpkgs {
					owner: string(&node, "owner")?,
					repo: string(&node, "repo")?,
					rev: string(&node, "rev")?,
					nar_hash: string(&node, "narHash")?,
				},
			))
		})
		.collect();
	let mut found = Overrides::default();
	for entry in root
		.descendants()
		.filter(|node| node.kind() == Kind::NODE_LIST)
		.flat_map(|list| list.children())
	{
		let entry = entry.to_string();
		if let Some((source, attr)) = entry.split_once('.')
			&& let Some(locked) = sources.get(source)
		{
			found.pins.insert(attr.to_owned(), locked.clone());
		} else if let Some(attr) = entry
			.strip_prefix("(lib.hiPrio pkgs.")
			.and_then(|rest| rest.strip_suffix(')'))
		{
			found.priorities.insert(attr.to_owned());
		}
	}
	found
}

/// Names every pin with its revision, so that none is lost with the file.
fn held(overrides: &Overrides) -> String {
	let mut held: Vec<String> = overrides
		.pins
		.iter()
		.map(|(attr, locked)| {
			format!(
				"{attr} pinned to {}/{} {}",
				locked.owner, locked.repo, locked.rev
			)
		})
		.collect();
	held.extend(
		overrides
			.priorities
			.iter()
			.map(|attr| format!("{attr} given priority")),
	);
	if held.is_empty() {
		"your configuration imports it".into()
	} else {
		format!("your configuration imports it for {}", held.join(", "))
	}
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
		self.read(&raw)
			.with_context(|| format!("reading {}", self.path.display()))
	}

	/// What `raw` holds, from its marker line, or from its code when only
	/// that line is damaged.
	fn read(&self, raw: &str) -> Result<Overrides> {
		parse(raw).or_else(|error| {
			let found = from_code(raw);
			let whole = [true, false].into_iter().any(|home| {
				crate::dendritic::rendered(
					&self.path,
					render(&found, home),
					&noxios_settings_config::NixFormat::default(),
				)
				.is_ok_and(|expected| {
					crate::format::hand_edit(raw, &expected, Some(MARKER)).is_none()
				})
			});
			if whole { Ok(found) } else { Err(error) }
		})
	}

	/// Reads the module before changing it, with the bytes it had. Refuses a
	/// module whose code or comments would not be written back, because
	/// rewriting it would lose them.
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
		let text = String::from_utf8_lossy(&raw);
		let overrides = self.read(&text).with_context(|| {
			format!(
				"{} cannot be read back, and changing it would lose what it holds. Repair the line, or note what the file has and move it to another module; {}",
				self.path.display(),
				held(&from_code(&text))
			)
		})?;
		let expected = crate::dendritic::rendered(&self.path, render(&overrides, home), style)?;
		let damaged = parse(&text).is_err().then_some(MARKER);
		if let Some(edit) = crate::format::hand_edit(&text, &expected, damaged) {
			anyhow::bail!(
				"{} was edited by hand, and this change would overwrite that. {edit}\nMove your edit to another module and put the rest back as it was. Keep the file itself: {}.",
				self.path.display(),
				held(&overrides)
			);
		}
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
		assert!(
			error.contains("It has:\n  pkgs.viewer # mine\nwhere Settings wrote:\n  nothing\n"),
			"{error}"
		);
		// Nor is a module that changed after it was read overwritten.
		let error = file
			.write_over(previous.as_deref(), &overrides, false, &style)
			.unwrap_err()
			.to_string();
		assert!(error.contains("changed while"), "{error}");
		assert_eq!(std::fs::read_to_string(file.path()).unwrap(), edited);

		// The code still says what a damaged marker line said, unless that
		// was edited too.
		let damage = |text: &str| {
			let broken = text.replace("{\"priorities\"", "{\"priorities\"!");
			assert_ne!(broken, text);
			std::fs::write(file.path(), broken).unwrap();
		};
		damage(&written);
		assert_eq!(file.load().unwrap(), overrides);
		assert_eq!(file.load_for_edit(false, &style).unwrap().0, overrides);
		damage(&edited);
		let error = format!("{:#}", file.load_for_edit(false, &style).unwrap_err());
		assert!(error.contains("cannot be read back"), "{error}");
		assert!(
			error.contains("finder pinned to NixOS/nixpkgs ef34"),
			"{error}"
		);
		assert!(file.load().is_err());

		// Whitespace is a formatter's business, not an edit.
		std::fs::write(
			file.path(),
			format!(
				"{}\n",
				written.replace('\t', "    ").replace(" = [\n", " =\n\n[\n")
			),
		)
		.unwrap();
		assert_eq!(file.load_for_edit(false, &style).unwrap().0, overrides);
	}
}
