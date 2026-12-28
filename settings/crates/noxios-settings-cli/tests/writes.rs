//! What a full disk and a kill leave of the files a change edits. The disk is
//! a small tmpfs over the configuration, mounted in a namespace of its own;
//! the kills, and a disk that starts to fail, come from strace, at one system
//! call after another.

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::Output;

use support::{Fixture, OLD_REVISION, busybox};

/// Every file below `dir` with its text, and every directory.
type Tree = BTreeMap<PathBuf, Option<Vec<u8>>>;

fn tree(dir: &Path) -> Tree {
	fn read(dir: &Path, root: &Path, found: &mut Tree) {
		for entry in fs::read_dir(dir).expect("directory") {
			let path = entry.expect("entry").path();
			let text = path.is_file().then(|| fs::read(&path).expect("file"));
			let directory = text.is_none();
			found.insert(path.strip_prefix(root).expect("below").to_owned(), text);
			if directory {
				read(&path, root, found);
			}
		}
	}
	let mut found = Tree::new();
	read(dir, dir, &mut found);
	found
}

fn put_back(dir: &Path, saved: &Tree) {
	if dir.exists() {
		fs::remove_dir_all(dir).expect("directory");
	}
	fs::create_dir_all(dir).expect("directory");
	for (path, text) in saved {
		match text {
			Some(text) => fs::write(dir.join(path), text).expect("file"),
			None => fs::create_dir(dir.join(path)).expect("directory"),
		}
	}
}

fn unfinished(path: &Path) -> bool {
	path.file_name().is_some_and(|name| {
		let name = name.to_string_lossy();
		[".noxios-settings-write-", ".noxios-settings-swap-"]
			.iter()
			.any(|prefix| name.starts_with(prefix))
	})
}

/// The changes, each of which starts from what the one before it left.
const CHANGES: [&[&str]; 3] = [
	&["install", "finder"],
	&["pin", "finder", "--revision", OLD_REVISION],
	&["unpin", "finder"],
];

/// A fixture where `change` comes next, with files that end just below a page,
/// so that one more line needs more of the disk.
fn before(change: usize, dendritic: bool) -> (Fixture, Vec<&'static str>) {
	let fixture = Fixture::new();
	fixture.package_set("old", "0.5");
	fixture.lock_with_old("nixpkgs", "old");
	if dendritic {
		fixture.dendritic();
	}
	let command = |change: usize| {
		[
			&["--target", "home-manager"],
			CHANGES[change],
			&["--yes", "--no-rebuild"],
		]
		.concat()
	};
	for earlier in 0..change {
		fixture.ok(&command(earlier));
	}
	for file in ["home.nix", "modules/desktop.nix", "modules/host.nix"] {
		const NOTE: &str = "# A line of the user's own notes.\n";
		let path = fixture.path("config").join(file);
		if let Ok(mut text) = fs::read_to_string(&path) {
			while text.len() + NOTE.len() < 4090 {
				text.push_str(NOTE);
			}
			let rest = "-".repeat(4090 - text.len());
			fs::write(path, format!("{text}#{rest}\n")).expect("longer file");
		}
	}
	(fixture, command(change))
}

fn a_full_disk_costs_nothing(change: usize, dendritic: bool) {
	const PAGES: usize = 40;
	let (fixture, command) = before(change, dendritic);
	let config = fixture.path("config");
	let busybox = busybox().display().to_string();
	// Leaves `$3` free pages, runs the change, and copies out what it left.
	fixture.script(
		"small-disk",
		"bb=$1; config=$2; pages=$3; saved=$4; left=$5; shift 5\nset -e\n$bb mount -t tmpfs -o size=512k tmpfs $config\n$bb cp -a $saved/. $config/\n$bb dd if=/dev/zero of=$config/.room bs=4096 count=$pages 2>/dev/null\n$bb dd if=/dev/zero of=$config/.full bs=4096 2>/dev/null || true\n$bb rm $config/.room\nset +e\n\"$@\"\ncode=$?\n$bb rm $config/.full\n$bb cp -a $config/. $left/\nexit $code\n",
	);
	let script = fixture.path("small-disk").display().to_string();
	let [at, saved, left] = ["config", "saved", "left"].map(|name| fixture.path(name));
	let before = tree(&config);
	put_back(&saved, &before);
	let mut refused = 0;
	loop {
		let pages = refused.to_string();
		put_back(&left, &Tree::new());
		let paths = [&at, &saved, &left].map(|path| path.display().to_string());
		let output = fixture.run_in(
			&[
				"unshare",
				"--user",
				"--map-root-user",
				"--mount",
				&script,
				&busybox,
				&paths[0],
				&pages,
				&paths[1],
				&paths[2],
			],
			&command,
		);
		let said = String::from_utf8_lossy(&output.stderr).into_owned();
		let after = tree(&left);
		if output.status.success() {
			assert_ne!(after, before, "{command:?} with {pages} pages: {said}");
			break;
		}
		assert_eq!(
			output.status.code(),
			Some(1),
			"{command:?} with {pages} pages: {said}"
		);
		assert!(said.contains("No space left on device"), "{said}");
		assert!(
			after == before,
			"{command:?} with {pages} pages left {:?}, not {:?}: {said}",
			after.keys(),
			before.keys()
		);
		refused += 1;
		assert!(refused < PAGES, "{said}");
	}
	assert!(refused > 0, "{command:?} never met a full disk");
}

/// Runs `command` under strace with `options`, and returns what it did as well.
fn traced(fixture: &Fixture, options: &[&str], command: &[&str]) -> (Output, String) {
	let log = fixture.path("calls").display().to_string();
	let mut outer = vec!["strace", "-qq", "-y", "-s", "0", "-o", &log];
	outer.extend([
		"-e",
		"trace=write,rename,renameat,renameat2,linkat,unlink,unlinkat,fsync,fchmod,fchown,mkdir",
	]);
	for option in options {
		outer.extend(["-e", option]);
	}
	let output = fixture.run_in(&outer, command);
	(output, fs::read_to_string(&log).expect("strace log"))
}

/// The disk fails once some files have their new text, and keeps failing, so
/// that putting them back can fail too.
fn a_disk_that_starts_to_fail_costs_nothing(change: usize, dendritic: bool) {
	let (fixture, command) = before(change, dendritic);
	let (config, state) = (fixture.path("config"), fixture.path("home/.local/state"));
	fs::create_dir_all(&state).expect("state directory");
	let (before, records) = (tree(&config), tree(&state));
	let again = || {
		put_back(&config, &before);
		put_back(&state, &records);
	};
	fixture.ok(&command);
	let after = tree(&config);
	for (failing, restores) in [
		// No room, which a rename does not need.
		(&["fsync:error=ENOSPC"][..], true),
		// No file can take the place of another, or get a new name.
		(&["renameat2:error=EIO"][..], false),
	] {
		let (mut refused, mut kept) = (0, 0);
		for from in 1.. {
			assert!(from < 40, "{command:?} with {failing:?} never succeeds");
			again();
			let options: Vec<String> = failing
				.iter()
				.map(|call| format!("inject={call}:when={from}+"))
				.collect();
			let options: Vec<&str> = options.iter().map(String::as_str).collect();
			let (output, _) = traced(&fixture, &options, &command);
			let said = String::from_utf8_lossy(&output.stderr).into_owned();
			let what = format!("{command:?} with {options:?}: {said}");
			let left = tree(&config);
			if output.status.success() {
				assert!(left == after, "{what}");
				break;
			}
			refused += 1;
			assert_eq!(output.status.code(), Some(1), "{what}");
			if left == before {
				continue;
			}
			assert!(!restores, "{what}");
			// What was not put back is named, with a file that has its text.
			let copies: Vec<(&PathBuf, &Option<Vec<u8>>)> = left
				.iter()
				.filter(|(path, _)| {
					!before.contains_key(*path) && said.contains(&format!("/{}", path.display()))
				})
				.collect();
			for (path, text) in &before {
				assert!(
					left.get(path) == Some(text) || copies.iter().any(|(_, copy)| *copy == text),
					"{what}: {} is lost",
					path.display()
				);
			}
			assert!(!copies.is_empty(), "{what}");
			kept += 1;
			// The next change leaves it alone.
			fixture.ok(&command);
			let left = tree(&config);
			for (path, text) in copies {
				assert_eq!(left.get(path), Some(text), "{what}: {}", path.display());
			}
		}
		assert!(refused > 1, "{command:?} with {failing:?}: {refused}");
		// A dendritic pin first makes the module, and putting that back only
		// removes it.
		let removes = change == 1 && dendritic;
		assert_eq!(
			kept == 0,
			restores || removes,
			"{command:?} with {failing:?}: {kept}"
		);
	}
}

fn a_kill_costs_nothing(change: usize, dendritic: bool) {
	let (fixture, command) = before(change, dendritic);
	let config = fixture.path("config");
	let state = fixture.path("home/.local/state");
	fs::create_dir_all(&state).expect("state directory");
	let (before, kept) = (tree(&config), tree(&state));
	// Once without looking, so every cache is there and each later run
	// makes the same calls.
	fixture.ok(&command);
	put_back(&config, &before);
	put_back(&state, &kept);
	let (output, calls) = traced(&fixture, &[], &command);
	let said = String::from_utf8_lossy(&output.stderr).into_owned();
	assert!(output.status.success(), "{command:?}: {said}");
	let after = tree(&config);
	assert_ne!(after, before, "{command:?}");
	// Only a call on a file of the configuration or of the state changes what
	// a kill leaves.
	let [here, records] = [&config, &state].map(|path| path.display().to_string());
	let calls: Vec<(&str, &str)> = calls
		.lines()
		.filter_map(|line| Some((line.split_once('(')?.0, line)))
		.collect();
	let steps = calls
		.iter()
		.enumerate()
		.filter(|(_, (_, line))| line.contains(&here) || line.contains(&records));
	let mut killed = 0;
	for (step, (call, line)) in steps {
		killed += 1;
		put_back(&config, &before);
		put_back(&state, &kept);
		// strace counts each call by itself.
		let nth = calls[..=step]
			.iter()
			.filter(|(name, _)| name == call)
			.count();
		let (output, _) = traced(
			&fixture,
			&[&format!("inject={call}:signal=KILL:when={nth}")],
			&command,
		);
		let what = format!("{command:?} killed at {line}");
		assert_eq!(output.status.signal(), Some(9), "{what}");
		let left = tree(&config);
		for (path, text) in &left {
			let Some(text) = text else { continue };
			let is = |tree: &Tree| tree.get(path).and_then(Option::as_ref) == Some(text);
			if unfinished(path) || is(&before) || is(&after) {
				continue;
			}
			// A change that writes a file twice can stop between the two.
			let text = String::from_utf8_lossy(text);
			let whole = before
				.get(path)
				.and_then(Option::as_ref)
				.is_some_and(|before| {
					let mut lines = text.lines();
					String::from_utf8_lossy(before)
						.lines()
						.all(|line| line.contains("finder") || lines.any(|kept| kept == line))
				});
			assert!(whole, "{what}: {} has {text}", path.display());
			let file = config.join(path).display().to_string();
			fixture.nix(&["eval", "--file", &file, "--apply", "builtins.typeOf"]);
		}
		for path in before.keys() {
			assert!(
				left.contains_key(path),
				"{what}: {} is gone",
				path.display()
			);
		}
		let named = |tree: &Tree| {
			tree.iter().any(|(path, text)| {
				!unfinished(path)
					&& text
						.as_ref()
						.is_some_and(|text| String::from_utf8_lossy(text).contains("finder"))
			})
		};
		assert!(named(&left) || !named(&before), "{what}: finder is lost");

		// The same command finishes the change and cleans up. Once every file
		// has its new text it has nothing to do, and the next change cleans up.
		let finished = |mut tree: Tree| {
			tree.retain(|path, _| !unfinished(path));
			tree == after
		};
		let done = finished(left);
		let output = fixture.run(&command);
		let said = String::from_utf8_lossy(&output.stderr).into_owned();
		if done {
			assert!(finished(tree(&config)), "{what}: {said}");
		} else {
			assert!(output.status.success(), "{what}: {said}");
			assert!(tree(&config) == after, "{what}: {said}");
		}
	}
	assert!(killed > 3, "{command:?}: {killed} calls");
}

#[test]
fn a_file_that_something_is_mounted_at_is_refused_in_one_plain_sentence() {
	let (fixture, command) = before(0, false);
	let home = fixture.path("config/home.nix");
	let text = fs::read(&home).expect("home.nix");
	fixture.script(
		"mounted",
		"bb=$1; file=$2; shift 2\n$bb mount --bind $file $file && exec \"$@\"\n",
	);
	let [script, file] =
		[fixture.path("mounted"), home.clone()].map(|path| path.display().to_string());
	let busybox = busybox().display().to_string();
	let output = fixture.run_in(
		&[
			"unshare",
			"--user",
			"--map-root-user",
			"--mount",
			&script,
			&busybox,
			&file,
		],
		&command,
	);
	let said = String::from_utf8_lossy(&output.stderr).into_owned();
	assert_eq!(output.status.code(), Some(1), "{said}");
	assert!(said.contains("is a mount point"), "{said}");
	assert_eq!(said.matches(&file).count(), 1, "{said}");
	assert_eq!(fs::read(&home).expect("home.nix"), text);
}

/// The kernel refuses to give a file to a group that the user is not in. That
/// needs a group from outside, so strace refuses it for one of the user's.
#[test]
fn a_file_of_a_group_that_the_user_is_not_in_is_changed_for_nobody_else() {
	let (fixture, command) = before(0, false);
	let home = fixture.path("config/home.nix");
	let own = fs::metadata(&home).expect("home.nix").gid();
	let mut groups = [0; 64];
	// SAFETY: the buffer has room for the number of groups given.
	let count = unsafe { libc::getgroups(64, groups.as_mut_ptr()) };
	let count = usize::try_from(count).expect("groups");
	let Some(other) = groups[..count].iter().find(|group| **group != own) else {
		eprintln!("skipped: this user is in one group only");
		return;
	};
	std::os::unix::fs::chown(&home, None, Some(*other)).expect("another group");
	fs::set_permissions(&home, fs::Permissions::from_mode(0o664)).expect("mode");
	let (output, _) = traced(&fixture, &["inject=fchown:error=EPERM"], &command);
	let said = String::from_utf8_lossy(&output.stderr).into_owned();
	assert!(output.status.success(), "{said}");
	assert!(
		said.contains(&format!("belongs to group {own} now")),
		"{said}"
	);
	let text = fs::read_to_string(&home).expect("home.nix");
	assert!(text.contains("finder"), "{text}");
	let metadata = fs::metadata(&home).expect("home.nix");
	assert_eq!(
		(metadata.gid(), metadata.mode() & 0o7777),
		(own, 0o644),
		"{said}"
	);
}

/// Every change in both layouts, each as a test of its own because together
/// they take minutes.
macro_rules! every_change {
	($($name:ident: $check:ident($change:expr, $dendritic:expr);)*) => {
		$(
			#[test]
			fn $name() {
				$check($change, $dendritic);
			}
		)*
	};
}

every_change! {
	a_full_disk_during_an_install_costs_nothing: a_full_disk_costs_nothing(0, false);
	a_full_disk_during_a_pin_costs_nothing: a_full_disk_costs_nothing(1, false);
	a_full_disk_during_an_unpin_costs_nothing: a_full_disk_costs_nothing(2, false);
	a_full_disk_during_a_dendritic_install_costs_nothing: a_full_disk_costs_nothing(0, true);
	a_full_disk_during_a_dendritic_pin_costs_nothing: a_full_disk_costs_nothing(1, true);
	a_full_disk_during_a_dendritic_unpin_costs_nothing: a_full_disk_costs_nothing(2, true);
	a_disk_that_starts_to_fail_during_a_pin_costs_nothing: a_disk_that_starts_to_fail_costs_nothing(1, false);
	a_disk_that_starts_to_fail_during_an_unpin_costs_nothing: a_disk_that_starts_to_fail_costs_nothing(2, false);
	a_disk_that_starts_to_fail_during_a_dendritic_pin_costs_nothing: a_disk_that_starts_to_fail_costs_nothing(1, true);
	a_disk_that_starts_to_fail_during_a_dendritic_unpin_costs_nothing: a_disk_that_starts_to_fail_costs_nothing(2, true);
	a_kill_during_an_install_costs_nothing: a_kill_costs_nothing(0, false);
	a_kill_during_a_pin_costs_nothing: a_kill_costs_nothing(1, false);
	a_kill_during_an_unpin_costs_nothing: a_kill_costs_nothing(2, false);
	a_kill_during_a_dendritic_install_costs_nothing: a_kill_costs_nothing(0, true);
	a_kill_during_a_dendritic_pin_costs_nothing: a_kill_costs_nothing(1, true);
	a_kill_during_a_dendritic_unpin_costs_nothing: a_kill_costs_nothing(2, true);
}
