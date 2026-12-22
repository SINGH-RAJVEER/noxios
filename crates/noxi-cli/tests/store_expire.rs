//! `noxi store expire` and `noxi store touch` on a diverted store.
mod common;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Fixture, fails, ok};

/// Sets a link's own modification time far into the past.
fn make_old(link: &Path) {
	assert!(
		Command::new("touch")
			.args(["--no-dereference", "--date=2000-01-01"])
			.arg(link)
			.status()
			.unwrap()
			.success()
	);
}

struct Roots {
	fixture: Fixture,
	stale: PathBuf,
	fresh: PathBuf,
	profile: PathBuf,
}

/// Two out-links, one of them old, and a profile with three generations.
fn roots() -> Roots {
	let fixture = Fixture::new();
	let state = fixture.path("root/nix/var/nix");
	fs::create_dir_all(state.join("gcroots")).unwrap();
	symlink(&fixture.busybox, state.join("gcroots/busybox")).unwrap();
	let profile = state.join("profiles/test");
	let build = |name: &str, extra: &[&str]| {
		fixture.build(
			&fixture.derivation(name, &format!("echo {name} > $out"), ""),
			extra,
		)
	};
	for name in ["one", "two", "three"] {
		build(name, &["--no-link", "--profile", profile.to_str().unwrap()]);
	}
	let stale = fixture.path("project/.direnv/result");
	let fresh = fixture.path("project/result");
	fs::create_dir_all(stale.parent().unwrap()).unwrap();
	build("stale", &["--out-link", stale.to_str().unwrap()]);
	build("fresh", &["--out-link", fresh.to_str().unwrap()]);
	make_old(&stale);
	for generation in ["test-1-link", "test-2-link", "test-3-link"] {
		make_old(&state.join("profiles").join(generation));
	}
	Roots {
		fixture,
		stale,
		fresh,
		profile,
	}
}

impl Roots {
	fn expire(&self, args: &[&str]) -> std::process::Output {
		let mut line = vec!["store", "expire"];
		line.extend(args);
		self.fixture.noxi(&line)
	}

	fn generations(&self) -> Vec<bool> {
		(1..=3)
			.map(|n| {
				self.profile
					.with_file_name(format!("test-{n}-link"))
					.is_symlink()
			})
			.collect()
	}
}

#[test]
fn only_what_is_old_goes_and_only_when_asked() {
	let roots = roots();
	let listed = ok(roots.expire(&["--older-than", "30d"]));
	assert!(listed.contains(".direnv/result"), "{listed}");
	assert!(!listed.contains("project/result"), "{listed}");
	assert!(!listed.contains("test-1-link"), "{listed}");
	assert!(roots.stale.is_symlink());

	ok(roots.expire(&["--older-than", "30d", "--delete"]));
	assert!(!roots.stale.is_symlink());
	assert!(roots.fresh.is_symlink());
	assert_eq!(roots.generations(), [true, true, true]);
}

#[test]
fn profiles_keep_the_current_and_the_newest_generations() {
	let roots = roots();
	ok(roots.expire(&[
		"--older-than",
		"30d",
		"--generations",
		"--keep-latest",
		"1",
		"--delete",
	]));
	assert_eq!(roots.generations(), [false, true, true]);
	assert!(fails(roots.expire(&["--delete"])).contains("needs --older-than"));
}

#[test]
fn pinned_generations_stay() {
	let roots = roots();
	let generation = roots.profile.with_file_name("test-1-link");
	let pin = roots.fixture.path("root/nix/var/nix/gcroots/pin");
	symlink(&generation, &pin).unwrap();
	ok(roots.expire(&["--older-than", "30d", "--generations", "--delete"]));
	assert_eq!(roots.generations(), [true, false, true]);
}

#[test]
fn touched_links_are_young_again() {
	let roots = roots();
	let project = roots.fixture.path("project");
	let touched = ok(roots
		.fixture
		.noxi(&["store", "touch", project.to_str().unwrap()]));
	assert!(touched.contains(".direnv/result"), "{touched}");
	let listed = ok(roots.expire(&["--older-than", "30d"]));
	assert!(!listed.contains(".direnv"), "{listed}");
}
