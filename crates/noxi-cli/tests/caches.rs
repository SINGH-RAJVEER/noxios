//! Several binary caches of which none has everything.

mod common;

use std::fs;

use common::{Fixture, ok, text};

/// A private cache behind a public one has a package, and the public one what
/// the package refers to. Asking the caches in either order finds both.
#[test]
fn a_package_and_what_it_refers_to_can_come_from_different_caches() {
	let fixture = Fixture::new();
	let low = fixture.derivation("low", "echo low > $out", "");
	let high = fixture.derivation("high", "echo $low > $out", &format!("low = {low};"));
	let paths = [&low, &high].map(|expression| fixture.build(expression, &[]));
	let caches = ["public", "private"].map(|name| fixture.path(name));
	for (cache, path) in caches.iter().zip(&paths) {
		let url = format!("file://{}", cache.display());
		ok(fixture.noxi(&["copy", "--no-check-sigs", "--to", &url, path]));
	}
	let hash = |path: &str| path["/nix/store/".len()..][..32].to_owned();
	fs::remove_file(caches[1].join(format!("{}.narinfo", hash(&paths[0])))).unwrap();
	for priorities in [[10, 20], [20, 10]] {
		// A path goes only after what refers to it.
		for path in paths.iter().rev() {
			ok(fixture.noxi(&["store", "delete", "--ignore-liveness", path]));
		}
		let urls = [0, 1].map(|index| {
			format!(
				"file://{}?priority={}",
				caches[index].display(),
				priorities[index]
			)
		});
		let output = fixture.noxi(&[
			"build",
			"--impure",
			"--no-link",
			"--print-out-paths",
			"--max-jobs",
			"0",
			"--option",
			"require-sigs",
			"false",
			"--substituters",
			&urls.join(" "),
			"--expr",
			&high,
		]);
		assert!(
			output.status.success(),
			"{priorities:?}: {}",
			text(&output.stderr)
		);
		assert_eq!(text(&output.stdout).trim_end(), paths[1]);
		assert!(fixture.real(&paths[0]).exists());
	}
}
