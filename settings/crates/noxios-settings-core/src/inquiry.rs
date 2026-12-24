//! The questions the terminal and desktop interfaces ask about packages,
//! answered away from their event loops.
//!
//! The command line calls the same features with more options; this picks the
//! ones a list of buttons can offer and returns a report to show.

use std::sync::Arc;

use anyhow::Result;
use noxios_settings_config::{Config, Target};
use noxios_settings_engine::package_status::{PackageStatus, package_status};
use noxios_settings_engine::search::{PackageCatalog, SearchHit};
use noxios_settings_engine::source::{Origin, PackageSource, short};

use crate::applications::{Applications, Change, Owner};
use crate::file_index::{FileIndex, ReleaseHosts};
use crate::package_info::package_info;
use crate::providers::{Environment, explain};
use crate::report_view::{Question, ReportView, Step};
use crate::search::{SourceChoice, cache_dir, load_catalog, resolve_source};
use crate::versions::{Configured, Lookup, PinChoice, check_pin, configured, versions};
use crate::{Engine, Op};

/// Whether installing from `source` builds what was shown. The configuration
/// takes `pkgs.NAME` from its own nixpkgs, so only results from the same
/// packages do. A configuration without a flake is asked about with
/// [`Question::Install`], because naming its nixpkgs takes a nix run.
#[must_use]
pub fn installs_as_shown(config: &Config, source: &PackageSource) -> bool {
	!matches!(source.origin, Origin::Channel { .. })
		|| PackageSource::locked(&config.config_root(), &source.system)
			.is_ok_and(|locked| locked.same_packages(source))
}

/// What the configuration would build for a package found elsewhere.
enum Here {
	/// Not looked at yet.
	Unknown,
	Same,
	Differs {
		source: Box<PackageSource>,
		status: Box<PackageStatus>,
		/// What the evaluated configuration builds, or why it could not be
		/// asked, in which case `status` is that of plain nixpkgs.
		configured: Result<Configured, String>,
	},
	Failed(String),
}

/// Why `hit`, found in a nixpkgs other than the configuration's, is not
/// installed as shown, and the pin that would install that version. The
/// answer to [`Question::Install`] adds what installing would build.
#[must_use]
pub fn install_from_other_source(
	config: &Config,
	hit: &SearchHit,
	source: &PackageSource,
) -> ReportView {
	other_source_view(config, hit, source, &Here::Unknown)
}

/// [`install_from_other_source`] with what the configuration would build, or
/// `None` when that is what `hit` shows.
pub async fn check_install(
	config: &Config,
	hit: &SearchHit,
	source: &PackageSource,
) -> Option<ReportView> {
	match what_is_here(config, hit, source).await {
		Here::Same => None,
		here => Some(other_source_view(config, hit, source, &here)),
	}
}

async fn what_is_here(config: &Config, hit: &SearchHit, source: &PackageSource) -> Here {
	let found = async {
		let here = resolve_source(
			&config.config_root(),
			&SourceChoice::Locked,
			Some(&source.system),
		)
		.await?;
		if here.same_packages(source) {
			return Ok(Here::Same);
		}
		let status = Box::new(package_status(&here, &hit.attr).await?);
		anyhow::Ok(Here::Differs {
			source: Box::new(here),
			status,
			configured: configured(config, config.target, &hit.attr).await,
		})
	};
	found
		.await
		.unwrap_or_else(|error| Here::Failed(format!("{error:#}")))
}

fn other_source_view(
	config: &Config,
	hit: &SearchHit,
	source: &PackageSource,
	here: &Here,
) -> ReportView {
	let attr = &hit.attr;
	let target = match config.target {
		Target::HomeManager => "home-manager",
		Target::NixosSystem => "nixos",
	};
	let own = if config.flake_file().is_file() {
		"the nixpkgs in its lock"
	} else {
		"<nixpkgs>"
	};
	let mut view = ReportView::new(format!("{attr} {} from {source}", hit.version));
	if matches!(here, Here::Same) {
		view.section(
			"Same packages",
			vec![format!(
				"Your configuration takes pkgs.{attr} from {own}, which is this nixpkgs, so installing it builds {}.",
				hit.version
			)],
		);
		view.action(
			format!(
				"Install {attr} {} for {}",
				hit.version,
				config.target.label()
			),
			Step::Queue(Op::Install {
				hit: hit.clone(),
				scope: config.target,
			}),
		);
		return view;
	}
	let mut lines = vec![format!(
		"Your configuration takes pkgs.{attr} from {own}, not from the nixpkgs this was found in."
	)];
	match here {
		Here::Unknown | Here::Same => {}
		Here::Differs {
			source,
			status,
			configured,
		} => {
			let revision = short(source.label());
			let builds = |version: Option<&str>, by: &str| {
				let version = version.unwrap_or("an unnamed version");
				format!(
					"Installing it would build {version} from nixpkgs {revision}{by}{}. `noxi settings --target {target} install {attr}` does that.",
					if version == hit.version {
						String::new()
					} else {
						format!(", not {}", hit.version)
					}
				)
			};
			match configured {
				Ok(Configured {
					by,
					version: Ok(version),
				}) => lines.push(builds(
					version.as_deref(),
					&format!(" with the settings and overlays of {by}"),
				)),
				Ok(Configured { .. }) if !status.exists => lines.push(format!(
					"There, nixpkgs {revision}, is no {attr}, so installing it would break the next rebuild."
				)),
				Ok(Configured {
					by,
					version: Err(error),
				}) => lines.push(format!(
					"There, nixpkgs {revision}, {attr} is refused with the settings and overlays of {by}: {error}"
				)),
				Err(reason) => {
					lines.push(if !status.exists {
						format!(
							"There, nixpkgs {revision}, is no {attr}, so installing it would break the next rebuild."
						)
					} else if !status.usable() {
						format!(
							"There, nixpkgs {revision}, {attr} is not usable: {}.",
							status.concerns().join("; ")
						)
					} else {
						builds(status.version.as_deref(), "")
					});
					lines.push(format!(
						"This is for nixpkgs' default settings. Your configuration's own settings and overlays were not applied, because it could not be evaluated ({reason})."
					));
				}
			}
		}
		Here::Failed(error) => {
			lines.push(format!(
				"What installing it would build is not known: {error}"
			));
		}
	}
	match source.as_locked_nixpkgs() {
		Some(locked) => {
			lines.push(format!(
				"Pinning it to nixpkgs {} installs {} after a check: `noxi settings --target {target} pin {attr} --revision {}`.",
				short(&locked.rev),
				hit.version,
				locked.rev
			));
			view.section("Not installed", lines);
			view.action(
				format!("Check pinning {attr} to nixpkgs {}", short(&locked.rev)),
				Step::Ask(Question::Pin {
					attr: attr.clone(),
					revision: locked.rev,
				}),
			);
		}
		None => {
			lines.push(
				"This source records no GitHub nixpkgs revision, so it cannot be pinned.".into(),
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
	view.action(
		"Your user applications",
		Step::Ask(Question::Applications(Owner::User)),
	);
	view.action(
		"Machine applications, which every user shares",
		Step::Ask(Question::Applications(Owner::Machine)),
	);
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
			Question::Install { hit, source } => {
				let here = what_is_here(&self.config, hit, source).await;
				Ok(other_source_view(&self.config, hit, source, &here))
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
			Question::Applications(owner) => Ok(Applications::owned_by(*owner)?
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
				Step::Apply(plan) => {
					Applications::owned_by(plan.owner)?
						.apply(plan, &environment)
						.await?
				}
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
