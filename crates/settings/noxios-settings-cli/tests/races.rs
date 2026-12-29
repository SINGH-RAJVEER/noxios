//! What becomes of an edit that somebody saves while a change is written.
//! strace stops the program at one system call after another, the test edits
//! the file, and the program goes on. Nothing here depends on time.

mod support;

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::process::Output;
use std::time::{Duration, Instant};

use support::{Fixture, OLD_REVISION};

const CALLS: &str = "openat,write,rename,renameat,renameat2,linkat,unlink,unlinkat,fsync,fchmod";

/// Runs `command` under strace with `options`. With `held`, the options have
/// stopped it once, and `held` runs meanwhile.
fn traced(
	fixture: &Fixture,
	options: &[String],
	command: &[&str],
	held: Option<&dyn Fn()>,
) -> (Output, String) {
	let log = fixture.path("calls");
	let process = fixture.path("process");
	let start = fixture.path("start");
	let _ = fs::remove_file(&log);
	fixture.script("start", "echo $$ > \"$1.new\"\nshift\nexec \"$@\"\n");
	let [log_name, process_name, start] =
		[&log, &process, &start].map(|path| path.display().to_string());
	let trace = format!("trace={CALLS}");
	let mut outer = vec![
		"strace", "-q", "-y", "-s", "0", "-o", &log_name, "-e", &trace,
	];
	for option in options {
		outer.extend(["-e", option]);
	}
	outer.extend([start.as_str(), process_name.as_str()]);
	let output = std::thread::scope(|scope| {
		let run = scope.spawn(|| fixture.run_in(&outer, command));
		if let Some(held) = held {
			let limit = Instant::now() + Duration::from_secs(60);
			let calls = || fs::read_to_string(&log).unwrap_or_default();
			while !calls().contains("stopped by SIGSTOP") {
				assert!(!run.is_finished(), "{command:?} never stopped: {}", calls());
				assert!(Instant::now() < limit, "{command:?}: {}", calls());
				std::thread::sleep(Duration::from_millis(5));
			}
			held();
			let process = fs::read_to_string(fixture.path("process.new")).expect("process");
			let process: libc::pid_t = process.trim().parse().expect("a process");
			// SAFETY: a signal to the process that this test started and holds.
			assert_eq!(unsafe { libc::kill(process, libc::SIGCONT) }, 0);
		}
		run.join().expect("the run")
	});
	(output, fs::read_to_string(&log).expect("strace log"))
}

const MINE: &str = "# Mine.\n";

/// Saves an edit of `path`: into the file, or as a new file in its place, as
/// editors do.
fn edit(path: &Path, replace: bool) {
	if replace {
		let text = fs::read_to_string(path).unwrap_or_default();
		let new = path.with_extension("edited");
		fs::write(&new, format!("{text}{MINE}")).expect("edit");
		fs::rename(new, path).expect("edit");
	} else {
		fs::OpenOptions::new()
			.append(true)
			.create(true)
			.open(path)
			.and_then(|mut file| file.write_all(MINE.as_bytes()))
			.expect("edit");
	}
}

/// Holds `command` after every call on a file beside `file`, edits `file`, and
/// looks for the edit afterwards. `ways` says whether the edit is a new file.
fn an_edit_stays(fixture: &Fixture, command: &[&str], file: &str, ways: &[bool]) {
	let path = fixture.path(file);
	let (dir, name) = (
		path.parent().expect("parent").to_path_buf(),
		path.file_name().expect("name").to_string_lossy(),
	);
	let saved: Vec<_> = fs::read_dir(&dir)
		.expect("directory")
		.map(|entry| entry.expect("entry").path())
		.filter(|path| path.is_file())
		.map(|path| (path.clone(), fs::read(path).expect("file")))
		.collect();
	let again = || {
		for entry in fs::read_dir(&dir).expect("directory") {
			let path = entry.expect("entry").path();
			if path.is_file() {
				fs::remove_file(path).expect("file");
			}
		}
		for (path, text) in &saved {
			fs::write(path, text).expect("file");
		}
	};
	let run = |more: Option<String>, held: Option<&dyn Fn()>| {
		again();
		traced(fixture, more.as_slice(), command, held)
	};
	// Once without looking, so that later runs make the same calls.
	let (output, _) = run(None, None);
	assert!(
		output.status.success(),
		"{command:?}: {}",
		String::from_utf8_lossy(&output.stderr)
	);
	let (_, calls) = run(None, None);
	assert_ne!(
		fs::read(&path).ok().as_ref(),
		saved
			.iter()
			.find(|(saved, _)| *saved == path)
			.map(|(_, text)| text),
		"{command:?} does not change {file}"
	);
	let calls: Vec<(&str, &str)> = calls
		.lines()
		.filter_map(|line| Some((line.split_once('(')?.0, line)))
		.collect();
	let beside = |line: &str| {
		line.contains(&*name)
			|| (line.contains(&dir.display().to_string()) && line.contains(".noxios-settings-"))
	};
	let steps: Vec<usize> = (0..calls.len())
		.filter(|step| beside(calls[*step].1))
		.collect();
	let mut refused = 0;
	for step in &steps {
		let (call, line) = calls[*step];
		let nth = calls[..=*step]
			.iter()
			.filter(|(name, _)| *name == call)
			.count();
		for &replace in ways {
			let stop = format!("inject={call}:signal=STOP:when={nth}");
			let (output, _) = run(Some(stop), Some(&|| edit(&path, replace)));
			let said = String::from_utf8_lossy(&output.stderr);
			let text = fs::read_to_string(&path).unwrap_or_default();
			let what = format!("{command:?}, edited after {line} ({replace}): {said}\n{text}");
			assert!(text.contains(MINE), "{what}");
			if !output.status.success() {
				assert_eq!(output.status.code(), Some(1), "{what}");
				assert!(said.contains("changed"), "{what}");
				refused += 1;
			}
			let left: Vec<_> = fs::read_dir(&dir)
				.expect("directory")
				.map(|entry| entry.expect("entry").file_name())
				.filter(|name| name.to_string_lossy().starts_with(".noxios-settings-"))
				.collect();
			assert!(left.is_empty(), "{what}: {left:?}");
		}
	}
	assert!(steps.len() > 3, "{steps:?}");
	assert!(refused > 0, "{command:?} was never refused");
}

fn home(change: &[&'static str]) -> Vec<&'static str> {
	[
		&["--target", "home-manager"],
		change,
		&["--yes", "--no-rebuild"],
	]
	.concat()
}

#[test]
fn an_edit_during_an_install_stays() {
	let fixture = Fixture::new();
	let command = home(&["install", "finder"]);
	an_edit_stays(&fixture, &command, "config/home.nix", &[false, true]);
}

/// Some file systems cannot exchange two files.
#[test]
fn an_edit_during_an_install_without_an_exchange_stays() {
	let fixture = Fixture::new();
	let command = home(&["install", "finder"]);
	let before = fs::read_to_string(fixture.path("config/home.nix")).unwrap();
	let options = ["inject=renameat2:error=EINVAL"];
	let output = traced(&fixture, &options.map(str::to_owned), &command, None).0;
	assert!(
		output.status.success(),
		"{}",
		String::from_utf8_lossy(&output.stderr)
	);
	let text = fs::read_to_string(fixture.path("config/home.nix")).unwrap();
	assert!(text.contains("finder"), "{text}");
	// A lock, a flake, and two configurations, and nothing left beside them.
	assert_eq!(fs::read_dir(fixture.path("config")).unwrap().count(), 4);

	// The call that fails is also where the edit comes: before the new text has
	// its last name, and right before the last look.
	for nth in [1, 2] {
		for replace in [false, true] {
			let path = fixture.path("config/home.nix");
			fs::write(&path, &before).unwrap();
			let fails = format!("inject=renameat2:error=EINVAL:signal=STOP:when={nth}");
			let (output, _) = traced(&fixture, &[fails], &command, Some(&|| edit(&path, replace)));
			let said = String::from_utf8_lossy(&output.stderr);
			assert_eq!(output.status.code(), Some(1), "{nth}, {replace}: {said}");
			assert!(said.contains("keeps that edit"), "{said}");
			let text = fs::read_to_string(&path).unwrap();
			assert_eq!(text, format!("{before}{MINE}"), "{nth}, {replace}");
			assert_eq!(fs::read_dir(fixture.path("config")).unwrap().count(), 4);
		}
	}
}

fn an_edit_during_a_pin_stays(replace: bool) {
	let fixture = Fixture::new();
	fixture.package_set("old", "0.5");
	fixture.lock_with_old("nixpkgs", "old");
	fixture.ok(&home(&["install", "finder"]));
	let command = home(&["pin", "finder", "--revision", OLD_REVISION]);
	an_edit_stays(&fixture, &command, "config/home.nix", &[replace]);
}

#[test]
fn an_edit_in_place_during_a_pin_stays() {
	an_edit_during_a_pin_stays(false);
}

#[test]
fn an_edit_as_a_new_file_during_a_pin_stays() {
	an_edit_during_a_pin_stays(true);
}

/// The edit keeps an import of a file that is taken back.
#[test]
fn an_import_that_an_edit_keeps_is_named() {
	let fixture = Fixture::new();
	fixture.package_set("old", "0.5");
	fixture.lock_with_old("nixpkgs", "old");
	let command = home(&["pin", "viewer", "--revision", OLD_REVISION]);
	let path = fixture.path("config/home.nix");
	let config = fixture.path("config");
	let before: Vec<_> = fs::read_dir(&config)
		.unwrap()
		.map(|entry| entry.unwrap().path())
		.map(|path| (path.clone(), fs::read(path).unwrap()))
		.collect();
	let (_, calls) = traced(&fixture, &[], &command, None);
	let steps = calls.matches("renameat2(").count();
	let mut named = 0;
	for nth in 1..=steps {
		for entry in fs::read_dir(&config).unwrap() {
			fs::remove_file(entry.unwrap().path()).unwrap();
		}
		for (path, text) in &before {
			fs::write(path, text).unwrap();
		}
		let stop = format!("inject=renameat2:signal=STOP:when={nth}");
		let (output, _) = traced(&fixture, &[stop], &command, Some(&|| edit(&path, false)));
		let said = String::from_utf8_lossy(&output.stderr);
		let text = fs::read_to_string(&path).unwrap();
		assert!(text.contains(MINE), "{nth}: {said}\n{text}");
		assert!(!said.contains("by hand"), "{nth}: {said}");
		let missing = text
			.split_whitespace()
			.filter_map(|word| word.strip_prefix("./"))
			.any(|name| !config.join(name).exists());
		assert_eq!(
			said.contains("still imports"),
			missing,
			"{nth}: {said}\n{text}"
		);
		named += usize::from(missing);
	}
	assert!(named > 0, "no step left an import behind");
}

#[test]
fn an_edit_of_the_application_declaration_stays() {
	let fixture = Fixture::new();
	fixture.ok(&["apps", "add", "viewer", "--yes"]);
	let command = ["apps", "add", "finder", "--yes"];
	let declaration = "home/.config/noxios-settings/applications.nix";
	let path = fixture.path(declaration);
	let before = fs::read(&path).unwrap();
	// Every change also makes a generation, so each step starts from the first.
	for (call, nth) in [("fsync", 1), ("renameat2", 1), ("renameat2", 2)] {
		for replace in [false, true] {
			let _ = fixture.run(&["apps", "rollback", "--to", "1", "--yes"]);
			fs::write(&path, &before).unwrap();
			let stop = format!("inject={call}:signal=STOP:when={nth}");
			let (output, _) = traced(&fixture, &[stop], &command, Some(&|| edit(&path, replace)));
			let said = String::from_utf8_lossy(&output.stderr);
			let text = fs::read_to_string(&path).unwrap();
			assert!(
				text.contains(MINE),
				"{call} {nth} {replace}: {said}\n{text}"
			);
		}
	}
}

#[test]
fn an_edit_of_a_project_stays() {
	let fixture = Fixture::new();
	fixture.project(
		"work",
		"{ pkgs, ... }:\n{\n\tpackages = [ pkgs.viewer ];\n}\n",
		"",
	);
	let at = fixture.path("work").display().to_string();
	let command = ["apps", "--project", &at, "add", "finder", "--yes"];
	an_edit_stays(&fixture, &command, "work/devenv.nix", &[false, true]);
}
