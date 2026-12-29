//! What is copied of a configuration that something else is around, and which
//! files a publish or a restoration replaces.

use std::os::unix::fs::MetadataExt;

use super::*;

/// A channel configuration in `home/config`, beside files that are not of it.
fn channel(git: bool, files: &[(&str, &str)]) -> Fixture {
	let fixture = Fixture::new(false, &[]);
	fixture.write(
		"home/config/configuration.nix",
		"{ imports = [ ./a.nix ]; }",
	);
	fixture.write("home/config/a.nix", "{ }");
	fixture.write("home/diary.txt", "private");
	for (name, text) in files {
		fixture.write(name, text);
	}
	let home = fixture.path("home");
	if git {
		run(super::super::git(&home).args(["init", "--quiet"])).unwrap();
	} else {
		fs::create_dir(home.join(".git")).unwrap();
	}
	fixture
}

fn staged(fixture: &Fixture, choice: &SourceChoice) -> Candidate {
	Candidates::at(fixture.path("candidates"))
		.stage(choice, None, None)
		.unwrap()
}

fn file(fixture: &Fixture, name: &str) -> SourceChoice {
	SourceChoice::File {
		path: fixture.path(name).to_string_lossy().into_owned(),
		attribute: None,
	}
}

/// The files of a copy, without what version control has there.
fn copied(candidate: &Candidate) -> Vec<String> {
	let source = candidate.source();
	let mut names = walk(&source).unwrap();
	names.retain(|name| source.join(name).is_file());
	names.sort();
	names
}

#[test]
fn an_empty_git_directory_above_is_no_repository() {
	let fixture = channel(false, &[]);
	let candidate = staged(&fixture, &file(&fixture, "home/config/configuration.nix"));
	assert_eq!(candidate.root(), fixture.path("home/config"));
	assert_eq!(copied(&candidate), ["a.nix", "configuration.nix"]);
	assert_eq!(candidate.elsewhere(), [""; 0]);

	// A flake there is not taken for one of a repository either.
	fixture.write("home/flake-dir/flake.nix", "{ outputs = _: { }; }");
	let reference = fixture
		.path("home/flake-dir")
		.to_string_lossy()
		.into_owned();
	let flake = staged(&fixture, &SourceChoice::Flake(reference.clone()));
	assert_eq!(copied(&flake), ["flake.nix"]);
	assert_eq!(flake.record.reference, format!("path:{reference}"));
}

#[test]
fn of_a_repository_above_only_what_the_configuration_names_is_copied() {
	let fixture = channel(
		true,
		&[
			(
				"home/config/a.nix",
				"{ imports = [ ../shared/b.nix ../modules ../missing.nix ]; }",
			),
			("home/shared/b.nix", "import ./c.nix"),
			("home/shared/c.nix", "{ }"),
			("home/shared/unused.nix", "{ }"),
			("home/modules/default.nix", "{ }"),
			("home/modules/deep/d.nix", "{ }"),
			("home/linked.nix", "{ }"),
		],
	);
	symlink("../linked.nix", fixture.path("home/config/link.nix")).unwrap();
	let candidate = staged(&fixture, &file(&fixture, "home/config/configuration.nix"));
	assert_eq!(candidate.root(), fixture.path("home"));
	let elsewhere = [
		"linked.nix",
		"modules/deep/d.nix",
		"modules/default.nix",
		"shared/b.nix",
		"shared/c.nix",
	];
	let mut all = vec![
		"config/a.nix",
		"config/configuration.nix",
		"config/link.nix",
	];
	all.extend(elsewhere);
	assert_eq!(copied(&candidate), all);
	assert_eq!(candidate.elsewhere(), elsewhere);
	let said = candidate.copied();
	assert!(said.contains("5 files of the repository"), "{said}");

	// Editing one of them is published, and the rest is never looked at.
	fs::write(candidate.source().join("shared/c.nix"), "{ a = 1; }").unwrap();
	fixture.write("home/diary.txt", "more");
	assert_eq!(candidate.conflicts().unwrap(), []);
	candidate.publish_all().unwrap();
	assert_eq!(fixture.read("home/shared/c.nix").unwrap(), "{ a = 1; }");
	assert_eq!(fixture.read("home/diary.txt").unwrap(), "more");
}

#[test]
fn a_file_added_outside_of_what_was_copied_is_not_written_over_another() {
	let fixture = channel(true, &[]);
	let candidate = staged(&fixture, &file(&fixture, "home/config/configuration.nix"));
	fs::write(candidate.source().join("diary.txt"), "mine").unwrap();
	let changes = candidate.changes().unwrap();
	let staged = candidate.manifest(&candidate.source(), true).unwrap();
	let e = candidate
		.check_changes(&changes, &staged)
		.and_then(|()| candidate.write(&changes, &staged))
		.unwrap_err();
	assert!(e.message.contains("nothing was written"), "{}", e.message);
	assert_eq!(fixture.read("home/diary.txt").unwrap(), "private");
}

#[test]
fn the_directory_above_stands_for_the_files_that_git_knows() {
	let fixture = channel(
		true,
		&[
			("home/config/a.nix", "{ src = ../.; }"),
			("home/known.txt", "known"),
		],
	);
	let home = fixture.path("home");
	run(super::super::git(&home).args(["add", "known.txt"])).unwrap();
	let candidate = staged(&fixture, &file(&fixture, "home/config/configuration.nix"));
	assert_eq!(candidate.elsewhere(), ["known.txt"]);
}

#[test]
fn a_configuration_behind_a_link_is_the_one_it_leads_to() {
	let fixture = Fixture::new(false, &[]);
	let link = fixture.path("nixos");
	symlink(fixture.path("etc"), &link).unwrap();
	let real = fixture.path("etc").to_string_lossy().into_owned();
	for (reference, wanted) in [
		(
			format!("path:{}#host", link.display()),
			format!("path:{real}"),
		),
		(link.to_string_lossy().into_owned(), real.clone()),
	] {
		let candidate = staged(&fixture, &SourceChoice::Flake(reference));
		assert_eq!(candidate.root(), fixture.path("etc"));
		assert_eq!(candidate.record.reference, wanted);
		assert_eq!(
			candidate.place(),
			format!("{} ({real})", link.display()),
			"the name that the user knows is in it"
		);
		assert_eq!(candidate.json()["given"], json!(link.to_string_lossy()));
	}
}

#[test]
fn a_file_of_another_user_is_given_to_who_replaces_it() {
	let user = fs::metadata("/proc/self").unwrap().uid();
	if user == 0 {
		return;
	}
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("a.nix");
	let file = File::create(&path).unwrap();
	let group = file.metadata().unwrap().gid();
	let access = |mode| Access {
		owner: Some(user + 1),
		group,
		mode,
		list: None,
		notes: Vec::new(),
	};
	for (mode, wanted) in [(0o664, 0o664), (0o4464, 0o664), (0o040, 0o440)] {
		let said = access(mode).give(&file).unwrap().unwrap();
		let now = file.metadata().unwrap();
		assert_eq!(now.permissions().mode() & 0o7777, wanted, "{mode:o}");
		assert_eq!((now.uid(), now.gid()), (user, group));
		for part in [
			format!("belongs to user {user} now"),
			format!("user {}", user + 1),
			format!("{wanted:04o}"),
		] {
			assert!(said.contains(&part), "{part}: {said}");
		}
	}
	// A file of one's own is not worth a word.
	let own = Access {
		owner: Some(user),
		..access(0o600)
	};
	assert_eq!(own.give(&file).unwrap(), None);
}

#[test]
fn what_cannot_be_published_is_known_before_it_is_built() {
	let fixture = Fixture::new(false, &[("etc/a.nix", "old"), ("etc/b.nix", "old")]);
	let candidate = fixture.stage().unwrap();
	fs::hard_link(fixture.path("etc/a.nix"), fixture.path("twin")).unwrap();
	assert_eq!(candidate.json()["blocked"], json!([]));
	fs::write(candidate.source().join("a.nix"), "new").unwrap();
	let blocked = &candidate.json()["blocked"];
	assert_eq!(blocked[0]["path"], "a.nix");
	let reason = blocked[0]["reason"].as_str().unwrap();
	assert!(reason.contains("another hard link"), "{reason}");
	let e = candidate
		.replaceable(&candidate.changes().unwrap(), true)
		.unwrap_err();
	let help = e.help.unwrap();
	assert!(
		help.contains(&format!("noxi system candidate publish {}", candidate.id())),
		"{help}"
	);
}

#[test]
fn a_restoration_replaces_linked_and_read_only_files_and_says_so() {
	for git in [false, true] {
		let fixture = Fixture::new(git, &[("etc/a.nix", "now"), ("etc/b.nix", "now b")]);
		fs::hard_link(fixture.path("etc/a.nix"), fixture.path("twin")).unwrap();
		let sealed = fs::Permissions::from_mode(0o444);
		fs::set_permissions(fixture.path("etc/b.nix"), sealed).unwrap();
		let all = Candidates::at(fixture.path("candidates"));
		let mut candidate = all
			.stage_restoration(&fixture.origin(), &Manifest::new())
			.unwrap();
		for name in ["a.nix", "b.nix"] {
			fs::write(candidate.source().join(name), "recorded").unwrap();
		}
		let (_, planned) = candidate.rehearse().unwrap();
		assert!(
			planned
				.iter()
				.any(|note| note.contains("a.nix") && note.contains("another hard link")),
			"{planned:?}"
		);
		assert_eq!(fixture.read("etc/a.nix").unwrap(), "now", "a dry run");

		let done = candidate.overwrite().unwrap();
		assert!(
			done.notes
				.iter()
				.any(|note| note.contains("a.nix") && note.contains("had another hard link")),
			"{:?}",
			done.notes
		);
		assert_eq!(fixture.read("etc/a.nix").unwrap(), "recorded");
		assert_eq!(fixture.read("etc/b.nix").unwrap(), "recorded");
		assert_eq!(
			fixture.read("twin").unwrap(),
			"now",
			"the other name keeps it"
		);
		let mode = fs::metadata(fixture.path("etc/b.nix")).unwrap().mode();
		assert_eq!(mode & 0o777, 0o444);
		let mut kept = contents(&done.kept);
		kept.sort();
		assert_eq!(
			kept,
			[("a.nix", "now".to_owned()), ("b.nix", "now b".to_owned())]
		);
	}
}

#[test]
fn a_restoration_that_cannot_replace_a_file_writes_nothing() {
	if fs::metadata("/proc/self").unwrap().uid() == 0 {
		return;
	}
	let fixture = Fixture::new(false, &[("etc/a.nix", "now"), ("etc/sub/b.nix", "now b")]);
	let all = Candidates::at(fixture.path("candidates"));
	let mut candidate = all
		.stage_restoration(&fixture.origin(), &Manifest::new())
		.unwrap();
	for name in ["a.nix", "sub/b.nix"] {
		fs::write(candidate.source().join(name), "recorded").unwrap();
	}
	let sub = fixture.path("etc/sub");
	fs::set_permissions(&sub, fs::Permissions::from_mode(0o555)).unwrap();
	let e = candidate.overwrite().err().unwrap();
	fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();
	assert_eq!((e.code, e.kept.len()), (codes::SOURCE_RESTORE, 0));
	assert!(e.message.contains("sub"), "{}", e.message);
	assert_eq!(fixture.read("etc/a.nix").unwrap(), "now");
	assert_eq!(fixture.read("etc/sub/b.nix").unwrap(), "now b");
}
