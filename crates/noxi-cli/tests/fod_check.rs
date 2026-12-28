//! `noxi fod check` on sources that move, change and disappear.
mod common;

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use common::{Fixture, ok, text};
use serde_json::Value;

/// The hash of `path` as `nix hash` prints it, with `mode` `file` or `path`.
fn hash(fixture: &Fixture, mode: &str, path: &str) -> String {
	ok(fixture.noxi(&["hash", mode, &fixture.path(path).to_string_lossy()]))
}

/// Write a project whose package fetches `url` with `hash`.
fn write(fixture: &Fixture, url: &str, hash: &str, more: &str) {
	fs::write(
		fixture.path("project/default.nix"),
		format!(
			"{{\n\tsource = derivation {{\n\t\tname = \"source\";\n\t\tsystem = \"builtin\";\n\t\tbuilder = \"builtin:fetchurl\";\n\t\turl = \"{url}\";\n\t\toutputHash = \"{hash}\";\n\t\t{more}\n\t}};\n}}\n"
		),
	)
	.unwrap();
}

/// A daemon that is killed with the test.
struct Daemon(Child);

impl Drop for Daemon {
	fn drop(&mut self) {
		let _ = self.0.kill();
		let _ = self.0.wait();
	}
}

const FLAT: &str = "outputHashMode = \"flat\";";
const RECURSIVE: &str = "outputHashMode = \"recursive\";";

fn check(fixture: &Fixture, more: &[&str]) -> (Option<i32>, Value) {
	let mut args = vec!["fod", "check", "--json", "--file", ".", "source"];
	args.extend(more);
	let output = fixture.noxi(&args);
	let json: Value = serde_json::from_slice(&output.stdout)
		.unwrap_or_else(|_| panic!("{}", text(&output.stderr)));
	assert_eq!(json["fixedOutputs"].as_array().unwrap().len(), 1, "{json}");
	(output.status.code(), json["fixedOutputs"][0].clone())
}

#[test]
fn a_moved_source_with_an_old_hash_is_reused_until_verified() {
	let fixture = Fixture::new();
	let server = fixture.serve();
	let (one, two) = (format!("{server}/one"), format!("{server}/two"));
	fs::write(fixture.path("one"), "version one\n").unwrap();
	fs::write(fixture.path("two"), "version two\n").unwrap();
	let old = hash(&fixture, "file", "one");
	let new = hash(&fixture, "file", "two");
	write(&fixture, &one, &old, FLAT);
	assert_eq!(check(&fixture, &[]).1["origin"], "absent");
	let build = [
		"build",
		"--no-link",
		"--print-out-paths",
		"--file",
		".",
		"source",
	];
	let output = ok(fixture.noxi(&build));
	assert_eq!(
		check(&fixture, &[]).1["origin"],
		"fetched-by-this-derivation"
	);
	let (code, report) = check(&fixture, &["--verify"]);
	assert_eq!(
		(code, &report["verification"]["result"]),
		(Some(0), &"matches".into())
	);
	assert_eq!(report["verification"]["fetchedFrom"], one.as_str());

	write(&fixture, &two, &old, FLAT);
	// This is the trap: the build succeeds with the old contents.
	assert_eq!(ok(fixture.noxi(&build)), output);
	let (code, report) = check(&fixture, &[]);
	assert_eq!(code, Some(0));
	assert_eq!(report["origin"], "source-changed", "{report}");
	assert_eq!(report["reusesOldContent"], true);
	assert_eq!(report["changes"][0]["attribute"], "url");
	assert!(
		report["changes"][0]["then"]
			.as_str()
			.unwrap()
			.ends_with("/one")
	);
	assert!(
		report["changes"][0]["now"]
			.as_str()
			.unwrap()
			.ends_with("/two")
	);

	let (code, report) = check(&fixture, &["--verify"]);
	assert_eq!(code, Some(102), "{report}");
	let found = &report["verification"];
	assert_eq!(found["result"], "mismatch");
	assert_eq!(found["specified"], old.as_str());
	assert_eq!(found["got"], new.as_str());
	assert_eq!(found["modeEstablished"], false);
	assert_eq!(
		found["locations"],
		serde_json::json!([{
			"file": fixture.path("project/default.nix"),
			"line": 7, "column": 17, "old": old, "new": new,
		}])
	);
	// The check leaves the store's contents alone.
	assert_eq!(fs::read(fixture.real(&output)).unwrap(), b"version one\n");
	let shown = text(
		&fixture
			.noxi(&["fod", "check", "--verify", "--file", ".", "source"])
			.stdout,
	);
	assert!(shown.contains("the old content is reused"), "{shown}");
	assert!(shown.contains("default.nix:7:17"), "{shown}");

	fs::remove_file(fixture.path("two")).unwrap();
	let (code, report) = check(&fixture, &["--verify"]);
	assert_eq!(code, Some(1), "a source that is gone is not a wrong hash");
	assert_eq!(report["verification"]["result"], "failed");
	// The recorded derivation is what says where the contents came from.
	write(&fixture, &one, &old, FLAT);
	let drv = check(&fixture, &[]).1["drvPath"]
		.as_str()
		.unwrap()
		.to_owned();
	ok(fixture.noxi(&["store", "delete", "--ignore-liveness", &drv]));
	write(&fixture, &two, &old, FLAT);
	let (_, report) = check(&fixture, &[]);
	assert_eq!(report["origin"], "unknown", "{report}");
	assert_eq!(report["reusesOldContent"], Value::Null);
	assert!(
		report["reason"]
			.as_str()
			.unwrap()
			.contains("not in the store any more")
	);
}

#[test]
fn a_hash_of_the_other_fetch_mode_is_recognized() {
	let fixture = Fixture::new();
	let url = format!("{}/source.tar.gz", fixture.serve());
	fs::create_dir_all(fixture.path("tree/top")).unwrap();
	fs::write(fixture.path("tree/top/file"), "contents\n").unwrap();
	assert!(
		Command::new("tar")
			.args(["-czf"])
			.arg(fixture.path("source.tar.gz"))
			.arg("-C")
			.arg(fixture.path("tree"))
			.arg("top")
			.status()
			.unwrap()
			.success()
	);
	let flat = hash(&fixture, "file", "source.tar.gz");
	let unpacked = hash(&fixture, "path", "tree/top");
	let as_tree = hash(&fixture, "path", "source.tar.gz");

	for (specified, mode, got, says) in [
		(
			&unpacked,
			FLAT,
			&flat,
			"of the unpacked contents (recursive)",
		),
		(
			&flat,
			RECURSIVE,
			&as_tree,
			"of the file as downloaded (flat)",
		),
		(&as_tree, FLAT, &flat, "a file tree of one file"),
	] {
		write(&fixture, &url, specified, mode);
		let (code, report) = check(&fixture, &["--verify"]);
		let found = &report["verification"];
		assert_eq!(code, Some(102), "{report}");
		assert_eq!(found["got"], got.as_str());
		assert_eq!(found["modeEstablished"], true, "{report}");
		assert!(found["mode"].as_str().unwrap().contains(says), "{report}");
	}

	// The replacement is spelled the way the expression spells its hash.
	let spelled = |hash: &str| {
		ok(fixture.noxi(&[
			"hash",
			"convert",
			"--hash-algo",
			"sha256",
			"--to",
			"nix32",
			hash,
		]))
	};
	write(
		&fixture,
		&url,
		&spelled(&unpacked),
		&format!("{FLAT} outputHashAlgo = \"sha256\";"),
	);
	let (_, report) = check(&fixture, &["--verify"]);
	let location = &report["verification"]["locations"][0];
	assert_eq!(location["old"], spelled(&unpacked));
	assert_eq!(location["new"], spelled(&flat));
}

#[test]
fn inputs_are_checked_through_the_package_that_uses_them() {
	let fixture = Fixture::new();
	let one = format!("{}/one", fixture.serve());
	fs::write(fixture.path("one"), "one\n").unwrap();
	let hash = hash(&fixture, "file", "one");
	write(&fixture, &one, &hash, FLAT);
	let middle = fixture.derivation(
		"middle",
		"echo $source > $out",
		"source = (import ./default.nix).source;",
	);
	let top = fixture.derivation("top", "echo $middle > $out", &format!("middle = {middle};"));
	let run = |expression: &str, more: &[&str]| {
		let mut args = vec!["fod", "check", "--json", "--impure", "--expr", expression];
		args.extend(more);
		let report: Value = serde_json::from_str(&ok(fixture.noxi(&args))).unwrap();
		report["fixedOutputs"].as_array().unwrap().len()
	};
	assert_eq!(run(&middle, &[]), 1);
	assert_eq!(run(&top, &[]), 0);
	assert_eq!(run(&top, &["--recursive"]), 1);
}

#[test]
fn a_source_that_only_the_script_names_is_not_called_the_same() {
	let fixture = Fixture::new();
	fs::write(fixture.path("made"), "made\n").unwrap();
	let hash = hash(&fixture, "file", "made");
	let made = |script: &str| {
		fixture.derivation(
			"made",
			script,
			&format!("outputHashMode = \"flat\"; outputHash = \"{hash}\";"),
		)
	};
	fixture.build(&made("echo made > $out"), &[]);
	let args = ["fod", "check", "--json", "--impure", "--expr"];
	let output = fixture
		.command(std::path::Path::new(env!("CARGO_BIN_EXE_noxi")))
		.args(args)
		.arg(made("echo other > $out"))
		.output()
		.unwrap();
	let report: Value = serde_json::from_str(&ok(output)).unwrap();
	let report = &report["fixedOutputs"][0];
	assert_eq!(report["origin"], "unknown", "{report}");
	assert!(
		report["reason"]
			.as_str()
			.unwrap()
			.contains("another derivation")
	);
}

#[test]
fn a_substituter_does_not_stand_in_for_a_source_that_is_gone() {
	let fixture = Fixture::new();
	let url = format!("{}/one", fixture.serve());
	fs::write(fixture.path("one"), "one\n").unwrap();
	let hash = hash(&fixture, "file", "one");
	write(&fixture, &url, &hash, FLAT);
	let output = ok(fixture.noxi(&[
		"build",
		"--no-link",
		"--print-out-paths",
		"--file",
		".",
		"source",
	]));
	let cache = format!("file://{}", fixture.path("cache").display());
	ok(fixture.noxi(&["copy", "--to", &cache, &output]));
	ok(fixture.noxi(&["store", "delete", &output]));
	fs::remove_file(fixture.path("one")).unwrap();
	let substituting = [
		"--option",
		"substituters",
		&cache,
		"--option",
		"require-sigs",
		"false",
	];
	let shown = text(
		&fixture
			.noxi(
				&[
					&["fod", "check", "--file", ".", "source"][..],
					&substituting,
				]
				.concat(),
			)
			.stdout,
	);
	assert!(shown.contains("or a substituter provides it"), "{shown}");
	let (code, report) = check(&fixture, &[&["--verify"][..], &substituting].concat());
	assert_eq!(code, Some(1), "{report}");
	assert_eq!(report["verification"]["result"], "failed", "{report}");
	assert_eq!(report["verification"]["substitution"], false, "{report}");
	assert!(
		!fixture.real(&output).exists(),
		"the check took the output from the cache"
	);
}

#[test]
fn a_hashed_mirror_does_not_stand_in_for_a_source_that_is_gone() {
	let fixture = Fixture::new();
	let server = fixture.serve();
	let url = format!("{server}/one");
	fs::write(fixture.path("one"), "one\n").unwrap();
	let hash = hash(&fixture, "file", "one");
	write(&fixture, &url, &hash, FLAT);
	let hex = ok(fixture.noxi(&["hash", "convert", "--to", "base16", &hash]));
	let hex = hex.rsplit(':').next().unwrap();
	fs::create_dir_all(fixture.path("mirror/sha256")).unwrap();
	fs::copy(fixture.path("one"), fixture.path("mirror/sha256").join(hex)).unwrap();
	let mirror = format!("{server}/mirror");
	let mirrored = ["--option", "hashed-mirrors", &mirror];
	let verify = || check(&fixture, &[&["--verify"][..], &mirrored].concat());
	let (code, report) = verify();
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(report["verification"]["result"], "matches", "{report}");
	assert_eq!(report["verification"]["fetchedFrom"], url.as_str());

	fs::remove_file(fixture.path("one")).unwrap();
	// A build is content with the mirror. The check of the source is not.
	let build = ["build", "--rebuild", "--no-link", "--file", ".", "source"];
	ok(fixture.noxi(&[&build[..], &mirrored].concat()));
	let (code, report) = verify();
	assert_eq!(code, Some(1), "{report}");
	assert_eq!(report["verification"]["result"], "failed", "{report}");
}

#[test]
fn a_fetcher_with_mirrors_of_its_own_says_what_it_used() {
	let fixture = Fixture::new();
	// Its log is found through a daemon as well.
	let socket = fixture.path("socket");
	let noxi = |remote: Option<&str>| {
		let mut command = fixture.command(Path::new(env!("CARGO_BIN_EXE_noxi")));
		command.env("NIX_DAEMON_SOCKET_PATH", &socket).env(
			"NIX_CONFIG",
			"experimental-features = nix-command\nbuild-users-group =\nsubstituters =\nsandbox-paths =\ntrusted-users = *",
		);
		if let Some(remote) = remote {
			command.env("NIX_REMOTE", remote);
		}
		command
	};
	let _daemon = Daemon(
		noxi(None)
			.arg("daemon")
			.stderr(Stdio::null())
			.spawn()
			.unwrap(),
	);
	for _ in 0..200 {
		if socket.exists() {
			break;
		}
		std::thread::sleep(std::time::Duration::from_millis(50));
	}
	let remote = format!(
		"unix://{}?root={}",
		socket.display(),
		fixture.path("root").display()
	);
	let server = fixture.serve();
	let (url, mirror) = (format!("{server}/one"), format!("{server}/copy"));
	fs::write(fixture.path("copy"), "one\n").unwrap();
	let hash = hash(&fixture, "file", "copy");
	let fetcher = |announce: &str| {
		let source = fixture.derivation(
			"source",
			&format!(
				"for from in $url $copy; do {announce}; wget -q -O $out $from && exit; done; exit 1"
			),
			&format!("url = \"{url}\"; copy = \"{mirror}\"; outputHash = \"{hash}\"; {FLAT}"),
		);
		fs::write(
			fixture.path("project/default.nix"),
			format!("{{ source = {source}; }}"),
		)
		.unwrap();
	};
	for (announce, there, status, result, from, evidence) in [
		// The log names the address, and it is asked for itself too.
		(
			"echo trying $from",
			true,
			0,
			"matches",
			Some(&url),
			Some("download"),
		),
		(
			"echo trying $from",
			false,
			1,
			"mirror",
			Some(&mirror),
			Some("build-log"),
		),
		// It falls back without a word.
		("echo trying $url", false, 2, "unproven", None, None),
		// It keeps to itself what it used, so the source is asked directly.
		("true", true, 0, "matches", Some(&url), Some("download")),
		("true", false, 2, "unproven", None, None),
	] {
		fetcher(announce);
		if there {
			fs::copy(fixture.path("copy"), fixture.path("one")).unwrap();
		} else {
			let _ = fs::remove_file(fixture.path("one"));
		}
		let (code, report) = check(&fixture, &["--verify"]);
		let found = &report["verification"];
		assert_eq!(code, Some(status), "{report}");
		assert_eq!(found["result"], result, "{report}");
		assert_eq!(found["fetchedFrom"].as_str(), from.map(String::as_str));
		assert_eq!(found["evidence"].as_str(), evidence, "{report}");
		let line = [
			"fod", "check", "--json", "--verify", "--file", ".", "source",
		];
		let output = noxi(Some(&remote)).args(line).output().unwrap();
		assert_eq!(
			output.status.code(),
			Some(status),
			"{}",
			text(&output.stderr)
		);
		let through: Value = serde_json::from_slice(&output.stdout).unwrap();
		assert_eq!(&through["fixedOutputs"][0]["verification"], found);
	}

	// The log of an earlier build says nothing about this one.
	fetcher("echo trying $from");
	fs::copy(fixture.path("copy"), fixture.path("one")).unwrap();
	let quiet = ["--verify", "--option", "keep-build-log", "false"];
	assert_eq!(check(&fixture, &quiet).0, Some(0));
	fs::remove_file(fixture.path("one")).unwrap();
	let (code, report) = check(&fixture, &quiet);
	assert_eq!(code, Some(1), "{report}");
	assert_eq!(report["verification"]["result"], "mirror", "{report}");
}

/// A fetcher whose shell runs `script`, for contents with the hash `hash`.
fn write_fetcher(fixture: &Fixture, script: &str, hash: &str, more: &str) {
	let source = fixture.derivation(
		"source",
		script,
		&format!("outputHash = \"{hash}\"; {FLAT} {more}"),
	);
	fs::write(
		fixture.path("project/default.nix"),
		format!("{{ source = {source}; }}"),
	)
	.unwrap();
}

#[test]
fn what_the_fetcher_says_is_told_from_what_was_seen() {
	let fixture = Fixture::new();
	let server = fixture.serve();
	fs::write(fixture.path("one"), "one\n").unwrap();
	let one = hash(&fixture, "file", "one");
	let shown = |more: &[&str]| {
		let mut args = vec!["fod", "check", "--verify", "--file", ".", "source"];
		args.extend(more);
		text(&fixture.noxi(&args).stdout)
	};

	// Nothing shows that the host is a mirror of what the name stands for,
	// until the fetcher's list does.
	let script = format!("echo trying {server}/one; wget -q -O $out {server}/one");
	let mirrored = "url = \"mirror://gnu/one\";";
	write_fetcher(&fixture, &script, &one, mirrored);
	let (code, report) = check(&fixture, &["--verify"]);
	let found = &report["verification"];
	assert_eq!(code, Some(2), "{report}");
	assert_eq!(found["result"], "unproven", "{report}");
	let reason = found["reason"].as_str().unwrap();
	assert!(reason.contains(&format!("{server}/one")), "{reason}");
	write_fetcher(
		&fixture,
		&script,
		&one,
		&format!(
			"{mirrored} mirrorsListFile = builtins.toFile \"mirrors\" \"declare -a _mirror_gnu=({server}/ )\";"
		),
	);
	let (code, report) = check(&fixture, &["--verify"]);
	let found = &report["verification"];
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(found["result"], "matches", "{report}");
	assert_eq!(found["fetchedFrom"], format!("{server}/one"));
	assert_eq!(found["evidence"], "download");

	// An output that is not the file as downloaded is not compared with it.
	let tree = fixture.derivation(
		"source",
		"echo trying $url; wget -q -O $out $url",
		&format!(
			"url = \"{server}/one\"; outputHash = \"{}\"; {RECURSIVE}",
			hash(&fixture, "path", "one")
		),
	);
	fs::write(
		fixture.path("project/default.nix"),
		format!("{{ source = {tree}; }}"),
	)
	.unwrap();
	let (code, report) = check(&fixture, &["--verify"]);
	let found = &report["verification"];
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(found["result"], "reported", "{report}");
	assert_eq!(found["evidence"], "build-log");
	assert!(
		shown(&[]).contains("the hash is right, and the fetcher says it came from"),
		"{}",
		shown(&[])
	);

	// Each address is asked, and one that is gone is named.
	write_fetcher(
		&fixture,
		"for url in $urls; do wget -q -O $out $url && exit; done; exit 1",
		&one,
		&format!("urls = [ \"{server}/gone\" \"{server}/one\" ];"),
	);
	let (code, report) = check(&fixture, &["--verify"]);
	assert_eq!(code, Some(0), "{report}");
	let addresses = report["verification"]["addresses"].as_array().unwrap();
	assert_eq!(addresses.len(), 2, "{report}");
	assert_eq!(addresses[0]["url"], format!("{server}/gone"));
	assert_ne!(addresses[0]["state"], addresses[1]["state"], "{report}");
	assert!(shown(&[]).contains("/gone"), "{}", shown(&[]));

	// The fetcher changes what it downloads: the source has the given hash,
	// and the output has another.
	write_fetcher(
		&fixture,
		"wget -q -O $out $url; echo more >> $out",
		&one,
		&format!("url = \"{server}/one\";"),
	);
	let (code, report) = check(&fixture, &["--verify"]);
	let found = &report["verification"];
	assert_eq!(code, Some(102), "{report}");
	assert_eq!(found["result"], "mismatch");
	fs::write(fixture.path("changed"), "one\nmore\n").unwrap();
	assert_eq!(found["got"], hash(&fixture, "file", "changed"));
	let said = shown(&[]);
	assert!(
		said.contains("no, the output of the build has another hash")
			&& said.contains("which of these is not known")
			&& !said.contains("it belongs in fetchurl")
			&& !said.contains("  with  "),
		"{said}"
	);
}

#[test]
fn a_server_that_never_answers_does_not_stop_the_check() {
	let fixture = Fixture::new();
	let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	let url = format!("http://{}/one", silent.local_addr().unwrap());
	fs::write(fixture.path("one"), "one\n").unwrap();
	let one = hash(&fixture, "file", "one");
	write_fetcher(
		&fixture,
		"echo one > $out",
		&one,
		&format!("url = \"{url}\";"),
	);
	let start = std::time::Instant::now();
	let limit = ["--verify", "--option", "stalled-download-timeout", "2"];
	let (code, report) = check(&fixture, &limit);
	assert!(start.elapsed().as_secs() < 60);
	assert_eq!(code, Some(2), "{report}");
	assert_eq!(report["verification"]["result"], "unproven", "{report}");
	let addresses = report["verification"]["addresses"].as_array().unwrap();
	assert_eq!(addresses[0]["url"], url, "{report}");
}

#[test]
fn a_right_hash_is_not_to_be_replaced_by_that_of_a_wrong_file() {
	let fixture = Fixture::new();
	let server = fixture.serve();
	fs::create_dir_all(fixture.path("mirror/top")).unwrap();
	fs::create_dir(fixture.path("top")).unwrap();
	for (place, contents) in [("", "right\n"), ("mirror/", "wrong\n")] {
		fs::write(fixture.path(&format!("{place}one")), contents).unwrap();
		fs::write(fixture.path(&format!("{place}top/file")), contents).unwrap();
		assert!(
			Command::new("tar")
				.arg("-czf")
				.arg(fixture.path(&format!("{place}one.tar.gz")))
				.arg("-C")
				.arg(fixture.path(place))
				.arg("top")
				.status()
				.unwrap()
				.success()
		);
	}
	let unpack = "tar -xzf file && mv top $out";
	for (name, mode, hash, make) in [
		("one", FLAT, hash(&fixture, "file", "one"), "mv file $out"),
		(
			"one",
			RECURSIVE,
			hash(&fixture, "path", "one"),
			"mv file $out",
		),
		(
			"one.tar.gz",
			RECURSIVE,
			hash(&fixture, "path", "top"),
			unpack,
		),
	] {
		for announce in [false, true] {
			let mirror = format!("{server}/mirror/{name}");
			let source = fixture.derivation(
				"source",
				&format!(
					"{}; wget -q -O file {mirror}; {make}",
					if announce {
						format!("echo trying {mirror}")
					} else {
						"true".into()
					}
				),
				&format!("url = \"{server}/{name}\"; outputHash = \"{hash}\"; {mode}"),
			);
			fs::write(
				fixture.path("project/default.nix"),
				format!("{{ source = {source}; }}"),
			)
			.unwrap();
			let (code, report) = check(&fixture, &["--verify"]);
			let found = &report["verification"];
			assert_eq!(code, Some(102), "{report}");
			assert_eq!(found["result"], "mismatch", "{report}");
			assert_eq!(found["specified"], hash.as_str());
			assert_eq!(found["modeEstablished"], false, "{report}");
			assert_eq!(found["replace"], false, "{report}");
			let locations = found["locations"].as_array().unwrap();
			assert!(!locations.is_empty(), "{report}");
			assert!(locations.iter().all(|at| at["new"].is_null()), "{report}");
			assert_eq!(found["addresses"][0]["state"], "verified", "{report}");
			let doubt = found["doubt"].as_str().unwrap();
			if announce {
				assert!(doubt.contains(&mirror), "{doubt}");
				assert_eq!(found["fetchedFrom"], mirror, "{report}");
			} else {
				assert!(doubt.contains("or had something else"), "{doubt}");
				assert!(found["fetchedFrom"].is_null(), "{report}");
			}
			let shown = text(
				&fixture
					.noxi(&["fod", "check", "--verify", "--file", ".", "source"])
					.stdout,
			);
			assert!(
				shown.contains("no replacement is given") && !shown.contains("  replace  "),
				"{shown}"
			);
		}
	}
}

/// The hash that nothing has, which stands for an unknown one.
const PLACEHOLDER: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

#[test]
fn addresses_that_disagree_leave_the_hash_alone() {
	let fixture = Fixture::new();
	let server = fixture.serve();
	for (place, contents) in [
		("good", "right\n"),
		("bad", "wrong\n"),
		("again", "right\n"),
	] {
		fs::create_dir_all(fixture.path(&format!("{place}/tree/top"))).unwrap();
		fs::write(fixture.path(&format!("{place}/one")), contents).unwrap();
		fs::write(fixture.path(&format!("{place}/tree/top/file")), contents).unwrap();
		ok(Command::new("tar")
			.args(["--sort=name", "--mtime=@1", "--owner=0", "--group=0"])
			// Another archive of the same contents.
			.arg(if place == "again" { "-cf" } else { "-czf" })
			.arg(fixture.path(&format!("{place}/one.tar.gz")))
			.arg("-C")
			.arg(fixture.path(&format!("{place}/tree")))
			.arg("top")
			.output()
			.unwrap());
	}
	for (name, contents) in [("changed", "right\nmore\n"), ("another", "another\n")] {
		fs::write(fixture.path(name), contents).unwrap();
	}
	fs::create_dir_all(fixture.path("added/top")).unwrap();
	fs::write(fixture.path("added/top/file"), "right\n").unwrap();
	fs::write(fixture.path("added/more"), "more\n").unwrap();
	let flat = hash(&fixture, "file", "good/one");
	let changed = hash(&fixture, "file", "changed");
	let whole = hash(&fixture, "path", "good/tree");
	let top = hash(&fixture, "path", "good/tree/top");
	let added = hash(&fixture, "path", "added");
	let other = hash(&fixture, "file", "another");
	let mirrors = format!(
		"mirrorsListFile = builtins.toFile \"mirrors\" \"declare -a _mirror_site=({server}/bad/ {server}/good/ )\";"
	);

	// Like `fetchurl` of nixpkgs, and `fetchzip` made of it: they say what they
	// try and run `postFetch`.
	let fetch = "for url in $resolved; do echo trying $url; wget -q -O $TMPDIR/file $url && break; done; [ -s $TMPDIR/file ] || exit 1; downloadedFile=$TMPDIR/file; [ -n \"$postFetch\" ] || mv $downloadedFile $out; eval \"$postFetch\"; [ -z \"$executable\" ] || chmod +x $out";
	let executable = format!("{RECURSIVE} executable = true;");
	let unpack =
		|then: &str| format!("mkdir $TMPDIR/u; cd $TMPDIR/u; tar -xf $downloadedFile; {then}");
	let strip = unpack("mv top $out");
	let keep = unpack("mv $TMPDIR/u $out");
	let add = unpack("echo more > more; mv $TMPDIR/u $out");
	let more = "cat $downloadedFile > $out; echo more >> $out";
	struct Case<'a> {
		what: &'a str,
		urls: &'a [&'a str],
		file: &'a str,
		mode: &'a str,
		post: &'a str,
		hash: &'a str,
		/// Whether the hash that the build got is offered.
		replace: bool,
	}
	let case = |what, urls, file, mode, post, hash, replace| Case {
		what,
		urls,
		file,
		mode,
		post,
		hash,
		replace,
	};
	let tar = "one.tar.gz";
	let cases = [
		// The hash is right for the second address, however the fetcher
		// changes what it downloads.
		case("flat", &["bad", "good"], "one", FLAT, "", &flat, false),
		case(
			"changed",
			&["bad", "good"],
			"one",
			FLAT,
			more,
			&changed,
			false,
		),
		case(
			"strip",
			&["bad", "good"],
			tar,
			RECURSIVE,
			&strip,
			&top,
			false,
		),
		case(
			"keep",
			&["bad", "good"],
			tar,
			RECURSIVE,
			&keep,
			&whole,
			false,
		),
		case("add", &["bad", "good"], tar, RECURSIVE, &add, &added, false),
		// It is right for none, and still one of the two is wrong.
		case("neither", &["good", "bad"], "one", FLAT, "", &other, false),
		// The first is what the hash may have been right for.
		case("gone", &["gone", "good"], "one", FLAT, "", &other, false),
		case(
			"mode",
			&["bad", "good"],
			tar,
			RECURSIVE,
			&strip,
			&whole,
			false,
		),
		case(
			"unknown",
			&["bad", "good"],
			"one",
			FLAT,
			"",
			PLACEHOLDER,
			false,
		),
		// The only address has something else than the build got, which
		// `postFetch` may have made, and may not.
		case("made", &["good"], "one", FLAT, more, &other, false),
		case("archive", &["good"], tar, RECURSIVE, &add, &other, false),
		// Nothing speaks against these.
		case("one", &["good"], "one", FLAT, "", &other, true),
		case("both", &["good", "good"], "one", FLAT, "", &other, true),
		case("post", &["good"], "one", FLAT, more, PLACEHOLDER, true),
		case(
			"tree",
			&["good", "again"],
			tar,
			RECURSIVE,
			&keep,
			&other,
			true,
		),
		case("new", &["gone", "good"], "one", FLAT, "", PLACEHOLDER, true),
		case(
			"executable",
			&["good"],
			"one",
			&executable,
			"",
			PLACEHOLDER,
			true,
		),
	];
	for case in cases {
		for mirrored in [false, true] {
			// Behind `mirror://site/` are `bad` and `good`.
			if mirrored && case.urls != ["bad", "good"] {
				continue;
			}
			let addresses: Vec<String> = case
				.urls
				.iter()
				.map(|place| format!("{server}/{place}/{}", case.file))
				.collect();
			let resolved = addresses.join(" ");
			let named = if mirrored {
				format!("mirror://site/{}", case.file)
			} else {
				resolved.clone()
			};
			let source = fixture.derivation(
				"source",
				fetch,
				&format!(
					"urls = \"{named}\"; resolved = \"{resolved}\"; {mirrors} postFetch = ''{}''; outputHash = \"{}\"; {}",
					case.post, case.hash, case.mode
				),
			);
			fs::write(
				fixture.path("project/default.nix"),
				format!("{{ source = {source}; }}"),
			)
			.unwrap();
			let (code, report) = check(&fixture, &["--verify"]);
			let found = &report["verification"];
			let what = format!("{} {mirrored}: {report}", case.what);
			assert_eq!(code, Some(102), "{what}");
			assert_eq!(found["result"], "mismatch", "{what}");
			assert_eq!(found["replace"], case.replace, "{what}");
			assert_eq!(found["doubt"].is_null(), case.replace, "{what}");
			for location in found["locations"].as_array().unwrap() {
				assert_eq!(location["new"].is_null(), !case.replace, "{what}");
			}
			// The one that answered is named, and what each has.
			let used = addresses.iter().find(|url| !url.contains("/gone/"));
			assert_eq!(
				found["fetchedFrom"].as_str(),
				used.map(String::as_str),
				"{what}"
			);
			assert_eq!(found["evidence"], "build-log", "{what}");
			assert_eq!(
				found["addresses"].as_array().unwrap().len(),
				addresses.len(),
				"{what}"
			);
		}
	}
}

#[test]
fn an_address_that_does_not_answer_now_is_not_said_to_lack_the_file() {
	let fixture = Fixture::new();
	// It answers every request with an error that may be gone in a moment.
	let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	let url = format!("http://{}/one", busy.local_addr().unwrap());
	std::thread::spawn(move || {
		use std::io::{Read, Write};
		for stream in busy.incoming() {
			let mut stream = stream.unwrap();
			let _ = stream.read(&mut [0; 4096]);
			let _ = stream.write_all(
				b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
			);
		}
	});
	fs::write(fixture.path("one"), "one\n").unwrap();
	let one = hash(&fixture, "file", "one");
	write_fetcher(
		&fixture,
		"echo trying $url; echo one > $out",
		&one,
		&format!("url = \"{url}\";"),
	);
	let (code, report) = check(&fixture, &["--verify"]);
	let found = &report["verification"];
	assert_eq!(code, Some(2), "{report}");
	assert_eq!(found["result"], "unproven", "{report}");
	let reason = found["reason"].as_str().unwrap();
	assert!(
		reason.contains("status 503") && !reason.contains("does not have it"),
		"{reason}"
	);

	// An address of a file is written with escapes.
	fs::write(fixture.path("a b"), "one\n").unwrap();
	write_fetcher(
		&fixture,
		"echo one > $out",
		&one,
		&format!("url = \"file://{}/a%20b\";", fixture.path("").display()),
	);
	let (code, report) = check(&fixture, &["--verify"]);
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(report["verification"]["result"], "matches", "{report}");
}
