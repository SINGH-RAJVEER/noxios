//! The dialog that answers questions about packages: availability, why
//! something is installed, other versions, executables, and user applications.
//!
//! Core builds every report and its next steps. The dialog keeps its own
//! entity, because it is drawn inside the app's frame and cannot read the app.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
	ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
	AppContext as _, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
	Render, StatefulInteractiveElement as _, Styled as _, Task, WeakEntity, Window, div,
	prelude::FluentBuilder as _, px,
};
use noxios_settings_core::Op;
use noxios_settings_core::applications::Applications;
use noxios_settings_core::inquiry::{Inquiry, menu};
use noxios_settings_core::report_view::{Question, ReportView, Step};

use crate::app::{Page, SettingsApp};
use crate::model::InstalledRows;

pub struct Reports {
	app: WeakEntity<SettingsApp>,
	/// The shown report is last; the ones before it are a step back.
	pub reports: Vec<ReportView>,
	pub error: Option<String>,
	/// What is being worked out, and whether it changes something.
	waiting: Option<(bool, Task<()>)>,
}

impl Reports {
	/// A change must not be cut short, so the dialog stays open for it.
	pub fn changing(&self) -> bool {
		matches!(self.waiting, Some((true, _)))
	}

	fn choose(&mut self, step: Step, window: &mut Window, cx: &mut Context<Self>) {
		let Some(app) = self.app.upgrade() else {
			return;
		};
		match step {
			Step::Queue(op) => self.queue(op, window, cx),
			Step::Connect => match Applications::from_process() {
				Ok(applications) => {
					let op = {
						let engine = &app.read(cx).session.engine;
						applications.connect(engine, engine.config.target)
					};
					self.queue(op, window, cx);
				}
				Err(error) => self.error = Some(format!("{error:#}")),
			},
			step => {
				let changes = !matches!(step, Step::Ask(_));
				if changes && app.update(cx, |app, cx| app.repository_blocks_mutation(cx)) {
					self.error = Some("Wait for the version control operation to end.".into());
					cx.notify();
					return;
				}
				let (runtime, inquiry) = {
					let app = app.read(cx);
					(app.runtime.clone(), app.inquiry())
				};
				let job = runtime.spawn(async move {
					match &step {
						Step::Ask(question) => Some(inquiry.answer(question).await),
						step => inquiry.carry_out(step).await,
					}
				});
				self.error = None;
				let task = cx.spawn(async move |this, cx| {
					let answer = match job.await {
						Ok(Some(answer)) => answer.map_err(|error| format!("{error:#}")),
						Ok(None) => return,
						Err(error) => Err(error.to_string()),
					};
					let _ = this.update(cx, |this, cx| this.on_answer(answer, cx));
				});
				self.waiting = Some((changes, task));
			}
		}
		cx.notify();
	}

	fn queue(&mut self, op: Op, window: &mut Window, cx: &mut Context<Self>) {
		window.close_dialog(cx);
		let duplicate = format!("Already queued: {}.", op.label());
		let _ = self
			.app
			.update(cx, |app, cx| app.enqueue(op, duplicate, window, cx));
	}

	pub fn on_answer(&mut self, answer: Result<ReportView, String>, cx: &mut Context<Self>) {
		let changed = self.waiting.take().is_some_and(|(changes, _)| changes);
		match answer {
			Ok(view) => {
				// What led to a change describes a state that is gone.
				if changed {
					self.reports.truncate(1);
				}
				self.reports.push(view);
			}
			Err(error) => self.error = Some(error),
		}
		cx.notify();
	}

	fn back(&mut self, cx: &mut Context<Self>) {
		self.waiting = None;
		self.error = None;
		if self.reports.len() > 1 {
			self.reports.pop();
		}
		cx.notify();
	}
}

impl Render for Reports {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let view = self.reports.last().cloned().unwrap_or_default();
		let muted = cx.theme().muted_foreground;
		let waiting = self.waiting.as_ref().map(|(changes, _)| *changes);
		let depth = self.reports.len();
		v_flex()
			.gap_4()
			.when_some(waiting, |body, changes| {
				body.child(
					h_flex()
						.gap_2()
						.items_center()
						.child(Spinner::new().small())
						.child(if changes {
							"Changing your user applications..."
						} else {
							"Working it out..."
						}),
				)
			})
			.when_some(self.error.clone(), |body, error| {
				body.child(div().text_color(cx.theme().danger).child(error))
			})
			.when(!view.sections.is_empty(), |body| {
				body.child(
					v_flex()
						// A new report starts at its top.
						.id(("report-text", depth))
						.gap_3()
						.max_h(px(420.))
						.overflow_y_scroll()
						.children(view.sections.iter().map(|section| {
							v_flex()
								.gap_1()
								.child(
									div()
										.text_xs()
										.font_weight(FontWeight::SEMIBOLD)
										.text_color(muted)
										.child(section.heading.clone()),
								)
								.children(section.lines.iter().map(|line| {
									let nested = line.starts_with(' ');
									div()
										.text_sm()
										.when(nested, |line| line.pl_4().text_color(muted))
										.child(line.trim_start().to_owned())
								}))
						})),
				)
			})
			.child(
				v_flex()
					.gap_1()
					.items_start()
					.children(view.actions.iter().enumerate().map(|(index, action)| {
						let step = action.step.clone();
						Button::new(("report-action", index))
							.small()
							.ghost()
							.icon(IconName::ArrowRight)
							.label(action.label.clone())
							.disabled(waiting.is_some())
							.on_click(cx.listener(move |this, _, window, cx| {
								this.choose(step.clone(), window, cx);
							}))
					}))
					.when(depth > 1 && waiting != Some(true), |list| {
						list.child(
							Button::new("report-back")
								.small()
								.ghost()
								.icon(IconName::ArrowLeft)
								.label("Back")
								.on_click(cx.listener(|this, _, _, cx| this.back(cx))),
						)
					}),
			)
	}
}

impl SettingsApp {
	pub(crate) fn inquiry(&self) -> Inquiry {
		let config = self.session.engine.config.clone();
		Inquiry {
			catalog: self
				.catalog
				.clone()
				.filter(|catalog| catalog.is_current_for(&config.config_root())),
			choice: self.source_choice.clone(),
			config,
		}
	}

	/// Asks about the row under the keyboard selection.
	pub fn ask_about_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let index = self.keyboard.selected;
		let package = match self.page {
			Page::Packages => self.results.get(index).map(|hit| hit.attr.clone()),
			Page::Installed => {
				let rows = InstalledRows::new(
					&self.session.engine,
					&self.installed_input.read(cx).value(),
				);
				rows.managed
					.iter()
					.map(|package| package.name.clone())
					.chain(rows.flakes.iter().map(|flake| flake.name()))
					.chain(rows.external.iter().map(|package| package.name.clone()))
					.nth(index)
			}
			_ => return,
		};
		self.ask_about(package, window, cx);
	}

	/// Opens the questions about `package`, or about what is typed in the
	/// page's search field when nothing is selected.
	pub fn ask_about(
		&mut self,
		package: Option<String>,
		window: &mut Window,
		cx: &mut Context<Self>,
	) {
		let typed = self
			.active_filter()
			.map(|input| input.read(cx).value().trim().to_string())
			.unwrap_or_default();
		self.show_report(menu(package.as_deref(), &typed), window, cx);
	}

	/// Works out `question` for the open dialog, once the app is free: the
	/// dialog reads it.
	pub fn ask_in_report(&self, question: Question, window: &mut Window, cx: &mut Context<Self>) {
		let Some(reports) = self.reports.clone() else {
			return;
		};
		window.defer(cx, move |window, cx| {
			reports.update(cx, |reports, cx| {
				reports.choose(Step::Ask(question), window, cx);
			});
		});
	}

	/// Opens the dialog on `view`.
	pub fn show_report(&mut self, view: ReportView, window: &mut Window, cx: &mut Context<Self>) {
		let app = cx.entity().downgrade();
		let reports = cx.new(|_| Reports {
			app,
			reports: vec![view],
			error: None,
			waiting: None,
		});
		self.reports = Some(reports.clone());
		window.open_dialog(cx, move |dialog, _, cx| {
			let shown = reports.read(cx);
			let closable = !shown.changing();
			let title = shown
				.reports
				.last()
				.map(|view| view.title.clone())
				.unwrap_or_default();
			dialog
				.w(px(720.))
				.title(title)
				.overlay_closable(closable)
				.keyboard(closable)
				.close_button(closable)
				.child(reports.clone())
		});
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::app::tests::open_default;
	use gpui_kit::TestAppContext;
	use gpui_kit::test::TestWindowExt as _;
	use noxios_settings_config::Target;
	use noxios_settings_engine::search::SearchHit;

	#[gpui_kit::test]
	async fn a_question_leads_to_a_queued_change(cx: &mut TestAppContext) {
		let (app, handle, _runtime) = open_default(cx);
		let _cancel = app.update(cx, |app, cx| {
			app.results = vec![SearchHit {
				attr: "ripgrep".into(),
				pname: "ripgrep".into(),
				version: "1.0".into(),
				description: String::new(),
			}];
			cx.notify();
			app.session.fake_build(Target::HomeManager, "held build")
		});
		cx.simulate_keystrokes(handle.into(), "ctrl-p");
		let reports = app
			.read_with(cx, |app, _| app.reports.clone())
			.expect("dialog");
		reports.read_with(cx, |reports, _| {
			assert_eq!(reports.reports[0].title, "ripgrep");
		});
		cx.update_window(handle.into(), |_, window, cx| {
			window.render_frame(cx);
			assert!(window.find(("report-action", 0usize)).visible());
			// Stands in for the answer, whose first step takes it out again.
			let mut view = ReportView::new("Why ripgrep is here");
			view.section("Runs", vec!["wins: /bin/rg".into(), "  nested".into()]);
			view.action(
				"Remove ripgrep",
				Step::Queue(Op::Uninstall {
					name: "ripgrep".into(),
					scope: Target::HomeManager,
				}),
			);
			reports.update(cx, |reports, cx| reports.on_answer(Ok(view), cx));
			window.render_frame(cx);
			assert!(window.find("report-back").visible());
			window.click(("report-action", 0usize), cx);
		})
		.expect("window");
		app.read_with(cx, |app, _| assert_eq!(app.session.queue.len(), 1));
		cx.update_window(handle.into(), |_, window, cx| {
			assert!(!window.has_active_dialog(cx));
		})
		.expect("window");
	}

	#[gpui_kit::test]
	async fn installing_from_a_channel_offers_the_pin_instead(cx: &mut TestAppContext) {
		let (app, handle, _runtime) = open_default(cx);
		let rev = "43cfbab572cc6333b7431921eb79ae0027d921e3";
		cx.update_window(handle.into(), |_, window, cx| {
			app.update(cx, |app, cx| {
				app.results = vec![SearchHit {
					attr: "ripgrep".into(),
					pname: "ripgrep".into(),
					version: "16.0.0".into(),
					description: String::new(),
				}];
				let source = noxios_settings_engine::source::PackageSource::channel_for_test(
					"nixos-unstable",
					rev,
					"x86_64-linux",
				);
				app.catalog = Some(std::sync::Arc::new(
					noxios_settings_engine::search::PackageCatalog::from_hits_for_test(
						source,
						app.results.clone(),
					),
				));
				app.install(0, window, cx);
			});
		})
		.expect("window");
		app.read_with(cx, |app, _| assert!(app.session.queue.is_empty()));
		let reports = app
			.read_with(cx, |app, _| app.reports.clone())
			.expect("an explanation instead of an install");
		reports.read_with(cx, |reports, _| {
			let shown = &reports.reports[0];
			assert!(
				shown
					.title
					.starts_with("ripgrep 16.0.0 from nixpkgs 43cfbab572cc"),
				"{}",
				shown.title
			);
			assert!(
				matches!(&shown.actions[0].step, Step::Ask(Question::Pin { revision, .. }) if revision == rev)
			);
		});
	}

	#[gpui_kit::test]
	async fn a_failure_is_shown_and_a_running_change_keeps_the_dialog(cx: &mut TestAppContext) {
		let (app, handle, _runtime) = open_default(cx);
		cx.simulate_keystrokes(handle.into(), "ctrl-p");
		let reports = app
			.read_with(cx, |app, _| app.reports.clone())
			.expect("dialog");
		reports.update(cx, |reports, cx| {
			reports.waiting = Some((true, Task::ready(())));
			cx.notify();
		});
		cx.update_window(handle.into(), |_, window, cx| window.render_frame(cx))
			.expect("window");
		cx.simulate_keystrokes(handle.into(), "escape");
		cx.update_window(handle.into(), |_, window, cx| {
			assert!(window.has_active_dialog(cx));
			reports.update(cx, |reports, cx| {
				reports.on_answer(Err("nix is not installed".into()), cx);
				assert_eq!(reports.error.as_deref(), Some("nix is not installed"));
			});
			window.render_frame(cx);
		})
		.expect("window");
		cx.simulate_keystrokes(handle.into(), "escape");
		cx.update_window(handle.into(), |_, window, cx| {
			assert!(!window.has_active_dialog(cx));
		})
		.expect("window");
	}
}
