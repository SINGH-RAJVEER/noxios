//! `noxi store why-alive` and `noxi store reclaim` against what collections
//! of the same store by noxi and the pinned CppNix 2.35.2 really do.
mod common;

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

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
