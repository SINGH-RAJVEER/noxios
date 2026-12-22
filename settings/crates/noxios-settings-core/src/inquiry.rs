//! The questions the terminal and desktop interfaces ask about packages,
//! answered away from their event loops.
//!
//! The command line calls the same features with more options; this picks the
//! ones a list of buttons can offer and returns a report to show.

use std::sync::Arc;

use anyhow::Result;
use noxios_settings_config::Config;
use noxios_settings_engine::search::{PackageCatalog, SearchHit};
use noxios_settings_engine::source::{Origin, PackageSource, short};

use crate::Engine;
use crate::applications::{Applications, Change};
use crate::file_index::{FileIndex, ReleaseHosts};
use crate::package_info::package_info;
use crate::providers::{Environment, explain};
use crate::report_view::{Question, ReportView, Step};
use crate::search::{SourceChoice, cache_dir, load_catalog};
use crate::versions::{Lookup, PinChoice, check_pin, versions};

/// Whether installing from `source` writes what was shown. The configuration
/// takes `pkgs.NAME` from its own nixpkgs, so only the lock's results do.
#[must_use]
pub fn installs_as_shown(source: &PackageSource) -> bool {
	matches!(
		source.origin,
		Origin::Locked { .. } | Origin::SearchPath { .. }
	)
}

/// Why `hit`, found in a nixpkgs other than the lock, is not installed as
/// shown, and the pin that would install that version.
#[must_use]
pub fn install_from_other_source(hit: &SearchHit, source: &PackageSource) -> ReportView {
	let mut view = ReportView::new(format!("{} {} from {source}", hit.attr, hit.version));
	let mut lines = vec![format!(
		"Your configuration takes pkgs.{} from the nixpkgs in its lock, so installing it here would build that version, not {}.",
		hit.attr, hit.version
	)];
	match source.as_locked_nixpkgs() {
		Some(locked) => {
			lines.push(format!(
				"Pinning it to nixpkgs {} installs {} after a check: `noxi settings pin {} --revision {}`.",
				short(&locked.rev),
				hit.version,
				hit.attr,
				locked.rev
			));
			view.section("Not installed", lines);
			view.action(
				format!(
					"Check pinning {} to nixpkgs {}",
					hit.attr,
					short(&locked.rev)
				),
				Step::Ask(Question::Pin {
					attr: hit.attr.clone(),
					revision: locked.rev,
				}),
			);
		}
		None => {
			lines.push(
				"This source records no GitHub nixpkgs revision, so it cannot be pinned. Search your lock to install it."
					.into(),
			);
			view.section("Not installed", lines);
		}
	}
	view
}

/// The questions an interface offers about `package`, and about `typed` as an
/// executable name when the user searched for something else.
#[must_use]
pub fn menu(package: Option<&str>, typed: &str) -> ReportView {
	let mut view = ReportView::new(package.unwrap_or("Packages"));
	let why = |name: &str| {
		Step::Ask(Question::Why {
			name: name.into(),
			evaluate: false,
		})
	};
	if let Some(attr) = package {
		view.action(
			format!("Is {attr} maintained and usable"),
			Step::Ask(Question::Status(attr.into())),
		);
		view.action(format!("Why is {attr} installed"), why(attr));
		view.action(
			format!("Other versions of {attr}"),
			Step::Ask(Question::Versions {
				attr: attr.into(),
				everywhere: false,
			}),
		);
		view.action(
			format!("Add {attr} for your user only, without a rebuild"),
			Step::Ask(Question::PlanApplications(Change::add(attr))),
		);
	}
	let typed = typed.trim();
	let executable = if typed.is_empty() {
		package.map(|attr| attr.rsplit('.').next().unwrap_or(attr))
	} else {
		(!typed.contains([' ', '/'])).then_some(typed)
	};
	if let Some(executable) = executable {
		view.action(
			format!("Which package provides the command {executable}"),
			Step::Ask(Question::Provides {
				executable: executable.into(),
				fetch: false,
			}),
		);
		if package != Some(executable) {
			view.action(format!("Which {executable} runs, and why"), why(executable));
		}
	}
	view.action("Your user applications", Step::Ask(Question::Applications));
	view
}

/// Everything an answer depends on, owned so it can move to another thread.
#[derive(Debug, Clone)]
pub struct Inquiry {
	pub config: Config,
	/// The nixpkgs the interface is showing.
	pub choice: SourceChoice,
	/// Its catalog, when the interface already loaded it.
	pub catalog: Option<Arc<PackageCatalog>>,
}

impl Inquiry {
	async fn catalog(&self) -> Result<Arc<PackageCatalog>> {
		match &self.catalog {
			Some(catalog) => Ok(Arc::clone(catalog)),
			None => load_catalog(&self.config.config_root(), &self.choice, None)
				.await
				.map(Arc::new),
		}
	}

	/// Answers `question`.
	pub async fn answer(&self, question: &Question) -> Result<ReportView> {
		let scope = self.config.target;
		match question {
			Question::Status(attr) => {
				let catalog = self.catalog().await?;
				Ok(package_info(&catalog, &cache_dir()?, attr)
					.await?
					.view(scope))
			}
			Question::Provides { executable, fetch } => {
				let catalog = self.catalog().await?;
				let source = catalog.source();
				let cache = cache_dir()?;
				let index = match FileIndex::cached(source, &cache) {
					Some(index) => index,
					None if *fetch => {
						FileIndex::update(source, &cache, &ReleaseHosts::from_env(), None).await?
					}
					None => {
						let mut view =
							ReportView::new(format!("No executable index for {source} yet"));
						view.section(
							"What it needs",
							vec![
								"the nixpkgs release of the same revision, which is downloaded once (about 42 MB)"
									.into(),
							],
						);
						view.action(
							format!("Download it and look up {executable}"),
							Step::Ask(Question::Provides {
								executable: executable.clone(),
								fetch: true,
							}),
						);
						return Ok(view);
					}
				};
				Ok(index.provides(source, executable).await?.view())
			}
			Question::Why { name, evaluate } => {
				let engine = Engine::with_config(self.config.clone())?;
				let environment = Environment::from_process()?;
				let target = if *evaluate {
					Some(crate::preflight::config_for(&self.config, scope).await?)
				} else {
					None
				};
				let mut view = explain(&engine, &environment, name, target.as_ref())
					.await
					.view();
				if !evaluate {
					view.action(
						format!("Also evaluate {}", scope.label()),
						Step::Ask(Question::Why {
							name: name.clone(),
							evaluate: true,
						}),
					);
				}
				Ok(view)
			}
			Question::Versions { attr, everywhere } => {
				let engine = Engine::with_config(self.config.clone())?;
				let catalog = self.catalog().await?;
				let lookup = if *everywhere {
					Lookup {
						channels: vec![self.config.channel.clone()],
						history: true,
					}
				} else {
					Lookup::default()
				};
				let mut view = versions(&engine, scope, &catalog, attr, &lookup)
					.await?
					.view();
				if !everywhere {
					view.action(
						format!(
							"Also look in {} and the commit history",
							self.config.channel
						),
						Step::Ask(Question::Versions {
							attr: attr.clone(),
							everywhere: true,
						}),
					);
				}
				Ok(view)
			}
			Question::Pin { attr, revision } => {
				let engine = Engine::with_config(self.config.clone())?;
				let system = noxios_settings_engine::source::host_system()?;
				Ok(check_pin(
					&engine,
					scope,
					attr,
					&PinChoice::Revision(revision.clone()),
					&system,
				)
				.await?
				.view(scope))
			}
			Question::PlanApplications(change) => {
				let catalog = self.catalog().await?;
				Ok(Applications::from_process()?
					.plan(
						&self.config,
						&Environment::from_process()?,
						Some(catalog.source()),
						std::slice::from_ref(change),
					)
					.await?
					.view())
			}
			Question::Applications => Ok(Applications::from_process()?
				.status(&Environment::from_process()?)?
				.view()),
		}
	}

	/// Carries out a step that changes only the user application scope.
	/// `None` for a step the interface has to queue itself.
	pub async fn carry_out(&self, step: &Step) -> Option<Result<ReportView>> {
		let change = async {
			let applications = Applications::from_process()?;
			let environment = Environment::from_process()?;
			let applied = match step {
				Step::Apply(plan) => applications.apply(plan, &environment).await?,
				_ => applications.rollback(None, true, &environment).await?,
			};
			Ok(applied.view())
		};
		match step {
			Step::Apply(_) | Step::Rollback => Some(change.await),
			Step::Queue(_) | Step::Connect | Step::Ask(_) => None,
		}
	}
}
