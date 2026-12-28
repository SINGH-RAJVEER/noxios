//! `noxi build-diff` on derivations that really build differently.
mod common;

use std::collections::BTreeMap;
use std::fs;
use std::process::Command;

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
		("out:path", "build-path", false),
		("out:program!.rodata", "embedded-date", true),
		("out:uuid", "randomness", false),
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
fn each_part_that_differs_is_reported() {
	let fixture = Fixture::new();
	let compare = |more: &[&str]| {
		let mut args = vec!["build-diff", "--paths", "first", "second"];
		args.extend(more);
		fixture.noxi(&args)
	};
	let causes = |report: &[u8]| -> Vec<(String, String)> {
		let report: Value = serde_json::from_slice(report).unwrap();
		report["outputs"][0]["differences"]
			.as_array()
			.unwrap()
			.iter()
			.map(|difference| {
				let text = |name: &str| difference[name].as_str().unwrap().to_owned();
				(text("path"), text("cause"))
			})
			.collect()
	};
	let write = |first: &[u8], second: &[u8]| {
		fs::write(fixture.path("project/first"), first).unwrap();
		fs::write(fixture.path("project/second"), second).unwrap();
	};

	// A byte of an ELF header beside one of a section.
	let first = fs::read(format!("{}/bin/busybox", fixture.busybox)).unwrap();
	let mut second = first.clone();
	second[8] ^= 1;
	let text = b"BusyBox is copyrighted by";
	let at = first
		.windows(text.len())
		.position(|window| window == text)
		.unwrap();
	second[at] = b'X';
	write(&first, &second);
	let paths: Vec<String> = causes(&compare(&["--json"]).stdout)
		.into_iter()
		.map(|(path, _)| path)
		.collect();
	assert!(
		paths.iter().any(|path| path.ends_with("!headers"))
			&& paths.iter().any(|path| path.ends_with("!.rodata")),
		"{paths:?}"
	);

	// What a line has beside its date, and a file below the build directory
	// that is another one in the same directory.
	write(
		b"2026-12-21T16:21:30+01:00 build 81723\n",
		b"2026-12-22T09:01:02+01:00 build 5521\n",
	);
	let found: Vec<String> = causes(&compare(&["--json"]).stdout)
		.into_iter()
		.map(|(_, cause)| cause)
		.collect();
	assert_eq!(found, ["embedded-date", "unexplained"]);
	write(b"main=/build/src/a.o\n", b"main=/build/src/b.o\n");
	assert_eq!(
		causes(&compare(&["--json"]).stdout),
		[(".".to_owned(), "unexplained".to_owned())]
	);

	// A name with a number is not one that `mktemp` makes, and what looks like
	// one may still have been chosen.
	for (first, second, expected) in [
		("tmp.part01", "tmp.part02", ("unexplained", false)),
		("tmp.version1", "tmp.version2", ("unexplained", false)),
		("tmp.aB3dE5", "tmp.Zx9wV7", ("build-path", false)),
	] {
		write(
			format!("cat /build/{first} x\n").as_bytes(),
			format!("cat /build/{second} x\n").as_bytes(),
		);
		let report: Value = serde_json::from_slice(&compare(&["--json"]).stdout).unwrap();
		let found = &report["outputs"][0]["differences"][0];
		assert_eq!(
			(found["cause"].as_str().unwrap(), found["certain"] == true),
			expected,
			"{report}"
		);
	}

	// A file name does not reach the terminal as it is.
	for directory in ["first", "second"] {
		fs::remove_file(fixture.path("project").join(directory)).unwrap();
		fs::create_dir(fixture.path("project").join(directory)).unwrap();
	}
	fs::write(fixture.path("project/first/\u{1b}[31mred"), "").unwrap();
	let shown = common::text(&compare(&[]).stdout);
	assert!(
		!shown.contains('\u{1b}') && shown.contains("[31mred"),
		"{shown}"
	);
}

#[test]
fn outputs_whose_path_depends_on_their_contents_are_compared() {
	let fixture = Fixture::new();
	let features = [
		"--extra-experimental-features",
		"ca-derivations impure-derivations",
	];
	let addressed =
		"__contentAddressed = true; outputHashMode = \"recursive\"; outputHashAlgo = \"sha256\";";
	let random = "cat /proc/sys/kernel/random/uuid > $out";
	let known = fixture.derivation("known", "echo known > $out", addressed);
	let left = || {
		fs::read_dir(fixture.path("root/nix/store"))
			.unwrap()
			.map(|entry| entry.unwrap().file_name().into_string().unwrap())
			.filter(|name| name.ends_with(".check"))
			.count()
	};
	// Each with the outputs that differ.
	for (name, script, rest, different) in [
		("random", random, addressed.to_owned(), &["out"][..]),
		("same", "echo same > $out", addressed.to_owned(), &[]),
		// Their own path is part of the contents.
		("itself", "echo $out > $out", addressed.to_owned(), &[]),
		(
			"both",
			"cat /proc/sys/kernel/random/uuid > $out; echo $out >> $out",
			addressed.to_owned(),
			&["out"],
		),
		(
			"two",
			"cat /proc/sys/kernel/random/uuid > $a; echo $a > $b",
			format!("{addressed} outputs = [ \"a\" \"b\" ];"),
			&["a"],
		),
		// What is built is another derivation, with the path of the input.
		(
			"inner",
			"cat $known /proc/sys/kernel/random/uuid > $out",
			format!("{addressed} known = {known};"),
			&["out"],
		),
		(
			"outer",
			"cat $known /proc/sys/kernel/random/uuid > $out",
			format!("known = {known};"),
			&["out"],
		),
		(
			"outersame",
			"cat $known > $out",
			format!("known = {known};"),
			&[],
		),
	] {
		let expression = fixture.derivation(name, script, &rest);
		let (code, report) = diff(&fixture, &expression, &features);
		assert_eq!(
			code,
			Some(if different.is_empty() { 0 } else { 104 }),
			"{name}: {report}"
		);
		assert_eq!(
			report["different"],
			!different.is_empty(),
			"{name}: {report}"
		);
		for output in report["outputs"].as_array().unwrap() {
			let changed = different.contains(&output["name"].as_str().unwrap());
			assert_eq!(output["compared"], true, "{name}: {report}");
			assert_eq!(output["identical"], !changed, "{name}: {report}");
		}
		assert_eq!(left(), 0, "{name}");
	}

	let expression = fixture.derivation("random", random, addressed);
	let mut more = features.to_vec();
	more.push("--keep");
	let (_, report) = diff(&fixture, &expression, &more);
	let kept = report["outputs"][0]["kept"].as_str().unwrap();
	assert!(kept.ends_with("-random.check"), "{kept}");
	assert_eq!(left(), 1);
	let writable = Command::new("chmod").arg("u+w").arg(kept).status();
	assert!(writable.unwrap().success());
	fs::remove_file(kept).unwrap();
	// An ordinary check finds nothing to compare it with, as in the reference.
	let mut check = vec![
		"build",
		"--rebuild",
		"--keep-failed",
		"--no-link",
		"--impure",
	];
	check.extend(["--expr", &expression]);
	check.extend(features);
	ok(fixture.noxi(&check));
	assert_eq!(left(), 0);

	// There is nothing that a second build of these could be compared with.
	let impure = fixture.derivation("impure", random, "__impure = true;");
	let (code, report) = diff(&fixture, &impure, &features);
	assert_eq!(code, Some(1), "{report}");
	assert!(report["different"].is_null(), "{report}");
	assert_eq!(report["outputs"][0]["compared"], false, "{report}");
	// A given hash is checked by the build itself.
	fs::write(fixture.path("project/fixed"), "fixed\n").unwrap();
	let hash = ok(fixture.noxi(&["hash", "file", "fixed"]));
	let fixed = |script: &str| {
		fixture.derivation(
			"fixed",
			script,
			&format!("outputHash = \"{hash}\"; outputHashMode = \"flat\";"),
		)
	};
	let (code, report) = diff(&fixture, &fixed("echo fixed > $out"), &[]);
	assert_eq!((code, &report["different"]), (Some(0), &false.into()));
	let error = fails(fixture.noxi(&[
		"build-diff",
		"--impure",
		"--expr",
		&fixed("echo other > $out"),
	]));
	assert!(error.contains("hash mismatch"), "{error}");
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

#[test]
fn a_fifo_in_both_trees_is_not_read() {
	let fixture = Fixture::new();
	for tree in ["first", "second"] {
		let tree = fixture.path("project").join(tree);
		fs::create_dir(&tree).unwrap();
		fs::write(tree.join("file"), "same\n").unwrap();
		assert!(
			std::process::Command::new("mkfifo")
				.arg(tree.join("fifo"))
				.status()
				.unwrap()
				.success()
		);
	}
	let compare = || {
		let mut child = fixture
			.command(std::path::Path::new(env!("CARGO_BIN_EXE_noxi")))
			.args(["build-diff", "--paths", "first", "second"])
			.stdout(std::process::Stdio::piped())
			.stderr(std::process::Stdio::piped())
			.spawn()
			.unwrap();
		for _ in 0..600 {
			if child.try_wait().unwrap().is_some() {
				return child.wait_with_output().unwrap();
			}
			std::thread::sleep(std::time::Duration::from_millis(100));
		}
		child.kill().unwrap();
		panic!("still running after a minute");
	};
	ok(compare());
	let other = fixture.path("project/second/fifo");
	fs::remove_file(&other).unwrap();
	fs::write(&other, "").unwrap();
	let shown = text(&compare().stdout);
	assert!(
		shown.contains("the kind of file differs") && shown.contains("FIFO"),
		"{shown}"
	);
}
