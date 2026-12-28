//! Whether a package is usable at the nixpkgs in question, who maintains it,
//! and which usable packages could stand in for it.
//!
//! An alternative is offered only when something names it (nixpkgs' own
//! message, a shared package name, or the same executable) and it evaluates
//! without a problem at the same revision.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Result;
use noxios_settings_config::Target;
use noxios_settings_engine::flakes::{edit_distance, names_are_similar};
use noxios_settings_engine::package_status::{PackageStatus, package_status};
use noxios_settings_engine::search::{PackageCatalog, SearchHit};
use noxios_settings_engine::source::PackageSource;
use serde::Serialize;

use crate::Op;
use crate::applications::Change;
use crate::file_index::FileIndex;
use crate::report_view::{Question, ReportView, Step};

/// Candidates checked per question; each one is a nixpkgs evaluation.
const MAX_CHECKED: usize = 5;

/// A usable package, and why it is offered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Alternative {
	pub attr: String,
	pub version: Option<String>,
	pub reason: String,
}

/// A package's status at one nixpkgs, with ways out when it has a problem.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageInfo {
	pub source: PackageSource,
	pub usable: bool,
	pub concerns: Vec<String>,
	pub alternatives: Vec<Alternative>,
	/// What was not looked at, and candidates that turned out unusable.
	pub notes: Vec<String>,
	#[serde(flatten)]
	pub status: PackageStatus,
}

/// Reads the status of `attr` at `catalog`'s nixpkgs and, when it is not
/// usable as is, looks for packages that are.
pub async fn package_info(
	catalog: &PackageCatalog,
	cache_dir: &Path,
	attr: &str,
) -> Result<PackageInfo> {
	let source = catalog.source();
	let status = package_status(source, attr).await?;
	let mut info = PackageInfo {
		source: source.clone(),
		usable: status.usable(),
		concerns: status.concerns(),
		alternatives: Vec::new(),
		notes: Vec::new(),
		status,
	};
	if info.usable && !info.status.alias && info.status.warnings.is_empty() {
		return Ok(info);
	}
	let mut checked = BTreeSet::new();
	for (candidate, reason) in candidates(catalog, cache_dir, &info.status, &mut info.notes) {
		if checked.len() == MAX_CHECKED {
			break;
		}
		if candidate == attr || !checked.insert(candidate.clone()) {
			continue;
		}
		let status = package_status(source, &candidate).await?;
		// One that nixpkgs wants replaced as well is no way out.
		let current = !status.alias
			&& status.warnings.is_empty()
			&& !status
				.problems
				.iter()
				.any(|problem| problem.kind == "deprecated");
		if status.usable() && current {
			let same = !status.outputs.is_empty() && status.outputs == info.status.outputs;
			info.alternatives.push(Alternative {
				attr: candidate,
				version: status.version,
				reason: if same {
					"the same package under the name nixpkgs keeps".into()
				} else {
					reason
				},
			});
		} else {
			info.notes.push(format!(
				"{candidate} ({reason}) is not offered: {}",
				status.concerns().join("; ")
			));
		}
	}
	Ok(info)
}

/// Packages worth checking, best reason first.
fn candidates(
	catalog: &PackageCatalog,
	cache_dir: &Path,
	status: &PackageStatus,
	notes: &mut Vec<String>,
) -> Vec<(String, String)> {
	let mut found = Vec::new();
	if let Some(name) = status.named_replacement() {
		found.push((name, "named by nixpkgs".to_owned()));
	}
	let last = status
		.attr
		.rsplit('.')
		.next()
		.unwrap_or(&status.attr)
		.to_owned();
	let pname = status.pname.clone().unwrap_or_else(|| last.clone());
	let mut same: Vec<&SearchHit> = catalog.with_pname(&pname);
	same.sort_by_key(|hit| (hit.attr.matches('.').count(), hit.attr.len()));
	found.extend(same.into_iter().map(|hit| {
		(
			hit.attr.clone(),
			format!("another package named {pname} in the same nixpkgs"),
		)
	}));
	if let Some(program) = &status.main_program {
		match FileIndex::cached(catalog.source(), cache_dir) {
			Some(index) => {
				if let Ok(attrs) = index.packages(program, &catalog.source().system) {
					found.extend(
						attrs
							.into_iter()
							.filter(|attr| !attr.contains('.'))
							.map(|attr| (attr, format!("also provides {program}"))),
					);
				}
			}
			None => notes.push(format!(
				"Other packages that provide {program} were not looked for: there is no executable index yet."
			)),
		}
	}
	if !status.exists {
		let mut similar: Vec<&SearchHit> = catalog
			.top_level()
			.filter(|hit| names_are_similar(&last, &hit.attr))
			.collect();
		similar.sort_by_key(|hit| (edit_distance(&last, &hit.attr), hit.attr.len()));
		found.extend(similar.into_iter().take(3).map(|hit| {
			(
				hit.attr.clone(),
				"a similar name, not a known replacement".into(),
			)
		}));
	}
	found
}

impl PackageInfo {
	#[must_use]
	pub fn view(&self, scope: Target) -> ReportView {
		let status = &self.status;
		let attr = &status.attr;
		let mut view = ReportView::new(match &status.version {
			Some(version) => format!("{attr} {version}"),
			None => attr.clone(),
		});
		view.section(
			"Status",
			if self.concerns.is_empty() {
				vec!["available, with no recorded problem".into()]
			} else {
				self.concerns.clone()
			},
		);
		let mut about = Vec::new();
		let mut field = |label: &str, value: Option<String>| {
			if let Some(value) = value {
				about.push(format!("{label}: {value}"));
			}
		};
		field("description", status.description.clone());
		field("homepage", status.homepage.clone());
		field("main program", status.main_program.clone());
		field(
			"license",
			(!status.licenses.is_empty()).then(|| status.licenses.join(", ")),
		);
		field(
			"maintained by",
			(!status.maintainers.is_empty() || !status.teams.is_empty()).then(|| {
				status
					.maintainers
					.iter()
					.chain(&status.teams)
					.cloned()
					.collect::<Vec<_>>()
					.join(", ")
			}),
		);
		field(
			"outputs",
			(!status.outputs.is_empty()).then(|| {
				status
					.outputs
					.iter()
					.map(|output| {
						if output.installed {
							format!("{} (installed)", output.name)
						} else {
							output.name.clone()
						}
					})
					.collect::<Vec<_>>()
					.join(", ")
			}),
		);
		view.section("Package", about);
		view.section(
			"Usable instead",
			self.alternatives
				.iter()
				.map(|item| {
					format!(
						"{}{}: {}",
						item.attr,
						item.version
							.as_ref()
							.map(|version| format!(" {version}"))
							.unwrap_or_default(),
						item.reason
					)
				})
				.collect(),
		);
		view.section(
			"Other warnings printed while evaluating it",
			status.other_warnings.clone(),
		);
		view.section("Notes", self.notes.clone());
		view.section(
			"Answered from",
			vec![
				self.source.to_string(),
				"maintenance as recorded in nixpkgs; upstream activity is not checked".into(),
			],
		);
		if self.usable {
			view.action(
				format!("Install for {}", scope.label()),
				Step::Queue(Op::Install {
					hit: SearchHit {
						attr: attr.clone(),
						pname: status.pname.clone().unwrap_or_else(|| attr.clone()),
						version: status.version.clone().unwrap_or_default(),
						description: status.description.clone().unwrap_or_default(),
					},
					scope,
				}),
			);
			view.action(
				"Add to user applications",
				Step::Ask(Question::PlanApplications(Change::add(attr.clone()))),
			);
		}
		if status.can_evaluate() {
			view.action(
				"Other versions",
				Step::Ask(Question::Versions {
					attr: attr.clone(),
					everywhere: false,
				}),
			);
		}
		view.action(
			"Why is it here",
			Step::Ask(Question::Why {
				name: attr.clone(),
				evaluate: false,
			}),
		);
		for item in &self.alternatives {
			view.action(
				format!("Details of {}", item.attr),
				Step::Ask(Question::Status(item.attr.clone())),
			);
		}
		view
	}
}
