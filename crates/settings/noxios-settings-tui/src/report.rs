//! The popup that answers questions about packages: availability, why
//! something is installed, other versions, executables, and user applications.
//!
//! Core builds every report and its next steps, so this only moves through
//! them. Queued steps go through the session like any other change.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use noxios_settings_core::applications::Applications;
use noxios_settings_core::inquiry::{Inquiry, menu};
use noxios_settings_core::report_view::{Question, ReportView, Step};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, List, ListItem, ListState, Paragraph};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::app::{App, AppEvent, InstalledCursor, QueuedOp, Tab};
use crate::ui::titled_panel;

/// The open popup. Earlier reports stay underneath, so Esc goes back.
pub(crate) struct Panel {
	pub(crate) reports: Vec<ReportView>,
	pub(crate) selected: usize,
	scroll: u16,
	pub(crate) error: Option<String>,
	/// What is being worked out.
	pub(crate) waiting: Option<Waiting>,
	/// Tells a late answer from the one being waited for.
	epoch: u64,
}

pub(crate) struct Waiting {
	/// A change must not be cut short; a question can be.
	changes: bool,
	task: JoinHandle<()>,
}

impl Drop for Waiting {
	fn drop(&mut self) {
		if !self.changes {
			self.task.abort();
		}
	}
}

/// Opens the questions about whatever is selected on the current tab.
pub(crate) fn open(app: &mut App) {
	let (package, typed) = match app.tab {
		Tab::Search => (
			app.results.get(app.selected).map(|hit| hit.attr.clone()),
			app.input.value().trim().to_owned(),
		),
		Tab::Installed => (
			app.installed_cursor().map(|cursor| match cursor {
				InstalledCursor::Managed(package) => package.name,
				InstalledCursor::Flake(flake) => flake.name(),
				InstalledCursor::External(package) => package.name,
			}),
			app.installed_input.value().trim().to_owned(),
		),
		_ => return,
	};
	show(app, menu(package.as_deref(), &typed));
}

/// Opens the panel on `view`.
pub(crate) fn show(app: &mut App, view: ReportView) {
	app.report = Some(Panel {
		reports: vec![view],
		selected: 0,
		scroll: 0,
		error: None,
		waiting: None,
		epoch: 0,
	});
}

fn inquiry(app: &App) -> Inquiry {
	let config = app.session.engine.config.clone();
	Inquiry {
		catalog: app
			.package_catalog
			.clone()
			.filter(|catalog| catalog.installs_from(&config.config_root())),
		choice: app.source_choice.clone(),
		config,
	}
}

/// Works out `question` for the open panel.
pub(crate) fn ask(app: &mut App, tx: &mpsc::Sender<AppEvent>, question: Question) {
	start(app, tx, Step::Ask(question));
}

fn start(app: &mut App, tx: &mpsc::Sender<AppEvent>, step: Step) {
	let inquiry = inquiry(app);
	let Some(panel) = &mut app.report else { return };
	panel.epoch += 1;
	panel.error = None;
	let epoch = panel.epoch;
	let tx = tx.clone();
	let changes = !matches!(step, Step::Ask(_));
	let task = tokio::spawn(async move {
		let answer = match &step {
			Step::Ask(question) => inquiry.answer(question).await,
			step => match inquiry.carry_out(step).await {
				Some(answer) => answer,
				None => return,
			},
		};
		let answer = Box::new(answer.map_err(|error| format!("{error:#}")));
		let _ = tx.send(AppEvent::Report { epoch, answer }).await;
	});
	panel.waiting = Some(Waiting { changes, task });
}

pub(crate) fn on_answer(app: &mut App, epoch: u64, answer: Result<ReportView, String>) {
	let Some(panel) = app.report.as_mut().filter(|panel| panel.epoch == epoch) else {
		return;
	};
	let changed = panel.waiting.take().is_some_and(|waiting| waiting.changes);
	match answer {
		Ok(view) => {
			// What led to a change describes a state that is gone.
			if changed {
				panel.reports.truncate(1);
				app.status = view.title.clone();
			}
			panel.reports.push(view);
			panel.selected = 0;
			panel.scroll = 0;
		}
		Err(error) => panel.error = Some(error),
	}
}

fn choose(app: &mut App, tx: &mpsc::Sender<AppEvent>) {
	let Some(step) = app.report.as_ref().and_then(|panel| {
		let action = panel.reports.last()?.actions.get(panel.selected)?;
		Some(action.step.clone())
	}) else {
		return;
	};
	match step {
		Step::Queue(op) => queue(app, op),
		Step::Connect => {
			let target = app.session.engine.config.target;
			match Applications::from_process() {
				Ok(applications) => {
					let op = applications.connect(&app.session.engine, target);
					queue(app, op);
				}
				Err(error) => {
					if let Some(panel) = &mut app.report {
						panel.error = Some(format!("{error:#}"));
					}
				}
			}
		}
		step @ (Step::Ask(_) | Step::Apply(_) | Step::Rollback) => start(app, tx, step),
	}
}

fn queue(app: &mut App, op: QueuedOp) {
	app.report = None;
	let label = op.label();
	crate::ops::enqueue(
		app,
		op,
		format!("Queued: {label}."),
		format!("Already queued: {label}."),
	);
}

pub(crate) fn handle_key(app: &mut App, tx: &mpsc::Sender<AppEvent>, key: KeyEvent) {
	let Some(panel) = &mut app.report else { return };
	let changing = panel
		.waiting
		.as_ref()
		.is_some_and(|waiting| waiting.changes);
	let actions = panel.reports.last().map_or(0, |view| view.actions.len());
	match key.code {
		KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) && !changing => {
			app.should_quit = true;
		}
		KeyCode::Esc if changing => {
			app.status = "The change is still running.".into();
		}
		KeyCode::Esc => {
			// Esc first stops waiting, then clears an error, then goes back.
			if panel.waiting.take().is_none() && panel.error.take().is_none() {
				panel.reports.pop();
				panel.selected = 0;
				panel.scroll = 0;
			}
			if panel.reports.is_empty() {
				app.report = None;
			}
		}
		KeyCode::Down | KeyCode::Char('j') if actions > 0 => {
			panel.selected = (panel.selected + 1) % actions;
		}
		KeyCode::Up | KeyCode::Char('k') if actions > 0 => {
			panel.selected = (panel.selected + actions - 1) % actions;
		}
		KeyCode::PageDown => panel.scroll = panel.scroll.saturating_add(10),
		KeyCode::PageUp => panel.scroll = panel.scroll.saturating_sub(10),
		KeyCode::Enter if panel.waiting.is_none() => choose(app, tx),
		_ => {}
	}
}

pub(crate) fn draw(f: &mut Frame, app: &App) {
	let Some(panel) = &app.report else { return };
	let Some(view) = panel.reports.last() else {
		return;
	};
	let t = app.theme();
	let screen = f.area();
	let width = screen.width.saturating_sub(4).min(110);
	let inner_width = usize::from(width.saturating_sub(2).max(1));
	let mut lines = Vec::new();
	if let Some(waiting) = &panel.waiting {
		let spinner = crate::ui::SPINNER[app.spinner_frame % crate::ui::SPINNER.len()];
		lines.push(Line::from(Span::styled(
			format!(
				"{spinner} {}",
				if waiting.changes {
					"Changing your user applications..."
				} else {
					"Working it out... Esc stops."
				}
			),
			t.title_style(),
		)));
	}
	if let Some(error) = &panel.error {
		lines.extend(
			wrap(error, "", inner_width)
				.into_iter()
				.map(|line| Line::styled(line, Style::default().fg(Color::Red))),
		);
	}
	for section in &view.sections {
		if !lines.is_empty() {
			lines.push(Line::default());
		}
		lines.push(Line::from(Span::styled(
			section.heading.clone(),
			t.title_style(),
		)));
		lines.extend(
			section
				.lines
				.iter()
				.flat_map(|line| wrap(line, "  ", inner_width))
				.map(Line::from),
		);
	}

	let text_height = u16::try_from(lines.len()).unwrap_or(u16::MAX);
	let text = Paragraph::new(lines);
	let actions = u16::try_from(view.actions.len()).unwrap_or(u16::MAX);
	let limit = screen.height.saturating_sub(2);
	let height = text_height
		.saturating_add(actions)
		.saturating_add(if text_height > 0 { 3 } else { 2 })
		.min(limit);
	let area = Rect::new(
		screen.x + (screen.width - width) / 2,
		screen.y + (screen.height - height) / 2,
		width,
		height,
	);
	f.render_widget(Clear, area);
	let block = titled_panel(
		t,
		Span::styled(format!(" {} ", view.title), t.title_style()),
	);
	let inner = block.inner(area);
	f.render_widget(block, area);
	// A long report scrolls; its actions stay in reach.
	let shown_actions = actions.min(inner.height / 2 + 1);
	let [body, _, list] = Layout::vertical([
		Constraint::Min(0),
		Constraint::Length(u16::from(text_height > 0 && actions > 0)),
		Constraint::Length(shown_actions),
	])
	.areas(inner);
	let scroll = panel.scroll.min(text_height.saturating_sub(body.height));
	f.render_widget(text.scroll((scroll, 0)), body);
	let items: Vec<ListItem> = view
		.actions
		.iter()
		.map(|action| ListItem::new(Span::styled(format!(" {}", action.label), t.name_style())))
		.collect();
	let mut state = ListState::default();
	state.select((!view.actions.is_empty()).then_some(panel.selected));
	f.render_stateful_widget(
		List::new(items)
			.highlight_style(t.selection_style())
			.highlight_symbol("❯"),
		list,
		&mut state,
	);
}

/// Breaks `text` into rows of at most `width` columns, indented further after
/// the first. Store paths are longer than a row, so words are split if needed.
pub(crate) fn wrap(text: &str, indent: &str, width: usize) -> Vec<String> {
	let mut rows = Vec::new();
	for line in text.lines() {
		let deeper = line.len() - line.trim_start().len();
		let first = format!("{indent}{}", &line[..deeper]);
		let rest = format!("{first}  ");
		let mut row = first.clone();
		let mut empty = true;
		for word in line.split_whitespace() {
			let used = row.chars().count();
			if !empty && used + 1 + word.chars().count() > width {
				rows.push(std::mem::replace(&mut row, rest.clone()));
			} else if !empty {
				row.push(' ');
			}
			empty = false;
			for ch in word.chars() {
				if row.chars().count() >= width.max(rest.len() + 1) {
					rows.push(std::mem::replace(&mut row, rest.clone()));
				}
				row.push(ch);
			}
		}
		rows.push(row);
	}
	rows
}

/// Whether something is being worked out, for the spinner.
pub(crate) fn busy(app: &App) -> bool {
	app.report
		.as_ref()
		.is_some_and(|panel| panel.waiting.is_some())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::app::tests::{hit, test_app};
	use noxios_settings_config::Target;
	use noxios_settings_core::applications::Owner;
	use ratatui::Terminal;
	use ratatui::backend::TestBackend;

	fn press(app: &mut App, tx: &mpsc::Sender<AppEvent>, code: KeyCode, modifiers: KeyModifiers) {
		crate::handlers::handle_terminal_event(
			app,
			tx,
			crossterm::event::Event::Key(KeyEvent::new(code, modifiers)),
		);
	}

	fn screen(app: &App) -> String {
		let mut terminal = Terminal::new(TestBackend::new(100, 40)).unwrap();
		terminal.draw(|f| crate::ui::draw(f, app)).unwrap();
		terminal.backend().to_string()
	}

	fn select(app: &mut App, label: &str) {
		let panel = app.report.as_mut().unwrap();
		let actions = &panel.reports.last().unwrap().actions;
		panel.selected = actions
			.iter()
			.position(|action| action.label.contains(label))
			.unwrap_or_else(|| panic!("no {label} in {actions:?}"));
	}

	#[tokio::test]
	async fn a_package_is_explained_and_its_removal_is_queued_from_the_answer() {
		let (tx, mut rx) = mpsc::channel(4);
		let mut app = test_app();
		app.tab = Tab::Search;
		app.results = vec![hit("ripgrep")];
		press(&mut app, &tx, KeyCode::Char('p'), KeyModifiers::CONTROL);
		assert!(screen(&app).contains("Why is ripgrep installed"));

		select(&mut app, "Why is ripgrep installed");
		press(&mut app, &tx, KeyCode::Enter, KeyModifiers::NONE);
		assert!(busy(&app));
		assert!(screen(&app).contains("Working it out"));
		// Reading profiles needs no nix, so the real answer arrives.
		let event = rx.recv().await.unwrap();
		crate::handlers::handle_app_event(&mut app, &tx, event);
		assert!(screen(&app).contains("Not checked"));

		let mut view = ReportView::new("Why ripgrep is here");
		view.action(
			"Remove ripgrep",
			Step::Queue(QueuedOp::Uninstall {
				name: "ripgrep".into(),
				scope: Target::HomeManager,
			}),
		);
		let epoch = app.report.as_ref().unwrap().epoch;
		on_answer(&mut app, epoch, Ok(view));
		let _cancel = app.session.fake_build(Target::HomeManager, "build");
		press(&mut app, &tx, KeyCode::Enter, KeyModifiers::NONE);
		assert!(app.report.is_none());
		assert_eq!(app.session.queue.len(), 1);
	}

	#[tokio::test]
	async fn installing_from_a_channel_offers_the_pin_that_installs_what_was_shown() {
		let (tx, _rx) = mpsc::channel(4);
		let mut app = test_app();
		app.tab = Tab::Search;
		app.results = vec![hit("ripgrep")];
		let rev = "43cfbab572cc6333b7431921eb79ae0027d921e3";
		let source = noxios_settings_engine::source::PackageSource::channel_for_test(
			"nixos-unstable",
			rev,
			"x86_64-linux",
		);
		app.package_catalog = Some(std::sync::Arc::new(
			noxios_settings_engine::search::PackageCatalog::from_hits_for_test(
				source,
				app.results.clone(),
			),
		));
		crate::ops::install_selected(&mut app, &tx);
		assert!(app.session.queue.is_empty());
		let panel = app
			.report
			.as_ref()
			.expect("an explanation instead of an install");
		let shown = panel.reports.last().unwrap();
		assert!(
			matches!(&shown.actions[0].step, Step::Ask(Question::Pin { attr, revision }) if attr == "ripgrep" && revision == rev),
			"{:?}",
			shown.actions
		);
		assert!(screen(&app).contains("Not installed"));
	}

	#[tokio::test]
	async fn a_failure_is_shown_and_a_late_answer_is_dropped() {
		let (tx, _rx) = mpsc::channel(4);
		let mut app = test_app();
		app.tab = Tab::Search;
		app.results = vec![hit("ripgrep")];
		open(&mut app);
		start(
			&mut app,
			&tx,
			Step::Ask(Question::Applications(Owner::User)),
		);
		press(&mut app, &tx, KeyCode::Esc, KeyModifiers::NONE);
		assert!(!busy(&app));
		start(
			&mut app,
			&tx,
			Step::Ask(Question::Applications(Owner::User)),
		);
		on_answer(&mut app, 1, Err("late".into()));
		assert!(app.report.as_ref().unwrap().error.is_none());
		on_answer(&mut app, 2, Err("nix is not installed".into()));
		assert!(screen(&app).contains("nix is not installed"));
		press(&mut app, &tx, KeyCode::Esc, KeyModifiers::NONE);
		press(&mut app, &tx, KeyCode::Esc, KeyModifiers::NONE);
		assert!(app.report.is_none());
		assert!(!app.should_quit);
	}

	#[test]
	fn rows_never_exceed_the_popup_and_lose_nothing() {
		let text = "to remove: nix profile remove --profile /home/someone/.local/state/nix/profiles/profile ripgrep";
		let rows = wrap(text, "  ", 30);
		assert!(rows.iter().all(|row| row.chars().count() <= 30), "{rows:?}");
		let joined: String = rows.concat().split_whitespace().collect();
		assert_eq!(joined, text.split_whitespace().collect::<String>());
	}

	#[tokio::test]
	async fn a_running_change_cannot_be_dismissed() {
		let (tx, _rx) = mpsc::channel(4);
		let mut app = test_app();
		app.tab = Tab::Search;
		open(&mut app);
		app.report.as_mut().unwrap().waiting = Some(Waiting {
			changes: true,
			task: tokio::spawn(async {}),
		});
		press(&mut app, &tx, KeyCode::Esc, KeyModifiers::NONE);
		press(&mut app, &tx, KeyCode::Char('c'), KeyModifiers::CONTROL);
		assert!(app.report.is_some());
		assert!(!app.should_quit);
		assert!(screen(&app).contains("Changing your user applications"));
	}
}
