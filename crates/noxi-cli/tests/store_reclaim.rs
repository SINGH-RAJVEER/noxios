//! `noxi store why-alive` and `noxi store reclaim` against what collections
//! of the same store by noxi and the pinned CppNix 2.35.2 really do.
mod common;

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::{Fixture, fails, ok};
use serde_json::Value;

fn reference(program: &str) -> PathBuf {
	std::env::var_os("NOXI_REFERENCE_BIN")
		.map(PathBuf::from)
		.expect("set NOXI_REFERENCE_BIN to the pinned CppNix 2.35.2")
		.join(program)
}

/// The sizes of all files of the store, each inode once.
fn store_bytes(directory: &Path) -> u64 {
	let mut seen = HashSet::new();
	let mut bytes = 0;
	let mut pending = vec![directory.to_owned()];
	while let Some(path) = pending.pop() {
		for entry in fs::read_dir(&path).unwrap() {
			let entry = entry.unwrap();
			let metadata = entry.path().symlink_metadata().unwrap();
			if metadata.is_dir() {
				pending.push(entry.path());
			} else if seen.insert(metadata.ino()) {
				bytes += metadata.size();
			}
		}
	}
	bytes
}

/// A process that is killed with the test.
struct Process(Child);

impl Drop for Process {
	fn drop(&mut self) {
		let _ = self.0.kill();
		let _ = self.0.wait();
	}
}

/// What `command` prints, unless it runs for longer than a minute.
#[track_caller]
fn in_time(command: &mut Command) -> Output {
	let mut child = command
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.unwrap();
	let start = Instant::now();
	while child.try_wait().unwrap().is_none() {
		if start.elapsed() > Duration::from_secs(60) {
			let _ = child.kill();
			let output = child.wait_with_output().unwrap();
			panic!(
				"still running after a minute:\n{}",
				common::text(&output.stdout)
			);
		}
		std::thread::sleep(Duration::from_millis(20));
	}
	child.wait_with_output().unwrap()
}

/// Run `daemon` on the fixture's store, and name the store it serves.
fn serve(fixture: &Fixture, mut daemon: Command) -> (Process, String) {
	let socket = fixture.path("socket");
	let process = Process(
		daemon
			.env("NIX_DAEMON_SOCKET_PATH", &socket)
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.spawn()
			.unwrap(),
	);
	for _ in 0..200 {
		if UnixStream::connect(&socket).is_ok() {
			break;
		}
		std::thread::sleep(Duration::from_millis(50));
	}
	(process, remote(fixture, &socket))
}

fn remote(fixture: &Fixture, socket: &Path) -> String {
	format!(
		"unix://{}?root={}",
		socket.display(),
		fixture.path("root").display()
	)
}

struct Store {
	fixture: Fixture,
	profile: PathBuf,
	library: String,
	old: String,
	new: String,
	tool: String,
}

impl Store {
	/// A library shared by both generations of a profile and by a project's
	/// `result`, and a tool only a second link keeps. The programs hold one
	/// identical file, which optimising the store hard-links.
	fn new() -> Self {
		let fixture = Fixture::new();
		let state = fixture.path("root/nix/var/nix");
		fs::create_dir_all(state.join("gcroots")).unwrap();
		symlink(&fixture.busybox, state.join("gcroots/busybox")).unwrap();
		let profile = state.join("profiles/test");
		// The paths are of this test alone, as others that run now would find
		// its processes, which are looked for on the whole host.
		let own = format!("own = \"{}\";", fixture.path("").display());
		let library = fixture.derivation("library", "head -c 200000 /dev/zero > $out", &own);
		let program = |name: &str, size: u32| {
			fixture.derivation(
				name,
				&format!(
					"mkdir $out; echo {name} $library > $out/refs; yes {name} | head -c {size} > $out/own; yes same | head -c 70000 > $out/same"
				),
				&format!("library = {library};"),
			)
		};
		let to_profile = ["--no-link", "--profile", profile.to_str().unwrap()];
		let old = fixture.build(&program("old", 30000), &to_profile);
		let new = fixture.build(&program("new", 40000), &to_profile);
		let link = fixture.path("project/result");
		fixture.build(
			&program("new", 40000),
			&["--out-link", link.to_str().unwrap()],
		);
		let tool = fixture.build(
			&fixture.derivation("tool", "yes tool | head -c 50000 > $out", &own),
			&["--out-link", fixture.path("project/tool").to_str().unwrap()],
		);
		let library = fixture.build(&library, &[]);
		Self {
			fixture,
			profile,
			library,
			old,
			new,
			tool,
		}
	}

	fn json(&self, args: &[&str]) -> Value {
		serde_json::from_str(&ok(self.fixture.noxi(args))).unwrap()
	}

	fn bytes(&self) -> u64 {
		store_bytes(&self.fixture.path("root/nix/store"))
	}
}

fn strings(value: &Value) -> BTreeSet<String> {
	value
		.as_array()
		.unwrap()
		.iter()
		.map(|item| item.as_str().unwrap().to_owned())
		.collect()
}

#[test]
fn a_preview_agrees_with_the_collections_that_follow() {
	for optimise in [false, true] {
		let store = Store::new();
		if optimise {
			ok(store.fixture.noxi(&["store", "optimise"]));
		}
		let profile = store.profile.to_str().unwrap();

		// The old generation, collected by noxi itself.
		let preview = store.json(&["store", "reclaim", profile, "--json"]);
		let exclusive = &preview["exclusive"];
		let paths = strings(&exclusive["storePaths"]);
		assert!(paths.contains(&store.old));
		assert!(!paths.contains(&store.library) && !paths.contains(&store.new));
		assert_eq!(preview["rollback"][0]["lost"][0]["generation"], 1);
		assert_eq!(preview["rollback"][0]["remaining"], serde_json::json!([2]));
		// The identical file stays for the new program once it is linked.
		assert_eq!(exclusive["retainedBytes"], if optimise { 70000 } else { 0 });
		let shared = preview["shared"]["with"].as_array().unwrap();
		assert!(shared.iter().any(|with| {
			with["owner"]
				.as_str()
				.unwrap()
				.contains("project/result (indirect root)")
		}));
		let before = store.bytes();
		let deleted = store.json(&["store", "reclaim", profile, "--delete", "--json"]);
		assert_eq!(strings(&deleted["deleted"]["paths"]), paths);
		assert_eq!(
			deleted["deleted"]["collectorReportedBytes"],
			exclusive["collectorReportedBytes"]
		);
		assert_eq!(before - store.bytes(), exclusive["freedBytes"]);
		assert!(!store.fixture.real(&store.old).exists());
		assert!(!store.profile.with_file_name("test-1-link").is_symlink());

		// The tool, collected by the reference with all other garbage.
		let garbage = store.fixture.path("garbage");
		fs::write(&garbage, vec![b'g'; 12345]).unwrap();
		ok(store
			.fixture
			.noxi(&["store", "add", garbage.to_str().unwrap()]));
		let preview = store.json(&["store", "reclaim", "./tool", "--json"]);
		assert!(strings(&preview["exclusive"]["storePaths"]).contains(&store.tool));
		fs::remove_file(store.fixture.path("project/tool")).unwrap();
		let gc = |args: &[&str]| {
			ok(store
				.fixture
				.command(&reference("nix-store"))
				.arg("--gc")
				.args(args)
				.output()
				.unwrap())
		};
		let full = &preview["fullCollection"];
		assert_eq!(gc(&["--print-dead"]).lines().count() as u64, full["paths"]);
		let before = store.bytes();
		let summary = gc(&[]);
		let reported = noxi_store_size(full["collectorReportedBytes"].as_u64().unwrap());
		assert_eq!(
			summary.lines().last().unwrap(),
			format!("{} store paths deleted, {reported} freed", full["paths"])
		);
		assert_eq!(before - store.bytes(), full["freedBytes"]);
	}
}

/// A size below a mebibyte as Nix prints it.
fn noxi_store_size(bytes: u64) -> String {
	assert!(bytes < 1 << 20);
	format!("{:.1} KiB", bytes as f64 / 1024.0)
}

#[test]
fn a_path_names_every_kind_of_root_that_keeps_it() {
	let store = Store::new();
	let process = Process(
		Command::new("sleep")
			.arg("600")
			.env("KEEPS", &store.old)
			.stdout(Stdio::null())
			.spawn()
			.unwrap(),
	);
	let pid = process.0.id();
	let alive = store.json(&["store", "why-alive", &store.library, "--json"]);
	let roots = alive["paths"][0]["roots"].as_array().unwrap();
	let kinds: BTreeSet<&str> = roots
		.iter()
		.map(|root| root["kind"].as_str().unwrap())
		.collect();
	assert_eq!(kinds, BTreeSet::from(["generation", "indirect", "process"]));
	for root in roots {
		assert_eq!(
			root["chain"],
			serde_json::json!([{"edge": "reference", "path": store.library}])
		);
	}
	let text = ok(store.fixture.noxi(&["store", "why-alive", &store.library]));
	assert!(
		text.contains(&format!("process {pid} (sleep), through its environment")),
		"{text}"
	);
	assert!(text.contains(&format!("refers to {}", store.library)));

	// The process keeps the old generation's path, so giving the generation
	// up frees nothing, and the process itself cannot be given up.
	let preview = store.json(&[
		"store",
		"reclaim",
		store.profile.to_str().unwrap(),
		"--json",
	]);
	assert_eq!(preview["exclusive"]["freedBytes"], 0);
	let error = fails(
		store
			.fixture
			.noxi(&["store", "reclaim", &store.old, "--delete"]),
	);
	assert!(
		error.contains(&format!("cannot give up process {pid} (sleep)")),
		"{error}"
	);
	assert!(store.profile.with_file_name("test-1-link").is_symlink());
	drop(process);

	// Once nothing keeps a path, it says so.
	fs::remove_file(store.fixture.path("project/tool")).unwrap();
	let text = ok(store.fixture.noxi(&["store", "why-alive", &store.tool]));
	assert!(text.contains("is not kept by any root"), "{text}");
}

#[test]
fn deleting_refuses_what_is_not_a_spare_root() {
	let store = Store::new();
	let current = store.profile.with_file_name("test-2-link");
	let refuse = |args: &[&str], message: &str| {
		let mut line = vec!["store", "reclaim"];
		line.extend(args);
		let error = fails(store.fixture.noxi(&line));
		assert!(error.contains(message), "{error}");
	};
	refuse(
		&[current.to_str().unwrap(), "--delete", "--include-current"],
		"switch the profile to another generation first",
	);
	fs::write(store.fixture.path("project/plain"), "").unwrap();
	refuse(&["plain"], "is not a garbage collector root of this store");
	refuse(&["missing"], "cannot read");
	refuse(&["--delete"], "needs a root");
	assert!(current.is_symlink());
	assert!(store.fixture.real(&store.new).exists());

	// The overview counts what only one owner keeps, and garbage apart.
	let overview = store.json(&["store", "reclaim", "--json"]);
	let owner = |name: &str| {
		overview["owners"]
			.as_array()
			.unwrap()
			.iter()
			.find(|owner| owner["owner"].as_str().unwrap().contains(name))
			.unwrap_or_else(|| panic!("{name} in {overview}"))
	};
	assert_eq!(owner("project/result")["exclusive"]["freedBytes"], 0);
	assert!(
		owner("project/tool")["exclusive"]["freedBytes"]
			.as_u64()
			.unwrap()
			>= 50000
	);
	assert!(
		overview["groups"][0]["group"]
			.as_str()
			.unwrap()
			.starts_with("roots in ")
	);
}

#[test]
fn a_daemon_and_the_keep_settings_give_the_same_graph() {
	let store = Store::new();
	let settings = format!(
		"{}\ntrusted-users = *\nkeep-outputs = true",
		"experimental-features = nix-command\nbuild-users-group ="
	);
	let socket = store.fixture.path("socket");
	let noxi = |remote: Option<String>, args: &[&str]| {
		let mut command = store.fixture.command(Path::new(env!("CARGO_BIN_EXE_noxi")));
		command
			.env("NIX_CONFIG", &settings)
			.env("NIX_DAEMON_SOCKET_PATH", &socket)
			.args(args);
		if let Some(remote) = remote {
			command.env("NIX_REMOTE", remote);
		}
		command
	};
	let _daemon = Process(
		noxi(None, &["daemon"])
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
		store.fixture.path("root").display()
	);
	// Only the derivation of the old program is rooted, and `keep-outputs`
	// keeps what it built.
	let info: Value = serde_json::from_str(&ok(noxi(
		None,
		&["path-info", "--json", "--json-format", "1", &store.old],
	)
	.output()
	.unwrap()))
	.unwrap();
	let deriver = info[&store.old]["deriver"].as_str().unwrap().to_owned();
	fs::remove_file(store.profile.with_file_name("test-1-link")).unwrap();
	symlink(
		&deriver,
		store.fixture.path("root/nix/var/nix/gcroots/derivation"),
	)
	.unwrap();
	let mut previews = Vec::new();
	for remote in [None, Some(remote)] {
		let ask = |args: &[&str]| -> Value {
			serde_json::from_str(&ok(noxi(remote.clone(), args).output().unwrap())).unwrap()
		};
		let alive = ask(&["store", "why-alive", &store.old, "--json"]);
		assert_eq!(alive["paths"][0]["roots"][0]["kind"], "direct", "{alive}");
		assert_eq!(
			alive["paths"][0]["roots"][0]["chain"],
			serde_json::json!([{"edge": "output", "path": store.old}])
		);
		let mut preview = ask(&["store", "reclaim", &store.old, "--json"]);
		// A daemon does not say what it could not inspect.
		preview["uninspectedProcesses"] = Value::Null;
		// Nor does it say what it keeps.
		assert_eq!(
			preview["keepSettings"]["collectorMayDiffer"],
			remote.is_some()
		);
		preview["keepSettings"] = Value::Null;
		// Other processes of the host come and go between the two, and some use
		// the shell that every fixture shares.
		preview["shared"]["with"]
			.as_array_mut()
			.unwrap()
			.retain(|user| !user["owner"].as_str().unwrap().starts_with("process "));
		previews.push(preview);
	}
	assert_eq!(previews[0], previews[1]);
	assert!(strings(&previews[0]["exclusive"]["storePaths"]).contains(&store.old));
}

#[test]
fn a_preview_lists_the_garbage_that_goes_with_a_path() {
	for keep in ["false", "true"] {
		let store = Store::new();
		let keep = ["--option", "keep-outputs", keep];
		// Dead already, but it refers to what goes, so it goes first.
		let user = store.fixture.build(
			&store.fixture.derivation(
				"user",
				"mkdir $out; echo $tool > $out/refs; yes same | head -c 70000 > $out/same",
				&format!("tool = builtins.storePath {};", store.tool),
			),
			&[],
		);
		let run = |more: &[&str]| {
			let mut args = vec!["store", "reclaim", "./tool", "--json"];
			args.extend(more);
			args.extend(keep);
			store.json(&args)
		};
		let preview = run(&[]);
		let deletes = strings(&preview["deletes"]["storePaths"]);
		assert!(deletes.contains(&store.tool) && deletes.contains(&user));
		assert!(!strings(&preview["exclusive"]["storePaths"]).contains(&user));
		let before = store.bytes();
		let deleted = run(&["--delete"]);
		assert_eq!(strings(&deleted["deleted"]["paths"]), deletes);
		assert_eq!(before - store.bytes(), preview["deletes"]["freedBytes"]);
		assert!(store.fixture.real(&store.new).exists());
	}
}

#[test]
fn the_current_generation_of_any_profile_is_refused() {
	let store = Store::new();
	let real = store.fixture.path("real");
	let profiles = real.join(".local/state/nix/profiles");
	fs::create_dir_all(&profiles).unwrap();
	let profile = profiles.join("profile");
	ok(store.fixture.noxi(&[
		"build",
		"--no-link",
		"--profile",
		profile.to_str().unwrap(),
		&store.tool,
	]));
	let link = store.fixture.path("linked");
	symlink(&real, &link).unwrap();
	let current = profiles.join("profile-1-link");
	for home in [link, store.fixture.path("home")] {
		let output = store
			.fixture
			.command(Path::new(env!("CARGO_BIN_EXE_noxi")))
			.env("HOME", home)
			.args([
				"store",
				"reclaim",
				"--delete",
				"--include-current",
				"--include-system",
			])
			.arg(&current)
			.output()
			.unwrap();
		let error = fails(output);
		assert!(error.contains("switch the profile"), "{error}");
		assert!(current.is_symlink() && profile.is_symlink());
	}
}

#[test]
fn roots_that_are_files_or_pinned_are_named_as_what_they_are() {
	let store = Store::new();
	let gcroots = store.fixture.path("root/nix/var/nix/gcroots");
	let name = Path::new(&store.tool).file_name().unwrap();
	fs::remove_file(store.fixture.path("project/tool")).unwrap();
	let file = gcroots.join(name);
	fs::write(&file, "").unwrap();
	let reclaim = |target: &Path, more: &[&str]| {
		let mut args = vec!["store", "reclaim", "--delete", target.to_str().unwrap()];
		args.extend(more);
		store.fixture.noxi(&args)
	};
	let error = fails(reclaim(&file, &[]));
	assert!(error.contains("--include-system"), "{error}");
	assert!(file.exists());
	ok(reclaim(&file, &["--include-system"]));
	assert!(!file.exists() && !store.fixture.real(&store.tool).exists());

	// A registered link that a pin names as well.
	let result = store.fixture.path("project/result");
	let pin = gcroots.join("pin");
	symlink(&result, &pin).unwrap();
	let error = fails(reclaim(&result, &[]));
	assert!(error.contains(pin.to_str().unwrap()), "{error}");
	assert!(result.is_symlink() && pin.is_symlink());
}

#[test]
fn a_system_link_that_the_state_directory_names_is_not_removed() {
	let store = Store::new();
	// How NixOS keeps its systems: `gcroots/booted-system -> /run/booted-system`.
	let run = store.fixture.path("run");
	fs::create_dir(&run).unwrap();
	let system = run.join("booted-system");
	symlink(&store.tool, &system).unwrap();
	let named = store.fixture.path("root/nix/var/nix/gcroots/booted-system");
	symlink(&system, &named).unwrap();
	let alive = store.json(&["store", "why-alive", &store.tool, "--json"]);
	let roots = alive["paths"][0]["roots"].as_array().unwrap();
	let root = roots
		.iter()
		.find(|root| root["through"] == system.to_str().unwrap())
		.unwrap_or_else(|| panic!("{alive}"));
	assert_eq!(root["kind"], "direct", "{alive}");
	assert_eq!(root["source"], named.to_str().unwrap(), "{alive}");

	let reclaim = |args: &[&str]| {
		let mut line = vec!["store", "reclaim", "--delete"];
		line.extend(args);
		store.fixture.noxi(&line)
	};
	let error = fails(reclaim(&[run.to_str().unwrap()]));
	assert!(error.contains("--include-system"), "{error}");
	// The project's own link could go, but nothing goes while another cannot.
	let error = fails(reclaim(&[&store.tool]));
	assert!(error.contains("--include-system"), "{error}");
	assert!(system.is_symlink() && named.is_symlink());
	assert!(store.fixture.path("project/tool").is_symlink());
	assert!(store.fixture.real(&store.tool).exists());

	ok(reclaim(&[&store.tool, "--include-system"]));
	assert!(!named.is_symlink() && !store.fixture.path("project/tool").is_symlink());
	assert!(!store.fixture.real(&store.tool).exists());
	assert!(
		system.is_symlink(),
		"the system link itself is never removed"
	);
}

#[test]
fn a_generation_that_a_link_pins_is_kept_until_the_pin_is_asked_for() {
	let store = Store::new();
	let profile = store.profile.to_str().unwrap();
	let generation = |number: u32| store.profile.with_file_name(format!("test-{number}-link"));
	let pin = store.fixture.path("root/nix/var/nix/gcroots/keep");
	symlink(generation(1), &pin).unwrap();
	// Nothing else is old, so there is nothing to give up.
	let error = fails(
		store
			.fixture
			.noxi(&["store", "reclaim", profile, "--delete"]),
	);
	assert!(error.contains("pins"), "{error}");

	ok(store
		.fixture
		.noxi(&["build", "--no-link", "--profile", profile, &store.tool]));
	let alive = store.json(&["store", "why-alive", &store.old, "--json"]);
	let kinds: BTreeSet<&str> = alive["paths"][0]["roots"]
		.as_array()
		.unwrap()
		.iter()
		.map(|root| root["kind"].as_str().unwrap())
		.collect();
	assert_eq!(kinds, BTreeSet::from(["direct", "generation"]), "{alive}");
	let deleted = store.json(&["store", "reclaim", profile, "--delete", "--json"]);
	assert_eq!(deleted["pinnedGenerations"][0]["generation"], 1);
	assert!(!generation(2).is_symlink() && generation(1).is_symlink());
	assert!(store.fixture.real(&store.old).exists());

	// Naming it is not enough either. The preview is of giving up the pin as
	// well, and says that this takes more than `--delete`.
	let one = generation(1);
	let one = one.to_str().unwrap();
	let preview = store.json(&["store", "reclaim", one, "--json"]);
	assert_eq!(preview["roots"].as_array().unwrap().len(), 2, "{preview}");
	let refused = preview["deleteRefused"].as_str().unwrap();
	assert!(refused.contains("--include-system"), "{refused}");
	let error = fails(store.fixture.noxi(&["store", "reclaim", one, "--delete"]));
	assert!(error.contains(refused), "{error}");
	assert!(generation(1).is_symlink() && pin.is_symlink());

	let before = store.bytes();
	ok(store
		.fixture
		.noxi(&["store", "reclaim", profile, "--delete", "--include-system"]));
	assert!(!generation(1).is_symlink() && !pin.is_symlink());
	assert_eq!(before - store.bytes(), preview["exclusive"]["freedBytes"]);
	assert!(!store.fixture.real(&store.old).exists());
	assert!(store.fixture.real(&store.tool).exists());
}

#[test]
fn every_link_that_names_a_system_link_keeps_its_path() {
	let store = Store::new();
	fs::remove_file(store.fixture.path("project/tool")).unwrap();
	let run = store.fixture.path("run");
	fs::create_dir(&run).unwrap();
	let system = run.join("system");
	symlink(&store.tool, &system).unwrap();
	let gcroots = store.fixture.path("root/nix/var/nix/gcroots");
	symlink(&system, gcroots.join("first")).unwrap();
	symlink(&system, gcroots.join("second")).unwrap();
	symlink("../../../../../run/system", gcroots.join("third")).unwrap();
	let listed = ok(store
		.fixture
		.command(&reference("nix-store"))
		.args(["--gc", "--print-roots"])
		.output()
		.unwrap());
	let line = format!("{system:?} -> {}", store.tool);
	assert!(listed.lines().any(|listed| listed == line), "{listed}");

	let alive = store.json(&["store", "why-alive", &store.tool, "--json"]);
	let roots: BTreeSet<(String, String)> = alive["paths"][0]["roots"]
		.as_array()
		.unwrap()
		.iter()
		.map(|root| {
			let text = |name: &str| root[name].as_str().unwrap().to_owned();
			(text("source"), text("through"))
		})
		.collect();
	let through = system.to_str().unwrap();
	assert_eq!(
		roots,
		["first", "second", "third"]
			.map(|name| {
				let link = gcroots.join(name);
				(link.to_str().unwrap().to_owned(), through.to_owned())
			})
			.into()
	);

	// Giving up one of them frees nothing.
	let first = gcroots.join("first");
	let first = first.to_str().unwrap();
	let preview = store.json(&["store", "reclaim", first, "--json"]);
	assert_eq!(preview["exclusive"]["freedBytes"], 0, "{preview}");
	assert!(preview["deleteRefused"].is_string(), "{preview}");
	let before = store.bytes();
	ok(store
		.fixture
		.noxi(&["store", "reclaim", first, "--delete", "--include-system"]));
	assert_eq!(store.bytes(), before);
	let error = fails(
		store
			.fixture
			.noxi(&["store", "reclaim", through, "--delete"]),
	);
	assert!(error.contains("--include-system"), "{error}");
	let preview = store.json(&["store", "reclaim", through, "--json"]);
	ok(store
		.fixture
		.noxi(&["store", "reclaim", through, "--delete", "--include-system"]));
	assert_eq!(before - store.bytes(), preview["exclusive"]["freedBytes"]);
	assert!(before > store.bytes());
	assert!(!gcroots.join("second").is_symlink() && !gcroots.join("third").is_symlink());
	assert!(system.is_symlink());
}

#[test]
fn several_generations_go_at_once() {
	let fixture = Fixture::new();
	symlink(
		&fixture.busybox,
		fixture.path("root/nix/var/nix/gcroots/busybox"),
	)
	.unwrap();
	let expression = |name: &str| fixture.derivation(name, "echo $name > $out", "");
	let build = |profile: &str, name: &str| {
		fixture.build(
			&expression(name),
			&["--no-link", "--profile", &format!("./{profile}")],
		)
	};
	let mut paths = Vec::new();
	for profile in ["p", "q"] {
		for number in 1..=5 {
			paths.push((
				format!("{profile}-{number}-link"),
				build(profile, &format!("{profile}{number}")),
			));
		}
	}
	let noxi = |args: &[&str]| {
		let mut command = fixture.command(Path::new(env!("CARGO_BIN_EXE_noxi")));
		command.args(args);
		command
	};
	let gone = |link: &str| {
		let path = &paths.iter().find(|(name, _)| name == link).unwrap().1;
		assert!(!fixture.path("project").join(link).is_symlink(), "{link}");
		assert!(!fixture.real(path).exists(), "{link}");
	};
	// Two commands on the same profiles, named in another order, and a build
	// that adds a generation to one meanwhile.
	let expression = expression("p6");
	let commands = [
		&[
			"store", "reclaim", "--delete", "p-1-link", "q-1-link", "p-2-link",
		][..],
		&[
			"store",
			"reclaim",
			"--delete",
			"q-2-link",
			"q-3-link",
			"../project/p-3-link",
		],
		&[
			"build",
			"--impure",
			"--no-link",
			"--profile",
			"./p",
			"--expr",
			&expression,
		],
	];
	std::thread::scope(|scope| {
		let running = commands.map(|args| {
			let mut command = noxi(args);
			scope.spawn(move || in_time(&mut command))
		});
		for command in running {
			ok(command.join().unwrap());
		}
	});
	for link in [
		"p-1-link", "p-2-link", "p-3-link", "q-1-link", "q-2-link", "q-3-link",
	] {
		gone(link);
	}
	// The rest of a whole profile: two generations of one, one of the other.
	ok(in_time(&mut noxi(&[
		"store", "reclaim", "--delete", "p", "q",
	])));
	for link in ["p-4-link", "p-5-link", "q-4-link"] {
		gone(link);
	}
	for link in ["p-6-link", "q-5-link"] {
		assert!(fixture.path("project").join(link).is_symlink(), "{link}");
	}
	assert!(!fixture.path("project/p.lock").exists());

	// Two commands that want the same links: whichever is late says that they
	// are gone, and gives no advice that would not help.
	for round in 0..8 {
		for link in ["a", "b"] {
			let own = fixture.derivation(&format!("{link}{round}"), "echo > $out", "");
			fixture.build(&own, &["--out-link", link]);
		}
		std::thread::scope(|scope| {
			let running = [["a", "b"], ["b", "a"]].map(|links| {
				let mut command = noxi(&["store", "reclaim", "--delete"]);
				command.args(links);
				scope.spawn(move || in_time(&mut command))
			});
			let mut done = 0;
			for command in running {
				let output = command.join().unwrap();
				let shown = String::from_utf8_lossy(&output.stderr).into_owned();
				done += usize::from(output.status.success());
				assert!(!shown.contains("--include-system"), "{shown}");
				let named = ["/a", "/b"]
					.iter()
					.any(|link| shown.contains(&format!("project{link}")));
				assert!(output.status.success() || named, "{shown}");
			}
			assert!(done > 0);
		});
		for link in ["a", "b"] {
			assert!(!fixture.path("project").join(link).is_symlink(), "{link}");
		}
	}
}

/// A store with one rooted output, `result`, and its derivation, which nothing
/// but `extra` keeps.
fn rooted_output(name: &str) -> (Fixture, String, String) {
	let fixture = Fixture::new();
	// Otherwise a collection takes the shell of the builders along, unless some
	// process on this host happens to run it.
	symlink(
		&fixture.busybox,
		fixture.path("root/nix/var/nix/gcroots/busybox"),
	)
	.unwrap();
	let own = format!("own = \"{}\";", fixture.path("").display());
	let output = fixture.build(
		&fixture.derivation(name, "echo output > $out", &own),
		&["--out-link", "./result"],
	);
	let info: Value = serde_json::from_str(&ok(fixture.noxi(&[
		"path-info",
		"--json",
		"--json-format",
		"1",
		&output,
	])))
	.unwrap();
	let deriver = info[&output]["deriver"].as_str().unwrap().to_owned();
	(fixture, output, deriver)
}

#[test]
fn deleting_through_a_daemon_follows_the_settings_of_the_daemon() {
	for program in [
		PathBuf::from(env!("CARGO_BIN_EXE_noxi")),
		reference("nix-daemon"),
	] {
		let (fixture, output, deriver) = rooted_output("kept");
		symlink(
			&deriver,
			fixture.path("root/nix/var/nix/gcroots/derivation"),
		)
		.unwrap();
		let mut daemon = fixture.command(&program);
		if program.ends_with("noxi") {
			daemon.arg("daemon");
		}
		daemon.env(
			"NIX_CONFIG",
			"experimental-features = nix-command\nbuild-users-group =\nkeep-outputs = true",
		);
		let (_daemon, remote) = serve(&fixture, daemon);
		// The client has another setting, and says that the daemon decides.
		let mut command = fixture.command(Path::new(env!("CARGO_BIN_EXE_noxi")));
		let shown = ok(command
			.args(["store", "reclaim", "./result", "--delete", "--store"])
			.arg(&remote)
			.output()
			.unwrap());
		assert!(!fixture.path("project/result").is_symlink(), "{shown}");
		assert!(fixture.real(&output).exists(), "{shown}");
		assert!(
			shown.contains("which something keeps that this did not count"),
			"{shown}"
		);
		assert!(shown.contains(&output), "{shown}");
		// What the collector itself says of it.
		let dead = ok(fixture
			.command(&reference("nix-store"))
			.args(["--gc", "--print-dead", "--option", "keep-outputs", "true"])
			.output()
			.unwrap());
		assert!(!dead.contains(&output), "{dead}");
	}
}

#[test]
fn a_root_that_comes_while_the_collector_starts_counts_with_what_it_keeps() {
	for daemon in [false, true] {
		let (fixture, output, deriver) = rooted_output("raced");
		let fifo = fixture.path("fifo");
		ok(Command::new("mkfifo").arg(&fifo).output().unwrap());
		let noxi = || {
			let mut command = fixture.command(Path::new(env!("CARGO_BIN_EXE_noxi")));
			command.env("_NIX_TEST_GC_SYNC_1", &fifo);
			command
		};
		let mut reclaim = noxi();
		reclaim.args(["store", "reclaim", "./result", "--delete", "--json"]);
		let _daemon = daemon.then(|| {
			let mut command = noxi();
			command.arg("daemon");
			let (process, remote) = serve(&fixture, command);
			reclaim.args(["--store", &remote]);
			process
		});
		let deleted = std::thread::scope(|scope| {
			let running = scope.spawn(|| in_time(&mut reclaim));
			// The collector holds its lock and waits for a writer. A daemon is
			// asked for what is dead first.
			if daemon {
				drop(fs::OpenOptions::new().write(true).open(&fifo).unwrap());
				std::thread::sleep(Duration::from_millis(200));
			}
			let mut writer = fs::OpenOptions::new().write(true).open(&fifo).unwrap();
			assert!(!fixture.path("project/result").is_symlink());
			symlink(&output, fixture.path("root/nix/var/nix/gcroots/late")).unwrap();
			writer.write_all(b"go").unwrap();
			drop(writer);
			ok(running.join().unwrap())
		});
		assert!(fixture.real(&output).exists(), "{deleted}");
		// `keep-derivations` is on unless it is turned off.
		assert!(fixture.real(&deriver).exists(), "{deleted}");
		let deleted: Value = serde_json::from_str(&deleted).unwrap();
		assert_eq!(
			strings(&deleted["deleted"]["left"]),
			BTreeSet::from([output, deriver])
		);
	}
}

#[test]
fn a_daemon_that_cannot_delete_given_paths_loses_no_root() {
	let (fixture, output, _) = rooted_output("old");
	let mut daemon = fixture.command(Path::new(env!("CARGO_BIN_EXE_noxi")));
	daemon.arg("daemon");
	let (_daemon, _) = serve(&fixture, daemon);
	// Between the two, the feature gets a name that neither knows.
	let proxy = fixture.path("proxy");
	let listener = UnixListener::bind(&proxy).unwrap();
	let socket = fixture.path("socket");
	std::thread::spawn(move || {
		for client in listener.incoming() {
			let client = client.unwrap();
			let server = UnixStream::connect(&socket).unwrap();
			for (mut from, mut to) in [
				(client.try_clone().unwrap(), server.try_clone().unwrap()),
				(server, client),
			] {
				std::thread::spawn(move || {
					let feature = b"delete-dead-specific-referrers";
					let mut buffer = [0; 1 << 16];
					while let Ok(count @ 1..) = from.read(&mut buffer) {
						let data = &mut buffer[..count];
						if let Some(at) =
							data.windows(feature.len()).position(|part| part == feature)
						{
							data[at] = b'x';
						}
						if to.write_all(data).is_err() {
							break;
						}
					}
					let _ = to.shutdown(std::net::Shutdown::Both);
				});
			}
		}
	});
	let remote = remote(&fixture, &proxy);
	let reclaim = |more: &[&str]| {
		fixture
			.command(Path::new(env!("CARGO_BIN_EXE_noxi")))
			.args(["store", "reclaim", "./result", "--store", &remote])
			.args(more)
			.output()
			.unwrap()
	};
	let preview: Value = serde_json::from_str(&ok(reclaim(&["--json"]))).unwrap();
	let refused = "the daemon does not take a list of paths to delete";
	assert!(
		preview["deleteRefused"].as_str().unwrap().contains(refused),
		"{preview}"
	);
	let error = fails(reclaim(&["--delete"]));
	assert!(error.contains(refused), "{error}");
	assert!(fixture.path("project/result").is_symlink());
	assert!(fixture.real(&output).exists());
}

#[test]
fn content_addressed_outputs_keep_what_they_keep_with_the_reference() {
	let fixture = Fixture::new();
	symlink(
		&fixture.busybox,
		fixture.path("root/nix/var/nix/gcroots/busybox"),
	)
	.unwrap();
	let addressed =
		"__contentAddressed = true; outputHashMode = \"recursive\"; outputHashAlgo = \"sha256\";";
	let inner = fixture.derivation("inner", "echo inner > $out", addressed);
	let outer = fixture.derivation(
		"outer",
		"cat $inner > $out",
		&format!("inner = {inner}; {addressed}"),
	);
	let command = |program: &Path, features: &str, more: &str| {
		let mut command = fixture.command(program);
		command.env(
			"NIX_CONFIG",
			format!(
				"experimental-features = nix-command {features}\nbuild-users-group =\nsubstituters =\n{more}"
			),
		);
		command
	};
	let noxi = Path::new(env!("CARGO_BIN_EXE_noxi"));
	ok(command(noxi, "ca-derivations", "")
		.args([
			"build",
			"--impure",
			"--out-link",
			"./result",
			"--expr",
			&outer,
		])
		.output()
		.unwrap());
	let paths = |store: &Path| -> BTreeSet<String> {
		fs::read_dir(store.join("nix/store"))
			.unwrap()
			.map(|entry| entry.unwrap().file_name().into_string().unwrap())
			.filter(|name| !name.starts_with('.') && !name.ends_with(".lock"))
			.map(|name| format!("/nix/store/{name}"))
			.collect()
	};
	let info: Value = serde_json::from_str(&ok(command(noxi, "ca-derivations", "")
		.args(["path-info", "--json", "--json-format", "1", "./result"])
		.output()
		.unwrap()))
	.unwrap();
	let (output, info) = info.as_object().unwrap().iter().next().unwrap();
	let deriver = info["deriver"].as_str().unwrap();

	// Two copies list their paths in the same order, on which some of it depends.
	let root = fixture.path("root");
	let link = fixture.path("project/result");
	let mut kept = BTreeSet::new();
	let mut number = 0;
	for (rooted, features, keep_outputs, keep_derivations) in [
		(output.as_str(), "ca-derivations", false, true),
		(output.as_str(), "ca-derivations", false, false),
		(output.as_str(), "", false, false),
		(output.as_str(), "", false, true),
		(deriver, "ca-derivations", true, true),
		(deriver, "ca-derivations", true, false),
		(deriver, "ca-derivations", false, true),
		(deriver, "", true, true),
	] {
		fs::remove_file(&link).unwrap();
		symlink(rooted, &link).unwrap();
		let more = format!("keep-outputs = {keep_outputs}\nkeep-derivations = {keep_derivations}");
		let case = format!("{rooted}, {features:?}, {more}");
		let mut collect = |program: &Path, arguments: &[&str]| {
			number += 1;
			let copy = fixture.path(&format!("copy{number}"));
			ok(Command::new("cp")
				.arg("-a")
				.args([&root, &copy])
				.output()
				.unwrap());
			ok(command(program, features, &more)
				.env("NIX_REMOTE", format!("local?root={}", copy.display()))
				.args(arguments)
				.output()
				.unwrap());
			paths(&copy)
		};
		let left = collect(&reference("nix-store"), &["--gc"]);
		assert_eq!(collect(noxi, &["store", "gc"]), left, "{case}");
		let preview: Value = serde_json::from_str(&ok(command(noxi, features, &more)
			.args(["store", "reclaim", "./result", "--json"])
			.output()
			.unwrap()))
		.unwrap();
		let dead = (paths(&root).len() - left.len()) as u64;
		let certain = preview["garbageNow"]["paths"].as_u64().unwrap();
		if features.is_empty() && keep_derivations {
			// The order decides, so the preview counts only what goes in any.
			assert!(certain <= dead, "{case}: {left:?}");
		} else {
			assert_eq!(certain, dead, "{case}: {left:?}");
		}
		kept.insert(left.len());
	}
	assert!(kept.len() > 1, "the settings make no difference: {kept:?}");

	// Derivations whose files are gone, as a damaged store has. The reference
	// goes on without what they lead to.
	let names = |store: &Path, suffix: &str| -> Vec<PathBuf> {
		fs::read_dir(store.join("nix/store"))
			.unwrap()
			.map(|entry| entry.unwrap().path())
			.filter(|path| path.to_str().unwrap().ends_with(suffix))
			.collect()
	};
	let garbage = fixture.derivation("garbage", "echo garbage > $out", "");
	ok(command(noxi, "ca-derivations", "")
		.args(["build", "--impure", "--no-link", "--expr", &garbage])
		.output()
		.unwrap());
	// Beside what is no store path, and a file that is no directory of a build.
	let store = root.join("nix/store");
	let writable = Command::new("chmod").arg("u+w").arg(&store).status();
	assert!(writable.unwrap().success());
	for name in ["junk", "tmp-12-3", ".tmp-link-1"] {
		fs::write(store.join(name), "x").unwrap();
	}
	fs::create_dir(store.join("tmp-12-4")).unwrap();
	for rooted in [output.as_str(), deriver] {
		fs::remove_file(&link).unwrap();
		symlink(rooted, &link).unwrap();
		for (features, missing) in [
			("ca-derivations", "-outer.drv"),
			("ca-derivations", "-inner.drv"),
			("ca-derivations", ".drv"),
			("", "-outer.drv"),
		] {
			for keep_outputs in [false, true] {
				let more = format!("keep-outputs = {keep_outputs}");
				for limit in [None, Some("1")] {
					let [theirs, ours] = [true, false].map(|theirs| {
						number += 1;
						let copy = fixture.path(&format!("copy{number}"));
						ok(Command::new("cp")
							.arg("-a")
							.args([&root, &copy])
							.output()
							.unwrap());
						for path in names(&copy, missing) {
							fs::remove_file(path).unwrap();
						}
						let program = if theirs {
							reference("nix-store")
						} else {
							noxi.into()
						};
						let mut run = command(&program, features, &more);
						run.env("NIX_REMOTE", format!("local?root={}", copy.display()));
						if theirs {
							run.arg("--gc");
							run.args(limit.map(|bytes| ["--max-freed", bytes]).iter().flatten());
						} else {
							run.args(["store", "gc"]);
							run.args(limit.map(|bytes| ["--max", bytes]).iter().flatten());
						}
						let output = run.output().unwrap();
						(
							output.status.code(),
							names(&copy, "")
								.into_iter()
								.filter_map(|path| Some(path.file_name()?.to_str()?.to_owned()))
								.collect::<BTreeSet<_>>(),
						)
					});
					assert_eq!(
						ours, theirs,
						"{rooted} {features:?} {missing} {more} {limit:?}"
					);
					// A file is left, whatever its name says.
					assert!(ours.1.contains("tmp-12-3"), "{ours:?}");
				}
			}
		}
	}
	for name in ["junk", "tmp-12-3", ".tmp-link-1"] {
		fs::remove_file(store.join(name)).unwrap();
	}
	fs::remove_dir(store.join("tmp-12-4")).unwrap();

	// Nor does giving up the output delete what its derivation keeps.
	fs::remove_file(&link).unwrap();
	symlink(output, &link).unwrap();
	symlink(deriver, fixture.path("root/nix/var/nix/gcroots/derivation")).unwrap();
	let shown = ok(command(noxi, "ca-derivations", "keep-outputs = true")
		.args(["store", "reclaim", "./result", "--delete"])
		.output()
		.unwrap());
	assert!(!link.is_symlink(), "{shown}");
	assert!(fixture.real(output).exists(), "{shown}");
	let why = |features: &str, more: &str, path: &str| -> Value {
		let shown = ok(command(noxi, features, more)
			.args(["store", "why-alive", path, "--json"])
			.output()
			.unwrap());
		serde_json::from_str::<Value>(&shown).unwrap()["paths"][0].clone()
	};
	let kept = why("ca-derivations", "keep-outputs = true", output);
	assert_eq!(kept["alive"], true, "{kept}");
	assert_eq!(kept["dependsOnOrder"], true, "{kept}");

	// The other way round without the feature: a full collection that meets
	// the output first keeps the derivation, and one that does not deletes it.
	let derivation = fixture.path("root/nix/var/nix/gcroots/derivation");
	fs::remove_file(&derivation).unwrap();
	symlink(output, &derivation).unwrap();
	// The collection before forgot the link.
	let link_deriver = |name: &str| {
		symlink(deriver, &link).unwrap();
		let auto = fixture.path("root/nix/var/nix/gcroots/auto").join(name);
		symlink(&link, auto).unwrap();
	};
	link_deriver("local");
	let shown = ok(command(noxi, "", "keep-derivations = true")
		.args(["store", "reclaim", "./result", "--delete"])
		.output()
		.unwrap());
	assert!(!link.is_symlink(), "{shown}");
	assert!(fixture.real(deriver).exists(), "{shown}");
	assert!(shown.contains("by the order in which it reads"), "{shown}");
	let kept = why("", "keep-derivations = true", deriver);
	assert_eq!(kept["dependsOnOrder"], true, "{kept}");
	let kept = why("ca-derivations", "keep-derivations = true", deriver);
	assert_eq!(kept["dependsOnOrder"], false, "{kept}");
	// The collector itself spares it too, for a client that does not know.
	link_deriver("daemon");
	let mut daemon = command(noxi, "", "keep-derivations = true");
	daemon.arg("daemon");
	let (_daemon, remote) = serve(&fixture, daemon);
	let shown = ok(command(noxi, "", "keep-derivations = false")
		.args([
			"store", "reclaim", "./result", "--delete", "--store", &remote,
		])
		.output()
		.unwrap());
	assert!(!link.is_symlink(), "{shown}");
	assert!(fixture.real(deriver).exists(), "{shown}");
	assert!(
		shown.contains("which something keeps that this did not count"),
		"{shown}"
	);
}
