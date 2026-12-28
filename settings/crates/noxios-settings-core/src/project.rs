//! Tools for one project: the package list in its `devenv.nix`.
//!
//! The project owns them. There is no profile, no generation, and nothing for
//! the garbage collector to keep: `noxi develop` builds the environment from
//! the file and its lock, and version control undoes a change.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use noxios_settings_config::files;
use noxios_settings_engine::build::engine_program;
use noxios_settings_engine::failure::pname;
use noxios_settings_engine::nix_cli::error_line;
use noxios_settings_engine::package_status::{PackageStatus, package_status};
use noxios_settings_engine::project::{Listed, ProjectFile, Unread};
use noxios_settings_engine::source::PackageSource;
use serde::{Deserialize, Serialize};

use crate::report_view::ReportView;

const FILE: &str = "devenv.nix";
const LOCK: &str = "devenv.lock";
const YAML: &str = "devenv.yaml";

/// The closest project with a `devenv.nix`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Project {
	pub root: PathBuf,
	pub file: PathBuf,
}

/// What the project's environment has, evaluated by `noxi env show`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Environment {
	/// Packages by name and version, from the file and from every module.
	pub packages: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectStatus {
	#[serde(flatten)]
	pub project: Project,
	/// The nixpkgs in the lock.
	pub source: Option<PackageSource>,
	/// What the list in the file names.
	pub listed: Vec<Listed>,
	/// Its entries that are expressions, which Settings does not read.
	pub unread: Vec<Unread>,
	/// Whether the list could be read at all.
	pub list_known: bool,
	/// `None` when the project could not be evaluated.
	pub environment: Option<Environment>,
	/// Why something above is missing, or why the list cannot be edited.
	pub problems: Vec<String>,
}

/// A change of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectChange {
	Add(String),
	Remove(String),
}

/// A checked change, before anything is written.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectPlan {
	#[serde(flatten)]
	pub project: Project,
	pub summary: Vec<String>,
	pub notes: Vec<String>,
	pub changed: bool,
	pub before: Environment,
	pub after: Environment,
	#[serde(skip)]
	inputs: BTreeMap<&'static str, Option<Vec<u8>>>,
	#[serde(skip)]
	text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectApplied {
	#[serde(flatten)]
	pub project: Project,
	pub summary: Vec<String>,
	pub notes: Vec<String>,
	pub environment: Environment,
}

impl Project {
	/// The closest project at or above `dir`, found as `noxi develop` finds
	/// it. A flake without a `devenv.nix` is the end of the search.
	pub fn discover(dir: &Path) -> Result<Option<Self>> {
		// Its relative paths start from where the project really is.
		let dir = fs::canonicalize(dir)
			.with_context(|| format!("finding the project at {}", dir.display()))?;
		for root in dir.ancestors() {
			let file = root.join(FILE);
			if file.symlink_metadata().is_ok() {
				return Ok(Some(Self {
					root: root.to_owned(),
					file,
				}));
			}
			if root.join("flake.nix").symlink_metadata().is_ok() {
				return Ok(None);
			}
		}
		Ok(None)
	}

	/// The project at or above `dir`, which has to be one.
	pub fn at(dir: &Path) -> Result<Self> {
		Self::discover(dir)?.with_context(|| {
			format!(
				"{} is in no project with a {FILE}. `noxi flake init` makes one; the `devShells` of a flake are yours to edit",
				dir.display()
			)
		})
	}

	/// The command that changes this project from any directory.
	#[must_use]
	pub fn command(&self) -> String {
		let root = self.root.to_string_lossy();
		let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+@".contains(c);
		if root.chars().all(plain) {
			format!("noxi settings apps --project {root}")
		} else {
			format!(
				"noxi settings apps --project '{}'",
				root.replace('\'', r"'\''")
			)
		}
	}

	/// What the list in the file names, and its entries that are expressions.
	/// Nothing is evaluated.
	pub fn listed(&self) -> Result<(Vec<Listed>, Vec<Unread>)> {
		let file = self.read()?;
		let read = || anyhow::Ok((file.listed()?, file.unread()?));
		read().with_context(|| self.uneditable())
	}

	/// What is in the environment, also from other modules. This evaluates the
	/// project, and changes neither it nor its lock.
	pub fn environment(&self) -> Result<Environment> {
		evaluate(&self.root)
	}

	fn uneditable(&self) -> String {
		format!(
			"Settings cannot edit the packages in {}, so change them there yourself",
			self.file.display()
		)
	}

	fn read(&self) -> Result<ProjectFile> {
		// Its relative paths start from where it leads.
		if let Ok(target) = fs::read_link(&self.file) {
			bail!(
				"{} is a link to {}; edit that file yourself",
				self.file.display(),
				target.display()
			);
		}
		let raw = fs::read_to_string(&self.file)
			.with_context(|| format!("reading {}", self.file.display()))?;
		ProjectFile::parse(&raw).with_context(|| self.uneditable())
	}

	/// The nixpkgs the project's packages come from. The lock is only read.
	fn source(&self, system: &str) -> Result<PackageSource> {
		let path = self.root.join(LOCK);
		let lock = match fs::read(&path) {
			Ok(lock) => lock,
			Err(error) if error.kind() == ErrorKind::NotFound => bail!(
				"{} does not exist, so the project has no nixpkgs yet; run `noxi env lock` in {} first",
				path.display(),
				self.root.display()
			),
			Err(error) => {
				return Err(error).with_context(|| format!("reading {}", path.display()));
			}
		};
		serde_json::from_slice::<serde::de::IgnoredAny>(&lock).with_context(|| {
			format!(
				"{} is damaged; restore it from version control, or delete it and run `noxi env lock` in {}",
				path.display(),
				self.root.display()
			)
		})?;
		PackageSource::from_lock(&lock, system)
			.with_context(|| format!("finding the project's nixpkgs in {}", path.display()))
	}

	/// The files a change was checked against.
	fn inputs(&self) -> Result<BTreeMap<&'static str, Option<Vec<u8>>>> {
		[FILE, LOCK, YAML, "devenv.local.nix"]
			.into_iter()
			.map(|name| {
				let path = self.root.join(name);
				match fs::read(&path) {
					Ok(bytes) => Ok((name, Some(bytes))),
					Err(error) if error.kind() == ErrorKind::NotFound => Ok((name, None)),
					Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
				}
			})
			.collect()
	}

	pub fn status(&self, system: &str) -> ProjectStatus {
		let mut problems = Vec::new();
		let mut keep = |error: anyhow::Error| problems.push(format!("{error:#}"));
		let source = self.source(system).map_err(&mut keep).ok();
		let list = self.listed().map_err(&mut keep).ok();
		let list_known = list.is_some();
		let (listed, unread) = list.unwrap_or_default();
		let environment = source
			.as_ref()
			.and_then(|_| self.environment().map_err(&mut keep).ok());
		ProjectStatus {
			project: self.clone(),
			source,
			listed,
			unread,
			list_known,
			environment,
			problems,
		}
	}

	/// Checks `changes` without writing anything: the packages against the
	/// locked nixpkgs, and the edited file by evaluating a copy of it.
	pub async fn plan(&self, system: &str, changes: &[ProjectChange]) -> Result<ProjectPlan> {
		let inputs = self.inputs()?;
		let source = self.source(system)?;
		let mut file = self.read()?;
		let original = file.render();
		let mut summary = Vec::new();
		let mut notes = Vec::new();
		let mut added = Vec::new();
		let mut removed = 0;
		for change in changes {
			let known = file
				.listed()
				.with_context(|| self.uneditable())?
				.into_iter()
				.any(|listed| match change {
					ProjectChange::Add(attr) | ProjectChange::Remove(attr) => listed.attr == *attr,
				});
			match change {
				ProjectChange::Add(attr) if known => {
					notes.push(format!("{attr} is already in the list."));
				}
				ProjectChange::Add(attr) => {
					let status = package_status(&source, attr).await?;
					self.check(&source, &status, inputs[YAML].as_deref())?;
					let name = status.name.clone().unwrap_or_else(|| attr.clone());
					summary.push(format!("add {attr}: {name} from {source}"));
					for concern in status.concerns() {
						notes.push(format!("{attr}: {concern}"));
					}
					added.push(pname(&name).to_owned());
					file.add(attr).with_context(|| self.uneditable())?;
				}
				ProjectChange::Remove(attr) => {
					if !known {
						let unread = file.unread().with_context(|| self.uneditable())?;
						ensure!(
							unread.is_empty(),
							"{attr} is not a plain entry in the packages list of {}, which also has {}; if one of these is {attr}, take it out there yourself",
							self.file.display(),
							unread_text(&unread)
						);
						bail!(
							"{attr} is not in the packages list of {}, so there is nothing to remove; `{} list` shows what is",
							self.file.display(),
							self.command()
						);
					}
					removed += file.remove(attr).with_context(|| self.uneditable())?;
					summary.push(format!("remove {attr}"));
				}
			}
		}
		let text = file.render();
		let changed = text != original;
		let (before, after) = if changed {
			let copy = Copy::of(self)?;
			let before = copy
				.evaluate(&original)
				.context("the project could not be evaluated as it is now; nothing was changed")?;
			let after = copy.evaluate(&text).context(
				"the project could not be evaluated with this change; nothing was changed",
			)?;
			self.compare(&before, &after, &added, removed)?;
			(before, after)
		} else {
			Default::default()
		};
		Ok(ProjectPlan {
			project: self.clone(),
			summary,
			notes,
			changed,
			before,
			after,
			inputs,
			text,
		})
	}

	/// Refuses a package that `noxi develop` would refuse to build.
	fn check(
		&self,
		source: &PackageSource,
		status: &PackageStatus,
		yaml: Option<&[u8]>,
	) -> Result<()> {
		let attr = &status.attr;
		if !status.can_evaluate() || !status.available {
			let hint = status
				.named_replacement()
				.map(|name| format!(" nixpkgs names {name} instead."))
				.unwrap_or_default();
			bail!(
				"{attr} cannot be used from {source}: {}.{hint}",
				status.concerns().join("; ")
			);
		}
		let path = self.root.join(YAML);
		let allows = Allows::read(yaml).with_context(|| format!("reading {}", path.display()))?;
		let name = status.name.as_deref().unwrap_or(attr);
		for (refused, what, allowed, hint) in [
			(
				status.broken,
				"broken",
				allows.broken,
				"nixpkgs.allow_broken: true".to_owned(),
			),
			(
				status.unfree,
				"unfree",
				allows.unfree,
				"nixpkgs.allow_unfree: true".to_owned(),
			),
			(
				!status.vulnerabilities.is_empty(),
				"insecure",
				allows.insecure.iter().any(|item| item == name),
				format!("{name} under nixpkgs.permitted_insecure_packages"),
			),
		] {
			ensure!(
				!refused || allowed,
				"nixpkgs marks {attr} as {what}, and {} does not allow that; the project decides it with `{hint}`",
				path.display()
			);
		}
		Ok(())
	}

	/// Whether the edit did what it says, and nothing else.
	fn compare(
		&self,
		before: &Environment,
		after: &Environment,
		added: &[String],
		removed: usize,
	) -> Result<()> {
		let gained = without(&after.packages, &before.packages);
		let lost = without(&before.packages, &after.packages);
		let mut found: Vec<&str> = gained.iter().map(|name| pname(name)).collect();
		let mut wanted: Vec<&str> = added.iter().map(String::as_str).collect();
		found.sort_unstable();
		wanted.sort_unstable();
		if found == wanted && lost.len() == removed {
			return Ok(());
		}
		let list = |names: &[String]| match names {
			[] => "nothing".to_owned(),
			names => names.join(", "),
		};
		bail!(
			"with this change the environment gains {} and loses {}, which is not what was asked for; another module of the project may set the packages. Nothing was changed; edit {} yourself",
			list(&gained),
			list(&lost),
			self.file.display()
		)
	}

	/// Writes a checked change.
	pub fn apply(&self, plan: &ProjectPlan) -> Result<ProjectApplied> {
		let root = fs::File::open(&self.root)
			.with_context(|| format!("opening {}", self.root.display()))?;
		// SAFETY: `root` owns a valid descriptor for the whole call.
		let locked = unsafe { libc::flock(root.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
		ensure!(
			locked == 0,
			"another change to {} is running",
			self.root.display()
		);
		for (name, bytes) in self.inputs()? {
			ensure!(
				plan.inputs.get(name) == Some(&bytes),
				"{} changed while the change was being checked; nothing was written, run the command again",
				self.root.join(name).display()
			);
		}
		if plan.changed {
			files::write(
				&self.file,
				plan.inputs.get(FILE).and_then(Option::as_deref),
				&plan.text,
			)?;
		}
		Ok(ProjectApplied {
			project: self.clone(),
			summary: plan.summary.clone(),
			notes: files::notices(),
			environment: plan.after.clone(),
		})
	}
}

/// What a `devenv.yaml` lets nixpkgs build. noxi reads it the same way, in
/// `crates/noxi-commands/src/nix/devenv.nix`: what `nixpkgs` has comes before
/// the same key beside it, and other keys allow nothing.
#[derive(Debug, Default, PartialEq, Eq)]
struct Allows {
	unfree: bool,
	broken: bool,
	insecure: Vec<String>,
}

impl Allows {
	fn read(yaml: Option<&[u8]>) -> Result<Self> {
		#[derive(Default, Deserialize)]
		struct Nixpkgs {
			allow_unfree: Option<bool>,
			allow_broken: Option<bool>,
			permitted_insecure_packages: Option<Vec<String>>,
		}
		#[derive(Default, Deserialize)]
		struct Manifest {
			allow_unfree: Option<bool>,
			allow_broken: Option<bool>,
			nixpkgs: Option<Nixpkgs>,
		}
		let Some(yaml) = yaml else {
			return Ok(Self::default());
		};
		let yaml = std::str::from_utf8(yaml)?;
		let yaml: serde_json::Value = serde_saphyr::from_str(yaml)?;
		let manifest: Option<Manifest> = serde_json::from_value(yaml)?;
		let Manifest {
			allow_unfree,
			allow_broken,
			nixpkgs,
		} = manifest.unwrap_or_default();
		let nixpkgs = nixpkgs.unwrap_or_default();
		let on = |inner: Option<bool>, outer: Option<bool>| inner.or(outer).unwrap_or(false);
		Ok(Self {
			unfree: on(nixpkgs.allow_unfree, allow_unfree),
			broken: on(nixpkgs.allow_broken, allow_broken),
			insecure: nixpkgs.permitted_insecure_packages.unwrap_or_default(),
		})
	}
}

/// "2 entries that are expressions, at line 4: (pkgs.a); at line 6: tool".
#[must_use]
pub(crate) fn unread_text(unread: &[Unread]) -> String {
	let places: Vec<String> = unread
		.iter()
		.map(|entry| format!("at line {}: {}", entry.line, entry.text))
		.collect();
	format!(
		"{} that Settings does not read, {}",
		match unread.len() {
			1 => "1 entry".to_owned(),
			count => format!("{count} entries"),
		},
		places.join("; ")
	)
}

/// `names` without one of each in `other`.
fn without(names: &[String], other: &[String]) -> Vec<String> {
	let mut other = other.to_vec();
	names
		.iter()
		.filter(|name| match other.iter().position(|item| item == *name) {
			Some(at) => {
				other.swap_remove(at);
				false
			}
			None => true,
		})
		.cloned()
		.collect()
}

/// A stand-in for the project in a temporary directory: its `devenv.nix` is a
/// file of its own, and everything else, also in the directories above, is a
/// link to the real thing, so relative paths lead where they did.
struct Copy {
	_dir: tempfile::TempDir,
	root: PathBuf,
}

impl Copy {
	fn of(project: &Project) -> Result<Self> {
		let dir = tempfile::Builder::new()
			.prefix("noxios-project-")
			.tempdir()
			.context("staging a copy of the project")?;
		let mut at = dir.path().to_owned();
		let mut real = PathBuf::from("/");
		for part in project.root.strip_prefix("/").unwrap_or(&project.root) {
			// A directory above that cannot be listed cannot be read by the
			// project either.
			let _ = link_entries(&real, &at, part);
			real.push(part);
			at.push(part);
			fs::create_dir(&at).with_context(|| format!("creating {}", at.display()))?;
		}
		link_entries(&real, &at, OsStr::new(FILE))
			.with_context(|| format!("staging a copy of {}", project.root.display()))?;
		Ok(Self {
			_dir: dir,
			root: at,
		})
	}

	fn evaluate(&self, text: &str) -> Result<Environment> {
		fs::write(self.root.join(FILE), text).context("staging the edited file")?;
		evaluate(&self.root)
	}
}

/// Links every entry of `from` into `to`, except the one named `except`.
fn link_entries(from: &Path, to: &Path, except: &OsStr) -> std::io::Result<()> {
	for entry in fs::read_dir(from)? {
		let entry = entry?;
		if entry.file_name() != except {
			symlink(entry.path(), to.join(entry.file_name()))?;
		}
	}
	Ok(())
}

/// Runs `noxi env show`, which changes neither the project nor its lock.
fn evaluate(root: &Path) -> Result<Environment> {
	let program = engine_program("noxi");
	let output = match Command::new(&program)
		.args(["env", "show"])
		.current_dir(root)
		.output()
	{
		Ok(output) => output,
		Err(error) if error.kind() == ErrorKind::NotFound => {
			bail!("{program} is not installed, and only noxi evaluates a project with a {FILE}")
		}
		Err(error) => return Err(error).with_context(|| format!("running {program}")),
	};
	ensure!(
		output.status.success(),
		"`noxi env show`: {}",
		error_line(&String::from_utf8_lossy(&output.stderr))
	);
	serde_json::from_slice(&output.stdout).context("reading what `noxi env show` printed")
}

impl ProjectStatus {
	/// What to say about a list without entries.
	fn nothing_listed(&self) -> Option<&'static str> {
		(self.listed.is_empty() && self.unread.is_empty()).then_some(if self.list_known {
			"none"
		} else {
			"not known, see the problems below"
		})
	}

	#[must_use]
	pub fn view(&self) -> ReportView {
		let mut view = ReportView::new(format!(
			"Applications of the project {}",
			self.project.root.display()
		));
		view.section(
			"Listed in devenv.nix",
			self.listed
				.iter()
				.map(|listed| format!("{} at line {}", listed.attr, listed.line))
				.chain((!self.unread.is_empty()).then(|| unread_text(&self.unread)))
				.chain(self.nothing_listed().map(str::to_owned))
				.collect(),
		);
		if let Some(environment) = &self.environment {
			view.section(
				"In the environment, with what modules add",
				environment.packages.clone(),
			);
		}
		view.section("Problems", self.problems.clone());
		let mut about = vec![format!("file: {}", self.project.file.display())];
		if let Some(source) = &self.source {
			about.push(format!("packages from {source} in {LOCK}"));
		}
		about.push("`noxi develop` in the project starts a shell that has them".into());
		view.section("About", about);
		view
	}
}

impl ProjectPlan {
	#[must_use]
	pub fn view(&self) -> ReportView {
		let mut view = ReportView::new(if self.changed {
			format!("Change {}", self.project.file.display())
		} else {
			format!("{} stays as it is", self.project.file.display())
		});
		view.section("Changes", self.summary.clone());
		view.section("Notes", self.notes.clone());
		if self.changed {
			view.section(
				"Checked",
				vec![format!(
					"the edited project evaluates; packages in its environment: {}, before {}",
					self.after.packages.len(),
					self.before.packages.len()
				)],
			);
		}
		view
	}
}

impl ProjectApplied {
	#[must_use]
	pub fn view(&self) -> ReportView {
		let mut view = ReportView::new(format!("Changed {}", self.project.file.display()));
		view.section("Changes", self.summary.clone());
		view.section("Notes", self.notes.clone());
		view.section(
			"Next",
			vec![
				"`noxi develop` in the project starts a shell with this change; one that is open keeps what it has".into(),
			],
		);
		view
	}
}

#[cfg(test)]
mod tests {
	use super::{Allows, without};

	#[test]
	fn a_project_allows_what_noxi_reads_in_its_yaml() {
		let read = |yaml: &str| Allows::read(Some(yaml.as_bytes()));
		for (yaml, unfree, broken) in [
			("", false, false),
			("nixpkgs:\n#  allow_unfree: true\n", false, false),
			("allow_unfree: true # for the editor\n", true, false),
			("\"allow_unfree\": True\n", true, false),
			(
				"nixpkgs: { allow_unfree: true, allow_broken: true }\n",
				true,
				true,
			),
			(
				"allow_broken: true\nnixpkgs:\n  allow_broken: false\n",
				false,
				false,
			),
			("# allow_unfree: true\n", false, false),
			(
				"nixpkgs:\n  per_platform:\n    aarch64-linux:\n      allow_unfree: true\n",
				false,
				false,
			),
			(
				"nixpkgs:\n  permitted_unfree_packages:\n    - closed\n",
				false,
				false,
			),
		] {
			let allows = read(yaml).unwrap();
			assert_eq!((allows.unfree, allows.broken), (unfree, broken), "{yaml}");
			assert!(allows.insecure.is_empty(), "{yaml}");
		}
		for (yaml, insecure) in [
			(
				"nixpkgs:\n  permitted_insecure_packages:\n    - \"old-1.0\"\n",
				&["old-1.0"][..],
			),
			(
				"nixpkgs: { permitted_insecure_packages: [ a-1, 'b-2' ] }\n",
				&["a-1", "b-2"],
			),
			("permitted_insecure_packages: [ a-1 ]\n", &[]),
			("nixpkgs:\n  permitted_unfree_packages:\n    - a-1\n", &[]),
		] {
			assert_eq!(read(yaml).unwrap().insecure, insecure, "{yaml}");
		}
		for yaml in ["nixpkgs: {\n", "allow_unfree: \"yes\"\n", "- a\n"] {
			assert!(read(yaml).is_err(), "{yaml}");
		}
	}

	#[test]
	fn names_are_compared_one_for_one() {
		let names = |text: &str| text.split(' ').map(str::to_owned).collect::<Vec<_>>();
		assert_eq!(without(&names("a b a"), &names("a c")), ["b", "a"]);
	}
}
