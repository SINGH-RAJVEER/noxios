//! Links in the place of directories, in the original and in the copy, that
//! are there already or appear at any moment: nothing behind one is changed.
//! And restoring an earlier source, which most of this is about.

use super::*;

/// Everything in `dir` that a write would leave a trace in, also one that was
/// undone: directories have the time of their last change.
fn traces(dir: &Path) -> Vec<String> {
	let mut names = walk(dir).unwrap();
	names.push(String::new());
	names
		.into_iter()
		.map(|name| {
			let path = dir.join(&name);
			let found = path.symlink_metadata().unwrap();
			format!(
				"{name} {:o} {} {} {}.{} {}",
				found.mode(),
				found.ino(),
				found.nlink(),
				found.ctime(),
				found.ctime_nsec(),
				raw(&path).unwrap().unwrap_or_default()
			)
		})
		.collect()
}

/// Whether `text` is in a file somewhere in `dirs`.
fn is_in(dirs: &[PathBuf], text: &str) -> bool {
	dirs.iter().any(|dir| {
		walk(dir)
			.unwrap_or_default()
			.iter()
			.any(|name| fs::read_to_string(dir.join(name)).is_ok_and(|found| found == text))
	})
}

/// Where the link in the place of `etc/mods` leads: a target, and whether the
/// link is absolute.
#[derive(Clone, Copy, Debug)]
enum To {
	Outside { absolute: bool },
	Configuration,
	Copy,
}

impl To {
	/// The directory, and the text of a link to it in `etc`.
	fn find(self, fixture: &Fixture, candidate: &Candidate) -> (PathBuf, PathBuf) {
		match self {
			To::Outside { absolute: true } => (fixture.path("out"), fixture.path("out")),
			To::Outside { absolute: false } => (fixture.path("out"), "../out".into()),
			To::Configuration => (fixture.path("etc/real"), "real".into()),
			To::Copy => {
				let dir = candidate.source().join("mods");
				(dir.clone(), dir)
			}
		}
	}
}

/// Files that are the same in a directory and in the ones that a link in its
/// place leads to, so that only the path tells them apart. `out` also has the
/// new version of one.
fn alike(git: bool) -> Fixture {
	let mut files = Vec::new();
	for dir in ["etc/mods", "etc/real", "out"] {
		for name in ["x.nix", "y.nix", "gone.nix", "below/z.nix"] {
			files.push((format!("{dir}/{name}"), format!("old {name}")));
		}
	}
	files.push(("out/y.nix".to_owned(), "new y.nix".to_owned()));
	let files: Vec<(&str, &str)> = files
		.iter()
		.map(|(name, text)| (name.as_str(), text.as_str()))
		.collect();
	let fixture = Fixture::new(git, &files);
	for dir in ["etc/mods", "etc/real", "out"] {
		fs::create_dir_all(fixture.path(dir).join("empty")).unwrap();
	}
	fixture
}

/// Change a file, add one, and remove one, a directory and an empty one.
fn change(dir: &Path) {
	fs::write(dir.join("x.nix"), "new x.nix").unwrap();
	fs::write(dir.join("y.nix"), "new y.nix").unwrap();
	fs::remove_file(dir.join("gone.nix")).unwrap();
	fs::remove_dir_all(dir.join("below")).unwrap();
	let _ = fs::remove_dir(dir.join("empty"));
	fs::create_dir_all(dir.join("more/below")).unwrap();
	fs::write(dir.join("more/below/a.nix"), "new a.nix").unwrap();
}

/// Put a link to `text` in the place of `dir`, which gets another name.
fn swap_for_link(dir: &Path, moved: &Path, text: &Path) {
	fs::rename(dir, moved).unwrap();
	symlink(text, dir).unwrap();
}

/// Run `work` with `act` at one moment after the other, until it ends before
/// that. `check` gets the number of the moment.
fn at_every_moment<T, S>(
	least: usize,
	setup: impl Fn() -> S,
	act: impl Fn(&S) -> Box<dyn FnOnce()>,
	work: impl Fn(&mut S) -> T,
	check: impl Fn(usize, &mut S, T),
) {
	for moment in 0.. {
		let mut state = setup();
		MEANWHILE.set(Some((moment, act(&state))));
		let result = work(&mut state);
		if MEANWHILE.take().is_some() {
			assert!(moment >= least, "only {moment} moments");
			return;
		}
		check(moment, &mut state, result);
	}
}

struct State {
	fixture: Fixture,
	candidate: Candidate,
	publish: Option<Publish>,
	/// Where the link leads, its text, and what was there.
	behind: PathBuf,
	text: PathBuf,
	before: Vec<String>,
}

/// Replace a directory of the original with a link at every moment of a
/// publish, or with `undoing` of undoing one.
fn linked_at_every_moment(git: bool, to: To, undoing: bool) {
	at_every_moment(
		10,
		|| {
			let fixture = alike(git);
			let candidate = fixture.stage().unwrap();
			change(&candidate.source().join("mods"));
			let publish = undoing.then(|| candidate.publish_all().unwrap());
			let (behind, text) = to.find(&fixture, &candidate);
			let before = traces(&behind);
			State {
				fixture,
				candidate,
				publish,
				behind,
				text,
				before,
			}
		},
		|state| {
			let (dir, moved) = (
				state.fixture.path("etc/mods"),
				state.fixture.path("etc/moved"),
			);
			let text = state.text.clone();
			Box::new(move || swap_for_link(&dir, &moved, &text))
		},
		|state| {
			if let Some(publish) = &state.publish {
				let undone = publish.restore();
				return undone.is_clean();
			}
			let staged = state.candidate.manifest(&state.candidate.source(), true);
			let changed = state.candidate.changes().unwrap();
			state.candidate.write(&changed, &staged.unwrap()).is_ok()
		},
		|moment, state, is_clean| {
			let what = format!("git {git}, {to:?}, undoing {undoing}, moment {moment}");
			assert_eq!(traces(&state.behind), state.before, "{what}");
			let recovered = state.candidate.with_lock(Candidate::recover);
			assert_eq!(traces(&state.behind), state.before, "{what}: recovery");
			assert!(state.fixture.path("etc/mods").is_symlink(), "{what}");
			// Every original is in the directory that was moved, or kept.
			let places = [
				state.fixture.path("etc/moved"),
				state.fixture.path("candidates/kept"),
				state.candidate.dir.join(BACKUP),
			];
			if !is_clean || undoing {
				for name in ["x.nix", "y.nix", "gone.nix", "below/z.nix"] {
					assert!(
						is_in(&places, &format!("old {name}")),
						"{what}: {name} is lost; {recovered:?}"
					);
				}
			}
		},
	);
}

#[test]
fn a_link_that_appears_during_a_publish_is_not_followed() {
	// Each moment is a configuration of its own, so not every combination.
	for to in [To::Outside { absolute: true }, To::Copy] {
		linked_at_every_moment(false, to, false);
	}
}

#[test]
fn a_link_that_appears_during_an_undoing_is_not_followed() {
	for to in [To::Outside { absolute: false }, To::Configuration] {
		linked_at_every_moment(false, to, true);
	}
}

#[test]
fn a_link_that_appears_during_a_publish_with_git_is_not_followed() {
	linked_at_every_moment(true, To::Outside { absolute: true }, false);
	linked_at_every_moment(true, To::Configuration, true);
}

#[test]
fn a_file_behind_a_directory_that_is_a_link_by_now_is_not_copied() {
	for to in [
		To::Outside { absolute: true },
		To::Outside { absolute: false },
		To::Configuration,
	] {
		let fixture = alike(true);
		fs::set_permissions(fixture.path("out/x.nix"), fs::Permissions::from_mode(0o440)).unwrap();
		fs::hard_link(fixture.path("out/x.nix"), fixture.path("second")).unwrap();
		let (behind, text) = match to {
			To::Configuration => (fixture.path("etc/real"), PathBuf::from("real")),
			To::Outside { absolute: false } => (fixture.path("out"), "../out".into()),
			_ => (fixture.path("out"), fixture.path("out")),
		};
		swap_for_link(&fixture.path("etc/mods"), &fixture.path("moved"), &text);
		let before = traces(&behind);
		let candidate = fixture.stage().unwrap();
		assert_eq!(traces(&behind), before, "{to:?}");
		let copy = candidate.source().join("mods");
		assert_eq!(copy.read_link().unwrap(), text, "{to:?}");
		assert_eq!(candidate.changes().unwrap(), [], "{to:?}");
		assert_eq!(candidate.conflicts().unwrap(), [], "{to:?}");
	}
}

/// A candidate whose copy is behind the original in every way.
fn behind_the_original(git: bool) -> State {
	let fixture = alike(git);
	let candidate = fixture.stage().unwrap();
	let mods = fixture.path("etc/mods");
	change(&mods);
	fs::create_dir_all(mods.join("fresh/empty")).unwrap();
	let behind = fixture.path("out");
	State {
		before: traces(&behind),
		text: behind.clone(),
		fixture,
		candidate,
		publish: None,
		behind,
	}
}

#[test]
fn a_refresh_changes_nothing_behind_a_link_in_the_copy() {
	for git in [false, true] {
		for settle in [Settle::Report, Settle::Staged, Settle::Original] {
			let mut state = behind_the_original(git);
			let mods = state.candidate.source().join("mods");
			swap_for_link(&mods, &state.fixture.path("moved"), &state.text);
			let _ = state.candidate.refreshed(settle, &[]);
			assert_eq!(traces(&state.behind), state.before, "git {git}, {settle:?}");
		}
	}
}

#[test]
fn a_link_that_appears_in_the_copy_during_a_refresh_is_not_followed() {
	for git in [false, true] {
		at_every_moment(
			8,
			|| behind_the_original(git),
			|state| {
				let mods = state.candidate.source().join("mods");
				let (moved, text) = (state.fixture.path("moved"), state.text.clone());
				Box::new(move || swap_for_link(&mods, &moved, &text))
			},
			|state| state.candidate.refreshed(Settle::Report, &[]).map(drop),
			|moment, state, _| {
				assert_eq!(
					traces(&state.behind),
					state.before,
					"git {git}, moment {moment}"
				);
			},
		);
	}
}

#[test]
fn a_copy_or_a_repository_that_is_a_link_is_not_written_through() {
	for (git, name) in [(true, ".git"), (true, ""), (false, "")] {
		let fixture = Fixture::new(git, &[("etc/a.nix", "old")]);
		let mut candidate = fixture.stage().unwrap();
		fixture.write("etc/a.nix", "mine");
		fixture.write("etc/new.nix", "mine");
		let (copy, original) = if name.is_empty() {
			(candidate.source(), fixture.path("etc"))
		} else {
			(
				candidate.source().join(name),
				fixture.path("etc").join(name),
			)
		};
		swap_for_link(&copy, &fixture.path("moved"), &original);
		let before = traces(&original);
		let e = candidate.refresh(Settle::Original, &[]).unwrap_err();
		assert!(
			e.message.contains("is not the directory that noxi made"),
			"{}",
			e.message
		);
		if git {
			assert!(candidate.track().is_err());
		}
		assert_eq!(traces(&original), before, "git {git}, {name}");
		// Discarding it takes the link and nothing else.
		candidate.discard().unwrap();
		assert_eq!(traces(&original), before, "git {git}, {name}");
	}
}

#[test]
fn a_repository_in_a_linked_copy_is_not_removed() {
	let fixture = Fixture::new(true, &[]);
	let flake = format!("path:{}", fixture.path("etc").display());
	let mut candidate = Candidates::at(fixture.path("candidates"))
		.stage(&SourceChoice::Flake(flake), None, None)
		.unwrap();
	candidate.copy_vcs().unwrap();
	swap_for_link(
		&candidate.source(),
		&fixture.path("moved"),
		&fixture.path("etc"),
	);
	let before = traces(&fixture.path("etc/.git"));
	assert!(candidate.copy_vcs().is_err());
	assert_eq!(traces(&fixture.path("etc/.git")), before);
}

// Restoring an earlier source.

/// The source as the snapshot of a generation would have it: `files`, where
/// `d` is a directory, and a text otherwise one of a file.
fn restored(
	fixture: &Fixture,
	files: &[(&str, &str)],
	dry_run: bool,
) -> Result<(Substituted, Vec<Change>, Vec<Kept>)> {
	let sha = |text: &str| -> String {
		let digest = Sha256::digest(text.as_bytes());
		digest.iter().map(|byte| format!("{byte:02x}")).collect()
	};
	let mut wanted = Manifest::from([("flake.nix".to_owned(), format!("f:{}", sha("old")))]);
	let mut texts = BTreeMap::from([(sha("old"), "old".to_owned())]);
	for (name, text) in files {
		let entry = if *text == "d" {
			"d".to_owned()
		} else {
			texts.insert(sha(text), (*text).to_owned());
			format!("f:{}", sha(text))
		};
		wanted.insert((*name).to_owned(), entry);
	}
	let content = |digest: &str| Ok(texts[digest].clone().into_bytes());
	let origin = fixture.origin();
	let mut candidate =
		Candidates::at(fixture.path("candidates")).stage_restoration(&origin, &wanted)?;
	let substituted = candidate.substitute(&wanted, &BTreeMap::new(), &content, false);
	let result = substituted.and_then(|substituted| {
		if dry_run {
			return Ok((substituted, candidate.rehearse()?.0, Vec::new()));
		}
		let done = candidate.overwrite()?;
		Ok((substituted, done.changed, done.kept))
	});
	let _ = candidate.discard();
	result
}

impl Fixture {
	pub(super) fn origin(&self) -> Origin {
		let (kind, file) = if self.git {
			("flake", "etc")
		} else {
			("file", "etc/flake.nix")
		};
		Origin {
			root: self.path("etc"),
			kind: kind.to_owned(),
			reference: self.path(file).to_string_lossy().into_owned(),
			attribute: None,
			nixos_config: None,
		}
	}
}

#[test]
fn a_restoration_changes_nothing_behind_a_link() {
	for git in [false, true] {
		for text in ["out", "../out", "real"] {
			let fixture = alike(git);
			let (behind, link) = if text == "out" {
				(fixture.path("out"), fixture.path("out"))
			} else {
				(fixture.path("etc").join(text), PathBuf::from(text))
			};
			swap_for_link(&fixture.path("etc/mods"), &fixture.path("moved"), &link);
			let files = [
				("mods", "d"),
				("mods/below", "d"),
				("mods/x.nix", "recorded"),
				("mods/below/new.nix", "recorded"),
			];
			let files = if git { &files[2..] } else { &files[..] };
			let what = format!("git {git}, {text}");
			let (before, etc) = (traces(&behind), traces(&fixture.path("etc")));
			let (_, planned, _) = restored(&fixture, files, true).unwrap();
			assert_eq!(traces(&behind), before, "{what}: dry run");
			assert_eq!(traces(&fixture.path("etc")), etc, "{what}: dry run");

			let (_, changed, _) = restored(&fixture, files, false).unwrap();
			assert_eq!(changed, planned, "{what}");
			assert!(!fixture.path("etc/mods").is_symlink(), "{what}");
			for name in ["x.nix", "below/new.nix"] {
				let name = format!("etc/mods/{name}");
				assert_eq!(fixture.read(&name).as_deref(), Some("recorded"), "{what}");
			}
			assert_eq!(traces(&behind), before, "{what}");
		}
	}
}

#[test]
fn a_file_and_a_directory_of_the_same_name_are_restored() {
	for git in [false, true] {
		let fixture = Fixture::new(
			git,
			&[("etc/was-file/a.nix", "now"), ("etc/was-dir", "now")],
		);
		let files = [
			("was-dir", "d"),
			("was-dir/b.nix", "recorded"),
			("was-file", "recorded"),
		];
		let files = if git { &files[1..] } else { &files[..] };
		let (_, _, kept) = restored(&fixture, files, false).unwrap();
		assert_eq!(fixture.read("etc/was-dir/b.nix").unwrap(), "recorded");
		assert_eq!(fixture.read("etc/was-file").unwrap(), "recorded");
		let mut kept = contents(&kept);
		kept.sort();
		assert_eq!(
			kept,
			[
				("was-dir", "now".to_owned()),
				("was-file/a.nix", "now".to_owned())
			],
			"git {git}"
		);
	}
}

#[test]
fn recorded_files_that_git_ignores_by_now_are_left_out_and_named() {
	let fixture = Fixture::new(true, &[("etc/a.nix", "now")]);
	fixture.write("etc/.git/info/exclude", "there.nix\nmissing.nix\n");
	fixture.write("etc/there.nix", "mine");
	let files = [
		("a.nix", "recorded"),
		("there.nix", "recorded"),
		("missing.nix", "recorded"),
	];
	for dry_run in [true, false] {
		let (substituted, changed, _) = restored(&fixture, &files, dry_run).unwrap();
		assert_eq!(substituted.ignored, ["missing.nix", "there.nix"]);
		let changed: Vec<&str> = changed.iter().map(|change| change.path.as_str()).collect();
		assert_eq!(changed, ["a.nix"]);
	}
	assert_eq!(fixture.read("etc/a.nix").unwrap(), "recorded");
	assert_eq!(fixture.read("etc/there.nix").unwrap(), "mine");
	assert!(!fixture.path("etc/missing.nix").exists());
}

#[test]
fn a_restoration_does_not_replace_what_it_cannot_read() {
	for git in [false, true] {
		let fixture = Fixture::new(git, &[("etc/a.nix", "mine"), ("etc/b.nix", "now")]);
		let private = |mode| {
			let mode = fs::Permissions::from_mode(mode);
			fs::set_permissions(fixture.path("etc/a.nix"), mode).unwrap();
		};
		private(0o000);
		for dry_run in [true, false] {
			let files = [("a.nix", "recorded"), ("b.nix", "recorded")];
			let e = restored(&fixture, &files, dry_run).err().unwrap();
			assert_eq!(
				(e.code, e.files.as_slice()),
				(codes::SOURCE_RESTORE, &["a.nix".to_owned()][..])
			);
			assert_eq!(fixture.read("etc/b.nix").unwrap(), "now");
		}
		// One that is not recorded is not in the way, and is mentioned.
		let (substituted, _, _) = restored(&fixture, &[("b.nix", "recorded")], false).unwrap();
		assert_eq!(substituted.others, ["a.nix"], "git {git}");
		private(0o644);
		assert_eq!(fixture.read("etc/a.nix").unwrap(), "mine");
	}
}

#[test]
fn an_original_that_cannot_be_read_any_more_is_not_taken_for_a_removed_one() {
	for git in [false, true] {
		for locked in ["etc/dir/a.nix", "etc/dir"] {
			let fixture = Fixture::new(git, &[("etc/dir/a.nix", "old")]);
			let mut candidate = fixture.stage().unwrap();
			let mode = |mode| {
				let mode = fs::Permissions::from_mode(mode);
				fs::set_permissions(fixture.path(locked), mode).unwrap();
			};
			mode(0o000);
			let what = format!("git {git}, {locked}");
			let conflicts = candidate.conflicts().unwrap();
			let conflict = conflicts
				.iter()
				.find(|change| change.path == "dir/a.nix")
				.unwrap();
			assert_eq!(conflict.kind, "unreadable", "{what}");
			for settle in [Settle::Report, Settle::Original, Settle::Staged] {
				let e = candidate.refresh(settle, &[]).unwrap_err();
				assert_eq!(e.files, ["dir/a.nix"], "{what}");
				assert!(e.message.contains("cannot be read any more"), "{what}");
			}
			let copy = candidate.source().join("dir/a.nix");
			assert_eq!(fs::read_to_string(copy).unwrap(), "old", "{what}");
			mode(0o755);
			candidate.refresh(Settle::Report, &[]).unwrap();
			assert_eq!(candidate.changes().unwrap(), [], "{what}");
		}
	}
}

#[test]
fn the_copy_of_a_killed_restoration_is_removed_by_the_next_command() {
	for stop in 0.. {
		let fixture = Fixture::new(false, &[("etc/a.nix", "now"), ("etc/b.nix", "now b")]);
		let all = Candidates::at(fixture.path("candidates"));
		let mut candidate = all
			.stage_restoration(&fixture.origin(), &Manifest::new())
			.unwrap();
		// Nobody else has to know about it while it is at work.
		assert!(all.list().unwrap().is_empty());
		fs::write(candidate.source().join("a.nix"), "recorded").unwrap();
		fs::write(candidate.source().join("b.nix"), "recorded b").unwrap();
		STOP.set(Some((stop, true)));
		let ran = catch_unwind(AssertUnwindSafe(|| candidate.overwrite()));
		let ended = STOP.take().is_some();
		// The kernel gives up the locks of a process that is gone.
		drop(candidate.alive.take());
		assert_eq!(all.list().unwrap().len(), 1);
		let what = format!("step {stop}");
		let mut kept = match ran {
			Ok(done) => done.unwrap().kept,
			Err(_) => Vec::new(),
		};
		let named: BTreeSet<PathBuf> = kept.iter().map(|kept| kept.file.clone()).collect();
		// The next one, which looks for that more than once.
		let mut next = all
			.stage_restoration(&fixture.origin(), &Manifest::new())
			.unwrap();
		assert!(!candidate.dir.exists(), "{what}");
		if ended {
			assert_eq!(next.changes().unwrap(), []);
		}
		fs::write(next.source().join("a.nix"), "recorded").unwrap();
		fs::write(next.source().join("b.nix"), "recorded b").unwrap();
		let mut later = next.overwrite().unwrap().kept;
		if ended {
			// What was printed is not said again, but here nobody was told.
			later.retain(|kept| !named.contains(&kept.file));
		}
		kept.append(&mut later);
		let files: BTreeSet<&PathBuf> = kept.iter().map(|kept| &kept.file).collect();
		assert_eq!(
			files.len(),
			kept.len(),
			"{what}: a version is named twice: {kept:?}"
		);
		let found = contents(&kept);
		for (name, old) in [("a.nix", "now"), ("b.nix", "now b")] {
			assert!(
				found.contains(&(name, old.to_owned())),
				"{what}: {old} is lost: {found:?}"
			);
		}
		assert_eq!(fixture.read("etc/a.nix").unwrap(), "recorded", "{what}");
		assert_eq!(fixture.read("etc/b.nix").unwrap(), "recorded b", "{what}");
		all_are_named(&fixture, &kept, &what);
		if ended {
			assert!(stop > 3, "{what}");
			break;
		}
	}
}

#[test]
fn a_file_that_is_only_behind_a_link_is_no_reason_to_refuse() {
	let fixture = alike(false);
	let mut candidate = fixture.stage().unwrap();
	change(&candidate.source().join("mods"));
	swap_for_link(
		&fixture.path("etc/mods"),
		&fixture.path("moved"),
		&fixture.path("out"),
	);
	fs::hard_link(fixture.path("out/x.nix"), fixture.path("twin")).unwrap();
	let before = traces(&fixture.path("out"));
	// The staged directory replaces the link, and not what is behind it.
	candidate.refreshed(Settle::Report, &[]).unwrap();
	let settled = candidate.refreshed(Settle::Staged, &[]).unwrap();
	assert_eq!(settled.conflicts, [""; 0]);
	candidate
		.replaceable(&candidate.changes().unwrap(), true)
		.unwrap();
	candidate.publish_all().unwrap();
	assert_eq!(fixture.read("etc/mods/x.nix").unwrap(), "new x.nix");
	assert_eq!(traces(&fixture.path("out")), before);
}
