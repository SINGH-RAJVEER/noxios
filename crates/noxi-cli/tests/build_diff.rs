//! `noxi build-diff` on derivations that really build differently.
mod common;

use std::collections::BTreeMap;
use std::fs;

use common::{Fixture, fails, ok, text};
use serde_json::Value;

/// A derivation with two outputs, each file of which differs for one reason.
fn different(fixture: &Fixture) -> String {
	// A string in the read-only data of a real ELF file to overwrite.
	let program = fs::read(format!("{}/bin/busybox", fixture.busybox)).unwrap();
	let wanted = b"BusyBox is copyrighted by";
	let offset = program
		.windows(wanted.len())
		.position(|window| window == wanted)
		.unwrap();
	fixture.derivation(
		"different",
		&format!(
			r#"
				sleep 1
				mkdir $out $dev; cd $out
				date > date
				echo "built at $(date +%s) by hand" > epoch
				seq 1 30 | shuf > order
				directory=$(mktemp -d); echo "compiled from $directory/x.c" > path
				echo same > $directory/same; tar -C $directory -cf archive.tar same
				gzip -c archive.tar > archive.tar.gz
				cp $bb/bin/busybox program; chmod u+w program
				date '+%Y-%m-%d %H:%M:%S' | tr -d '\n' | dd of=program bs=1 seek={offset} conv=notrunc 2> /dev/null
				cat /proc/sys/kernel/random/uuid > uuid
				head -c 6 /dev/urandom > noise
				echo constant > constant
				date +%s > $dev/stamp
			"#
		),
		&format!("outputs = [ \"out\" \"dev\" ]; bb = builtins.storePath {};", fixture.busybox),
	)
}

fn diff(fixture: &Fixture, expression: &str, more: &[&str]) -> (Option<i32>, Value) {
	let mut args = vec!["build-diff", "--json", "--impure", "--expr", expression];
	args.extend(more);
	let output = fixture.noxi(&args);
	let said = text(&output.stderr);
	// The build keeps its directory for the comparison, which removes it again.
	if said.contains("keeping build directory") && !more.contains(&"--keep") {
		assert!(said.contains("removed build directory"), "{said}");
	}
	(
		output.status.code(),
		serde_json::from_slice(&output.stdout)
			.unwrap_or_else(|_| panic!("{}", text(&output.stderr))),
	)
}

#[test]
fn every_difference_has_its_cause() {
	let fixture = Fixture::new();
	let (code, report) = diff(&fixture, &different(&fixture), &[]);
	assert_eq!(code, Some(104));
	let mut found: BTreeMap<String, Vec<(String, bool)>> = BTreeMap::new();
	for output in report["outputs"].as_array().unwrap() {
		assert_eq!(output["compared"], true, "{report}");
		for difference in output["differences"].as_array().unwrap() {
			found
				.entry(format!(
					"{}:{}",
					output["name"].as_str().unwrap(),
					difference["path"].as_str().unwrap()
				))
				.or_default()
				.push((
					difference["cause"].as_str().unwrap().to_owned(),
					difference["certain"] == true,
				));
		}
	}
	let expected: BTreeMap<String, Vec<(String, bool)>> = [
		("dev:stamp", "timestamp", true),
		("out:archive.tar", "timestamp", true),
		("out:archive.tar.gz!gzip", "timestamp", true),
		("out:date", "embedded-date", true),
		("out:epoch", "timestamp", true),
		("out:noise", "unexplained", false),
		("out:order", "ordering", true),
		("out:path", "build-path", true),
		("out:program!.rodata", "embedded-date", true),
		("out:uuid", "randomness", true),
	]
	.into_iter()
	.map(|(path, cause, certain)| (path.to_owned(), vec![(cause.to_owned(), certain)]))
	.collect();
	// The header of the compressed archive may hold a time as well.
	found.remove("out:archive.tar.gz");
	assert_eq!(found, expected, "{report:#}");

	// Nothing of the second build is left in the store or beside it.
	let left = |directory: &str| {
		fs::read_dir(fixture.path(directory))
			.unwrap()
			.map(|entry| entry.unwrap().file_name().into_string().unwrap())
			.filter(|name| name.ends_with(".check") || name.starts_with("nix-"))
			.count()
	};
	assert_eq!(left("root/nix/store"), 0);
	assert_eq!(left("root/nix/var/nix/builds"), 0);
}

#[test]
fn what_the_second_build_made_can_be_kept_and_compared_again() {
	let fixture = Fixture::new();
	let expression = fixture.derivation("one", "sleep 1; date +%s > $out", "");
	let (code, report) = diff(&fixture, &expression, &["--keep"]);
	assert_eq!(code, Some(104));
	let output = &report["outputs"][0];
	let kept = output["kept"].as_str().unwrap();
	assert!(kept.ends_with("-one.check"));
	let first = fixture.real(output["path"].as_str().unwrap());
	let again = fixture.noxi(&["build-diff", "--paths", first.to_str().unwrap(), kept]);
	assert_eq!(again.status.code(), Some(104));
	// When the files were built is unknown here.
	let again = text(&again.stdout);
	assert!(again.contains("timestamp (likely)"), "{again}");
	assert!(again.contains("in all: 1 timestamp"), "{again}");
}

#[test]
fn equal_builds_and_errors_are_told_apart() {
	let fixture = Fixture::new();
	let same = fixture.derivation("same", "echo same > $out", "");
	let output = ok(fixture.noxi(&["build-diff", "--impure", "--expr", &same]));
	assert!(output.ends_with("the same in two builds"), "{output}");

	let broken = fixture.derivation("broken", "echo no; exit 3", "");
	let error = fails(fixture.noxi(&["build-diff", "--impure", "--expr", &broken]));
	assert!(error.contains("failed with exit code 3"), "{error}");
	let error = fails(fixture.noxi(&["build-diff", &fixture.busybox]));
	assert!(error.contains("is not a derivation"), "{error}");
	let error = fails(fixture.noxi(&["build-diff", "--paths", "one", "two"]));
	assert!(error.contains("one"), "{error}");
}
