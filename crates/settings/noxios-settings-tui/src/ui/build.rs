use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::titled_panel;
use crate::app::App;
use crate::report::wrap;

pub(super) fn draw_build_body(f: &mut Frame, area: Rect, app: &App) {
	let t = app.theme();
	let title = match app.session.build_label() {
		Some(label) => format!("Build output  ·  {}", label),
		None => "Build output".to_string(),
	};
	let block = titled_panel(t, Span::styled(title, t.title_style()));
	let inner = block.inner(area);
	f.render_widget(block, area);

	let width = usize::from(inner.width);
	let available = usize::from(inner.height);
	let remedies = app.session.remedies();
	let labels = || {
		remedies
			.iter()
			.take(9)
			.enumerate()
			.map(|(index, remedy)| (remedy, format!("{}  {}", index + 1, remedy.label())))
	};
	let actions = |details: bool| -> Vec<Line> {
		labels()
			.flat_map(|(remedy, label)| {
				let detail = remedy
					.detail()
					.filter(|_| details)
					.map(|detail| wrap(detail, "   ", width))
					.unwrap_or_default();
				wrap(&label, "", width).into_iter().map(Line::from).chain(
					detail
						.into_iter()
						.map(|row| Line::from(Span::styled(row, t.version_style()))),
				)
			})
			.collect()
	};
	// The status bar has a single line, which cuts off what an error names last.
	let error = app
		.session
		.last_error
		.as_deref()
		.filter(|_| !app.session.is_building())
		.map(|error| {
			let mut rows = wrap(error, "", width);
			if let Some(reason) = app.session.undo_refused() {
				rows.extend(wrap(&reason, "", width));
			}
			rows
		})
		.unwrap_or_default();
	let notes = |height| {
		about_files(
			&app.session.put_aside,
			&app.session.file_notes,
			width,
			height,
		)
	};
	// Every action has to be on the screen, if need be in one row that is cut
	// off, and half of the rows are for what the messages say.
	let messages = (error.len() + notes(usize::MAX).len()).min(available / 2);
	let actions = [actions(true), actions(false)]
		.into_iter()
		.find(|rows| rows.len() + messages <= available)
		.unwrap_or_else(|| labels().map(|(_, label)| Line::from(label)).collect());
	let room = available.saturating_sub(actions.len());
	let notes = notes(room / 2);
	let mut below: Vec<Line> = shortened(error, room.saturating_sub(notes.len()))
		.into_iter()
		.map(|row| Line::from(Span::styled(row, t.name_style())))
		.collect();
	below.extend(notes.into_iter().map(Line::from));
	below.extend(actions);
	let log_height = available.saturating_sub(below.len());
	let start = app.session.log.len().saturating_sub(log_height);
	let mut text: Vec<Line> = app.session.log[start..]
		.iter()
		.map(|l| Line::from(l.clone()))
		.collect();
	text.extend(below);
	f.render_widget(Paragraph::new(text), inner);
}

/// Where the versions of files are that were given up, and what else the user
/// has to know about files, in at most `height` rows of `width` columns unless
/// the first of each need more.
fn about_files(put_aside: &[String], notes: &[String], width: usize, height: usize) -> Vec<String> {
	let mut rows = listed(put_aside, width, height, "more beside them");
	let left = height.saturating_sub(rows.len());
	rows.extend(listed(notes, width, left, "more notes about files"));
	rows
}

fn listed(notes: &[String], width: usize, height: usize, more: &str) -> Vec<String> {
	let mut rows = Vec::new();
	for (index, note) in notes.iter().enumerate() {
		let next = wrap(note, "", width);
		if index > 0 && rows.len() + next.len() >= height {
			rows.push(format!("and {} {more}", notes.len() - index));
			break;
		}
		rows.extend(next);
	}
	rows
}

/// The first of `rows` and the last ones, which name where files are, in
/// `height` rows.
fn shortened(mut rows: Vec<String>, height: usize) -> Vec<String> {
	if rows.len() > height {
		let last = rows.split_off(rows.len() - height.saturating_sub(2));
		rows.truncate(1);
		rows.push("...".into());
		rows.extend(last);
		rows.truncate(height);
	}
	rows
}

#[cfg(test)]
mod tests {
	use ratatui::Terminal;
	use ratatui::backend::TestBackend;

	use noxios_settings_config::Target;
	use noxios_settings_core::failure::FailedRebuild;
	use noxios_settings_engine::failure::{FailureKind, RebuildFailure};

	use crate::app::tests::test_app;
	use crate::app::{App, Tab};

	/// What is on the screen inside the panel, without the breaks between
	/// rows.
	fn shown(app: &App) -> String {
		let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
		terminal.draw(|f| crate::ui::draw(f, app)).unwrap();
		let buffer = terminal.backend().buffer();
		(0..24)
			.flat_map(|y| (1..79).map(move |x| (x, y)))
			.map(|at| buffer[at].symbol())
			.collect::<String>()
			.split_whitespace()
			.collect()
	}

	#[test]
	fn where_the_version_that_was_given_up_is_can_be_read_in_full() {
		let path = format!(
			"/home/someone/.local/state/noxi/candidates/kept/20261223-101500-1a2b3c/1/{}/configuration.nix",
			"modules/hosts/workstation"
		);
		let mut app = test_app();
		app.session.put_aside = vec![format!("configuration.nix is kept in {path}")];
		assert!(app.visible_tabs().contains(&Tab::Building));
		app.tab = Tab::Building;
		// The rebuild that follows prints more than fits.
		app.session.log = (0..100).map(|line| format!("line {line}")).collect();
		let screen = shown(&app);
		assert!(screen.contains(&path), "{screen}");
		assert!(screen.contains("line99"), "{screen}");

		// What else happened to files is there as well, and alone.
		app.session.file_notes = vec!["home.nix belongs to user 1000 now".into()];
		assert!(shown(&app).contains("home.nixbelongstouser1000now"));
		assert!(shown(&app).contains(&path));
		let put_aside = std::mem::take(&mut app.session.put_aside);
		app.session.log.clear();
		assert!(app.visible_tabs().contains(&Tab::Building));
		assert!(shown(&app).contains("home.nixbelongstouser1000now"));
		app.session.put_aside = put_aside;
		app.session.log = (0..100).map(|line| format!("line {line}")).collect();

		// An error names what it put aside last.
		app.session.put_aside.clear();
		app.session.last_error = Some(format!(
			"rebuild nixos: the staged copy could not be saved, because a file could not be replaced: configuration.nix is kept in {path}"
		));
		assert!(shown(&app).contains(&path), "{}", shown(&app));

		// Many files leave room for the rest.
		app.session.last_error = None;
		app.session.put_aside = (0..40)
			.map(|file| format!("{file}.nix is kept in {path}"))
			.collect();
		let screen = shown(&app);
		assert!(screen.contains("morebesidethem"), "{screen}");
		assert!(screen.contains("line99"), "{screen}");
	}

	#[test]
	fn a_long_error_leaves_the_recovery_actions_on_the_screen() {
		let files: Vec<String> = (0..12)
			.map(|file| format!("modules/hosts/workstation/hardware/graphics/file-{file}.nix"))
			.collect();
		let path = "/home/someone/.local/state/noxi/candidates/kept/20261223-101500-1a2b3c/1/modules/last.nix";
		let mut app = test_app();
		app.tab = Tab::Building;
		app.session.log = (0..100).map(|line| format!("line {line}")).collect();
		app.session.last_error = Some(format!(
			"rebuild nixos: both changed: {}; modules/last.nix is kept in {path}",
			files.join(", ")
		));
		app.session.put_aside = vec![format!("first.nix is kept in {path}.first")];
		app.session.last_failure = Some(FailedRebuild {
			scope: Target::NixosSystem,
			failure: RebuildFailure {
				kind: FailureKind::Conflict { files },
				summary: String::new(),
			},
			batch: Vec::new(),
			activation: noxios_settings_core::Activation::Configuration,
		});
		let remedies = app.session.remedies();
		assert!(remedies.len() > 1, "{remedies:?}");
		let screen = shown(&app);
		for (index, remedy) in remedies.iter().enumerate() {
			let label: String = format!("{}{}", index + 1, remedy.label())
				.split_whitespace()
				.collect();
			let start: String = label.chars().take(20).collect();
			assert!(screen.contains(&start), "{start}: {screen}");
		}
		assert!(screen.contains("rebuildnixos:bothchanged"), "{screen}");
		assert!(
			screen.contains(&format!("modules/last.nixiskeptin{path}")),
			"{screen}"
		);
		assert!(screen.contains(&format!("{path}.first")), "{screen}");
	}
}
