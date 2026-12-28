//! `noxi system` as a user runs it: the real executable evaluates and
//! builds real derivations for a pretend machine, and its reports are read
//! back from standard output and standard error.

mod machine;

use std::fs;

use machine::Machine;

/// The names of the phases and activities in an event stream, in order.
fn kinds(events: &[serde_json::Value]) -> Vec<String> {
	events
		.iter()
		.filter_map(|event| match event["kind"].as_str()? {
			kind @ ("phase-started" | "phase-finished") => {
				Some(format!("{kind} {}", event["phase"].as_str()?))
			}
			"activity-started" => Some(format!(
				"{} {}",
				event["activity_kind"].as_str()?,
				event["name"].as_str()?
			)),
			_ => None,
		})
		.collect()
}

#[test]
fn a_flake_that_does_not_evaluate_fails_in_the_evaluate_phase() {
	let machine = Machine::new();
	machine.flake("lib.system { packages = [ undefinedName ]; }");
	let run = machine
		.run(&["system", "build", "--flake", &machine.reference(), "--json"])
		.failure();
	let report = run.json();
	assert_eq!(report["outcome"]["phase"], "evaluate");
	assert_eq!(report["outcome"]["code"], "E0001");
	assert_eq!(report["derivation"], serde_json::Value::Null);
	assert!(
		run.err.contains("undefined variable 'undefinedName'"),
		"{}",
		run.err
	);
	assert!(run.err.contains("error[E0001]: evaluating "), "{}", run.err);

	// With events, the evaluator's report is part of the stream and of the
	// final report, and nothing else is written to standard error.
	let run = machine
		.run(&[
			"system",
			"build",
			"--flake",
			&machine.reference(),
			"--json",
			"--events",
		])
		.failure();
	let events = run.events();
	let last = events.last().unwrap();
	assert_eq!(last["kind"], "diagnostic");
	assert_eq!(last["code"], "E0001");
	assert_eq!(last["phase"], "evaluate");
	let detail = run.json()["outcome"]["detail"].as_str().unwrap().to_owned();
	assert!(
		detail.contains("undefined variable 'undefinedName'"),
		"{detail}"
	);
}

#[test]
fn a_failed_build_names_the_derivation_its_step_and_what_needs_it() {
	let machine = Machine::new();
	machine.flake(
		"lib.system { packages = [ (lib.package \"hello-1.0\" { }) (lib.broken \"crash-2.0\") ]; }",
	);
	let run = machine
		.run(&["system", "build", "--flake", &machine.reference(), "--json"])
		.failure();
	let report = run.json();
	assert_eq!(report["outcome"]["phase"], "build");
	assert_eq!(report["outcome"]["code"], "B0001");
	let failure = &report["outcome"]["failures"][0];
	assert_eq!(failure["name"], "crash-2.0");
	assert_eq!(failure["step"], "buildPhase");
	assert_eq!(
		failure["log_tail"],
		serde_json::json!(["compiling crash-2.0", "crash-2.0.c:3: error: expected ';'"])
	);
	assert_eq!(
		report["outcome"]["required_by"],
		serde_json::json!(["system-path", "nixos-system-test-1.0"])
	);
	for text in [
		"   Evaluated nixos-system-test-1.0 in ",
		"    Building crash-2.0\n",
		"      Failed crash-2.0 in buildPhase after ",
		"error[B0001]: build of `crash-2.0` failed in buildPhase after ",
		"crash-2.0.c:3: error: expected ';'",
		"required by `system-path` -> `nixos-system-test-1.0`",
	] {
		assert!(run.err.contains(text), "missing {text:?} in\n{}", run.err);
	}
	// The log the diagnostic points at exists.
	let log = report["outcome"]["log"].as_str().unwrap();
	assert!(fs::metadata(log).is_ok(), "{log}");

	// The store's own messages reach the events without terminal colours.
	let run = machine
		.run(&[
			"system",
			"build",
			"--flake",
			&machine.reference(),
			"--events",
		])
		.failure();
	assert!(
		run.events().iter().any(|event| event["kind"] == "message"),
		"{}",
		run.err
	);
	assert!(!run.err.contains('\u{1b}'), "{}", run.err);
}

/// Serves `body` to one request and then stops listening. Returns the URL.
fn serve_once(body: &'static str) -> (String, std::thread::JoinHandle<()>) {
	use std::io::{Read, Write};
	let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	let url = format!("http://{}/x/default.nix", listener.local_addr().unwrap());
	let server = std::thread::spawn(move || {
		let (mut stream, _) = listener.accept().unwrap();
		let mut request = [0; 4096];
		let _ = stream.read(&mut request);
		let _ = write!(
			stream,
			"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
			body.len()
		);
	});
	(url, server)
}

#[test]
fn a_source_replaced_by_its_cached_copy_is_not_blamed_for_later_failures() {
	let mut machine = Machine::new();
	// Every evaluation asks the server again.
	machine.config = "tarball-ttl = 0".to_owned();
	let (url, server) = serve_once("\"fetched\"");
	let system = |toplevel: &str| {
		machine.write(
			"etc/nixos/sys.nix",
			&format!(
				"{{ config.system.build.toplevel = let lib = import ./lib.nix; fetched = import (builtins.fetchurl \"{url}\"); in {toplevel}; }}"
			),
		)
	};
	let file = machine.path("etc/nixos/sys.nix");
	let build = |extra: &[&str]| {
		machine.finish(
			machine
				.command()
				.args(["system", "build", "--file"])
				.arg(&file)
				.args(extra),
		)
	};
	system("lib.system { extra.marker = fetched; }");
	build(&[]).success();
	server.join().unwrap();

	// The server is gone, so the cached copy is used, and that is said once.
	let run = build(&["--json", "--events"]).success();
	let events = run.events();
	assert!(
		events.iter().any(|event| event["kind"] == "message"
			&& event["severity"] == "warning"
			&& event["text"]
				.as_str()
				.is_some_and(|text| text.ends_with("; using cached version"))),
		"{}",
		run.err
	);
	assert!(
		!events
			.iter()
			.any(|event| event["kind"] == "activity-finished" && event["outcome"] == "failed"),
		"{}",
		run.err
	);

	// An error in the configuration is the configuration's.
	system("builtins.seq fetched (throw \"boom in my configuration\")");
	let report = build(&["--json", "--events"]).failure().json();
	assert_eq!(report["outcome"]["phase"], "evaluate");
	assert_eq!(report["outcome"]["code"], "E0001", "{report:#}");

	// A failed build is the build's.
	system("lib.system { extra.marker = fetched; packages = [ (lib.broken \"crash-2.0\") ]; }");
	let report = build(&["--json"]).failure().json();
	assert_eq!(report["outcome"]["code"], "B0001", "{report:#}");
	assert_eq!(report["outcome"]["failures"][0]["name"], "crash-2.0");
	assert_eq!(report["outcome"]["failures"].as_array().unwrap().len(), 1);
	let run = build(&[]).failure();
	assert!(
		run.err
			.contains("error[B0001]: build of `crash-2.0` failed in buildPhase"),
		"{}",
		run.err
	);
	// The warning has a line of its own.
	assert!(
		run.err
			.lines()
			.any(|line| line.starts_with("warning: ") && line.ends_with("; using cached version")),
		"{}",
		run.err
	);
	assert!(!run.err.contains("Failed http"), "{}", run.err);
}

#[test]
fn a_source_that_cannot_be_fetched_is_not_a_build_failure() {
	let machine = Machine::new();
	// Nothing listens on port 1.
	machine.write(
		"etc/nixos/flake.nix",
		"{ outputs = { self }: let lib = import ./lib.nix; in { nixosConfigurations.host.config.system.build.toplevel = lib.system { extra.source = builtins.fetchTarball { url = \"http://127.0.0.1:1/source.tar.gz\"; sha256 = \"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\"; }; }; }; }",
	);
	let run = machine
		.run(&[
			"system",
			"build",
			"--flake",
			&machine.reference(),
			"--json",
			"--events",
		])
		.failure();
	let report = run.json();
	assert_eq!(report["outcome"]["phase"], "evaluate");
	assert_eq!(report["outcome"]["code"], "F0001");
	assert_eq!(
		report["outcome"]["failures"][0]["artifact"],
		"http://127.0.0.1:1/source.tar.gz"
	);
	assert!(kinds(&run.events()).contains(&"fetch http://127.0.0.1:1/source.tar.gz".to_owned()));
	// The failure is held until evaluation ends, and then reported once.
	let failed = run
		.events()
		.iter()
		.filter(|event| event["kind"] == "activity-finished" && event["outcome"] == "failed")
		.count();
	assert_eq!(failed, 1, "{}", run.err);
}

#[test]
fn events_follow_a_switch_from_evaluation_to_the_failed_service() {
	let machine = Machine::new();
	machine.flake("lib.system { }");
	let running = machine.boot();
	machine.flake("lib.system { packages = [ (lib.package \"hello-1.0\" { }) ]; }");
	let candidate = machine
		.run(&["system", "build", "--flake", &machine.reference(), "--json"])
		.success()
		.json()["closure"]
		.as_str()
		.unwrap()
		.to_owned();
	assert_ne!(running, candidate);
	let program = machine.activation(
		&candidate,
		"echo 'stopping the following units: web.service' >&2\necho 'activating the configuration...' >&2\necho 'starting the following units: web.service' >&2\necho 'warning: the following units failed: web.service' >&2\nexit 4",
	);
	let run = machine
		.finish(
			machine
				.command()
				.env("NOXI_ACTIVATION_PROGRAM", &program)
				.args(["system", "switch", "--flake", &machine.reference()])
				.args(["--json", "--events", "--expect-derivation"])
				.arg("/nix/store/00000000000000000000000000000000-other.drv"),
		)
		.failure();
	let report = run.json();
	assert_eq!(report["outcome"]["code"], "E0002");
	assert_eq!(report["generation"]["after"], 1);
	assert!(!machine.path("activation.log").exists());

	// A system that is already built is checked against its source too.
	let run = machine
		.finish(
			machine
				.command()
				.env("NOXI_ACTIVATION_PROGRAM", &program)
				.args(["system", "switch", "--flake", &machine.reference()])
				.args(["--json", "--store-path", &candidate, "--expect-derivation"])
				.arg("/nix/store/00000000000000000000000000000000-other.drv"),
		)
		.failure();
	let report = run.json();
	assert_eq!(report["outcome"]["code"], "E0002", "{report:#}");
	assert_eq!(report["outcome"]["phase"], "evaluate");
	assert!(!machine.path("activation.log").exists());

	let run = machine
		.finish(
			machine
				.command()
				.env("NOXI_ACTIVATION_PROGRAM", &program)
				.args(["system", "switch", "--flake", &machine.reference()])
				.args(["--json", "--events", "--store-path", &candidate]),
		)
		.failure();
	let events = run.events();
	let steps: Vec<&str> = events
		.iter()
		.filter(|event| event["kind"] == "activity-step")
		.map(|event| event["step"].as_str().unwrap())
		.collect();
	assert_eq!(
		steps,
		[
			"bootloader",
			"stop-units",
			"activation-script",
			"start-units"
		]
	);
	let failed = events
		.iter()
		.find(|event| event["kind"] == "units" && event["action"] == "failed")
		.unwrap();
	assert_eq!(failed["units"], serde_json::json!(["web.service"]));
	let report = run.json();
	assert_eq!(report["outcome"]["phase"], "activate");
	assert_eq!(report["outcome"]["code"], "A0008");
	assert_eq!(
		report["outcome"]["units"],
		serde_json::json!(["web.service"])
	);
	assert_eq!(report["generation"]["after"], 2);
	assert_eq!(report["running"]["after"], candidate.as_str());
	assert_eq!(machine.read("activation.log"), "switch\n");
}

/// The build called `name` in the report of a preview.
fn build<'a>(report: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
	report["plan"]["explanation"]["builds"]
		.as_array()
		.unwrap()
		.iter()
		.find(|build| build["name"] == name)
		.unwrap_or_else(|| panic!("no build of {name} in {report:#}"))
}

/// A configuration with one package from the flake input `pkgs`, one of its
/// own, and `units`. The stated options are those the module system would
/// have.
fn write_configuration(machine: &Machine, units: &str, packages: &str) {
	machine.write(
		"etc/nixos/flake.nix",
		&format!(
			r#"{{
	inputs.pkgs = {{ url = "path:{}"; flake = false; }};
	outputs = {{ self, pkgs }}: let
		lib = import ./lib.nix;
		base = lib.package "base-${{import "${{pkgs}}/version.nix"}}" {{ }};
		tool = lib.package "tool-1.0" {{ inherit base; }};
		units = {units};
		packages = [ tool {packages} ];
	in {{
		nixosConfigurations.host = {{
			config.system.build.toplevel = lib.system {{ inherit units packages; }};
			options.environment.systemPackages.definitionsWithLocations = [
				{{ file = "${{self}}/packages.nix"; value = packages; }}
				{{ file = "${{self}}/empty.nix"; value = [ ]; }}
			];
			options.systemd.services.definitionsWithLocations = [
				{{ file = "${{self}}/web.nix"; value.web = {{ }}; }}
				{{ file = "${{self}}/other.nix"; value.other = {{ }}; }}
			];
		}};
	}};
}}"#,
			machine.path("pkgs").display()
		),
	);
}

#[test]
fn a_preview_joins_inputs_builds_packages_services_and_disk() {
	let machine = Machine::new();
	machine.write("pkgs/version.nix", "\"1.0\"");
	let multi_user = "\"multi-user.target\" = \"[Unit]\\nWants=web.service new.service\"";
	write_configuration(
		&machine,
		&format!(
			"{{ {multi_user}; \"web.service\" = \"[Service]\\nExecStart=/web-${{import \"${{pkgs}}/version.nix\"}} 1\"; \"old.service\" = \"[Service]\\nExecStart=/old\"; \"db.service\" = \"[Service]\\nExecStart=/db 1\\nX-RestartIfChanged=false\"; }}"
		),
		"(lib.package \"gone-3.1\" { })",
	);
	let running = machine.boot();
	let recorded = machine.list("snapshots");
	let old_lock = machine.read("etc/nixos/flake.lock");

	// The input moves on, and the configuration changes too.
	machine.write("pkgs/version.nix", "\"1.1\"");
	machine
		.run(&[
			"flake",
			"update",
			"--flake",
			machine.path("etc/nixos").to_str().unwrap(),
		])
		.success();
	let lock = machine.read("etc/nixos/flake.lock");
	assert_ne!(old_lock, lock);
	write_configuration(
		&machine,
		&format!(
			"{{ {multi_user}; \"web.service\" = \"[Service]\\nExecStart=/web-${{import \"${{pkgs}}/version.nix\"}} 2\"; \"new.service\" = \"[Service]\\nExecStart=/new\"; \"db.service\" = \"[Service]\\nExecStart=/db 2\\nX-RestartIfChanged=false\"; }}"
		),
		"(lib.package \"hello-2.0\" { })",
	);
	let systemctl = machine.systemctl(&[
		"multi-user.target",
		"web.service",
		"old.service",
		"db.service",
	]);
	let preview = |extra: &[&str]| {
		machine.finish(
			machine
				.command()
				.env("NOXI_SYSTEMCTL", &systemctl)
				.args(["system", "preview", "--flake", &machine.reference()])
				.args(extra),
		)
	};

	// Before anything is built: which builds, and why.
	let run = preview(&["--no-build", "--json", "--events"]).success();
	let report = run.json();
	assert_eq!(report["action"], "preview");
	assert_eq!(report["closure"], serde_json::Value::Null);
	assert_eq!(
		report["preview"]["changes_unknown"],
		"the system was not built"
	);
	assert_eq!(report["preview"]["inputs"]["changes"][0]["input"], "pkgs");
	assert!(
		run.events()
			.iter()
			.all(|event| event["activity_kind"] != "build")
	);
	let base = build(&report, "base-1.1");
	assert_eq!(base["origin"]["inputs"], serde_json::json!(["pkgs"]));
	assert_eq!(base["substitution"]["reason"], "no-substituter");
	let tool = build(&report, "tool-1.0");
	assert_eq!(tool["roots"], serde_json::json!([base["derivation"]]));
	// The input's version and the configuration both changed this unit.
	let web = build(&report, "unit-web.service");
	assert_eq!(web["origin"]["kind"], "both", "{:#}", web["origin"]);
	assert_eq!(web["origin"]["inputs"], serde_json::json!(["pkgs"]));
	let new = build(&report, "unit-new.service");
	assert_eq!(new["origin"]["kind"], "configuration");
	assert_eq!(web["cause"]["attributes"], serde_json::json!(["text"]));
	assert_eq!(web["option"]["name"], "systemd.services.web");
	let files = web["option"]["files"].as_array().unwrap();
	assert_eq!(files.len(), 1);
	assert!(
		files[0].as_str().unwrap().ends_with("/web.nix"),
		"{files:?}"
	);
	let hello = build(&report, "hello-2.0");
	assert_eq!(hello["cause"]["kind"], "added");
	assert_eq!(hello["option"]["name"], "environment.systemPackages");
	assert_eq!(hello["option"]["files"].as_array().unwrap().len(), 1);

	let text = preview(&["--no-build"]).success().out;
	assert!(
		text.contains("changed by flake input pkgs and by the configuration"),
		"{text}"
	);

	// In full: what the built system changes.
	let run = preview(&["--json"]).success();
	let report = run.json();
	let changes = &report["preview"]["changes"];
	let kinds: Vec<String> = changes["packages"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|package| !package["name"].as_str().unwrap().starts_with("unit-"))
		.map(|package| {
			format!(
				"{} {} {} {}",
				package["name"].as_str().unwrap(),
				package["kind"].as_str().unwrap(),
				package["old"],
				package["new"]
			)
		})
		.collect();
	assert_eq!(
		kinds,
		["gone removed [\"3.1\"] []", "hello added [] [\"2.0\"]",]
	);
	let services: Vec<String> = changes["services"]["effects"]
		.as_array()
		.unwrap()
		.iter()
		.map(|effect| {
			format!(
				"{} {}",
				effect["action"].as_str().unwrap(),
				effect["unit"].as_str().unwrap()
			)
		})
		.collect();
	assert_eq!(
		services,
		[
			"stop old.service",
			"restart web.service",
			"start new.service",
			"keep db.service"
		]
	);
	assert_eq!(changes["services"]["active_units_known"], true);
	assert!(changes["disk"]["new_in_store"].as_u64().unwrap() > 0);

	let text = preview(&[]).success().out;
	for line in [
		"Inputs, since snapshot ",
		"  restart web.service",
		"Service.ExecStart changed",
		"  - gone 3.1",
		"  + hello 2.0",
		"Disk: ",
	] {
		assert!(text.contains(line), "missing {line:?} in\n{text}");
	}

	// Nothing was applied, recorded or written.
	assert_eq!(machine.read("etc/nixos/flake.lock"), lock);
	assert_eq!(machine.list("snapshots"), recorded);
	assert_eq!(machine.list("profiles"), ["system", "system-1-link"]);
	assert_eq!(
		fs::read_link(machine.path("current-system"))
			.unwrap()
			.to_str(),
		Some(running.as_str())
	);

	// The same facts precede a switch.
	let program = machine.activation(report["closure"].as_str().unwrap(), "");
	let run = machine
		.finish(
			machine
				.command()
				.env("NOXI_SYSTEMCTL", &systemctl)
				.env("NOXI_ACTIVATION_PROGRAM", &program)
				.args(["system", "switch", "--flake", &machine.reference()])
				.arg("--json"),
		)
		.success();
	assert_eq!(run.json()["changes"]["services"], changes["services"]);
	assert!(run.err.contains("restart: web.service"), "{}", run.err);
}

#[test]
fn a_preview_says_what_each_cache_answered() {
	// A cache that offers one package without a signature.
	let publisher = Machine::new();
	let configuration = "lib.system { packages = [ (lib.package \"signed-1.0\" { }) (lib.package \"absent-1.0\" { }) ]; }";
	publisher.flake("lib.system { packages = [ (lib.package \"signed-1.0\" { }) ]; }");
	publisher.boot();
	let store = publisher.physical("/nix/store");
	let package = fs::read_dir(store)
		.unwrap()
		.map(|entry| entry.unwrap().file_name().into_string().unwrap())
		.find(|name| name.ends_with("-signed-1.0"))
		.unwrap();
	let cache = format!("file://{}", publisher.path("cache").display());
	publisher
		.finish(
			publisher
				.command()
				.env(
					"NIX_CONFIG",
					format!(
						"store = {}\nextra-experimental-features = nix-command",
						publisher.store_uri("store")
					),
				)
				.args(["copy", "--to", &cache])
				.arg(format!("/nix/store/{package}")),
		)
		.success();

	let mut machine = Machine::new();
	machine.flake(configuration);
	// Nothing listens on port 1.
	machine.config = format!(
		"substituters = {cache} http://user:secret@127.0.0.1:1\nfiletransfer-retry-attempts = 1\nrequire-sigs = true"
	);
	let run = machine
		.run(&[
			"system",
			"preview",
			"--no-build",
			"--json",
			"--flake",
			&machine.reference(),
		])
		.success();
	let report = run.json();
	let answers = |name: &str| -> Vec<String> {
		build(&report, name)["substitution"]["caches"]
			.as_array()
			.unwrap()
			.iter()
			.map(|cache| cache["answer"].as_str().unwrap().to_owned())
			.collect()
	};
	assert_eq!(answers("signed-1.0"), ["untrusted", "unreachable"]);
	assert_eq!(answers("absent-1.0"), ["absent", "unreachable"]);
	assert_eq!(
		build(&report, "system-path")["substitution"]["reason"],
		"not-allowed"
	);
	let explanation = &report["plan"]["explanation"];
	assert_eq!(
		explanation["refused"][0]["path"],
		format!("/nix/store/{package}")
	);
	assert_eq!(report["plan"]["downloads"], 0);
	assert!(
		explanation["baseline_unknown"]
			.as_str()
			.unwrap()
			.contains("does not exist")
	);
	assert!(!run.out.contains("secret"), "{}", run.out);

	// The build does what the preview said, and a trusted cache is used.
	let run = machine
		.run(&[
			"system",
			"preview",
			"--json",
			"--flake",
			&machine.reference(),
		])
		.success();
	assert!(run.err.contains("Building signed-1.0"), "{}", run.err);
	let mut trusting = Machine::new();
	trusting.flake(configuration);
	trusting.config = format!("substituters = {cache}?trusted=1");
	let run = trusting
		.run(&[
			"system",
			"preview",
			"--json",
			"--flake",
			&trusting.reference(),
		])
		.success();
	assert_eq!(run.json()["plan"]["downloads"], 1);
	assert!(!run.err.contains("Building signed-1.0"), "{}", run.err);
}

/// Run `noxi system candidate ARGS --json` and return its report.
fn candidate(machine: &Machine, args: &[&str]) -> machine::Run {
	machine.finish(
		machine
			.command()
			.env("NOXI_CANDIDATE_DIR", machine.path("candidates"))
			.args(["system", "candidate"])
			.args(args)
			.arg("--json"),
	)
}

fn git(machine: &Machine, args: &[&str]) -> String {
	let output = std::process::Command::new("git")
		.current_dir(machine.path("etc/nixos"))
		.args(["-c", "user.name=Test", "-c", "user.email=test@localhost"])
		.args(args)
		.env("GIT_CONFIG_GLOBAL", "/dev/null")
		.env("GIT_CONFIG_NOSYSTEM", "1")
		.output()
		.unwrap();
	assert!(
		output.status.success(),
		"{args:?}: {}",
		String::from_utf8_lossy(&output.stderr)
	);
	String::from_utf8(output.stdout).unwrap()
}

fn text<'a>(value: &'a serde_json::Value, key: &str) -> &'a str {
	value[key]
		.as_str()
		.unwrap_or_else(|| panic!("no {key} in {value:#}"))
}

/// A flake in a Git repository that uses what Git says about it: its
/// commit, and its tracked files.
fn repository(machine: &Machine) {
	machine.write(
		"etc/nixos/flake.nix",
		"{ outputs = { self }: let lib = import ./lib.nix; in { nixosConfigurations.host.config.system.build.toplevel = lib.system { packages = import ./packages.nix lib; extra.revision = self.rev or self.dirtyRev; extra.changed = toString self.lastModified; extra.source = \"${self}\"; }; }; }",
	);
	machine.write(
		"etc/nixos/packages.nix",
		"lib: [ (lib.package \"hello-1.0\" { }) ]\n",
	);
	machine.write("etc/nixos/.gitignore", "ignored\n");
	git(machine, &["init", "--quiet"]);
	git(machine, &["add", "--all"]);
	git(machine, &["commit", "--quiet", "--message", "first"]);
	machine.write("etc/nixos/notes.txt", "untracked\n");
	machine.write("etc/nixos/ignored", "ignored\n");
}

#[test]
fn a_candidate_replaces_the_source_only_after_it_is_built() {
	let machine = Machine::new();
	repository(&machine);
	let flake = format!("{}#host", machine.path("etc/nixos").display());
	let packages = machine.read("etc/nixos/packages.nix");
	let new = candidate(&machine, &["new", "--flake", &flake])
		.success()
		.json();
	let new = &new["candidate"];
	let (id, source) = (
		text(new, "id"),
		std::path::PathBuf::from(text(new, "source")),
	);
	assert_eq!(new["changes"], serde_json::json!([]));
	assert_eq!(
		fs::read_to_string(source.join("notes.txt")).unwrap(),
		"untracked\n"
	);
	assert!(!source.join("ignored").exists());

	// A candidate that does not build leaves the source as it was.
	fs::write(
		source.join("packages.nix"),
		"lib: [ (lib.broken \"crash-2.0\") ]\n",
	)
	.unwrap();
	let run = candidate(&machine, &["build", id]).failure();
	let report = run.json();
	assert_eq!(report["outcome"]["code"], "B0001");
	assert_eq!(
		report["report"]["outcome"]["failures"][0]["name"],
		"crash-2.0"
	);
	assert_eq!(machine.read("etc/nixos/packages.nix"), packages);
	let run = candidate(&machine, &["publish", id]).failure();
	assert_eq!(run.json()["outcome"]["code"], "R0005");

	// One that does, with a file Git has never seen, is saved.
	fs::write(
		source.join("packages.nix"),
		"lib: [ (lib.package \"hello-2.0\" { }) ] ++ import ./more/extra.nix lib\n",
	)
	.unwrap();
	fs::create_dir(source.join("more")).unwrap();
	fs::write(
		source.join("more/extra.nix"),
		"lib: [ (lib.package \"jq-1.8\" { }) ]\n",
	)
	.unwrap();
	let built = candidate(&machine, &["build", id]).success().json();
	assert_eq!(built["candidate"]["built"], true);
	assert!(
		built["summary"]
			.as_array()
			.unwrap()
			.iter()
			.any(|line| { line.as_str().unwrap().starts_with("Work: ") }),
		"{built:#}"
	);
	assert_eq!(machine.read("etc/nixos/packages.nix"), packages);
	let run = candidate(&machine, &["publish", id]).success();
	let published = run.json();
	assert_eq!(published["candidate"]["published"], true);
	assert!(run.err.contains("Published"), "{}", run.err);
	assert!(machine.read("etc/nixos/packages.nix").contains("hello-2.0"));
	assert!(machine.read("etc/nixos/more/extra.nix").contains("jq-1.8"));
	assert_eq!(machine.read("etc/nixos/notes.txt"), "untracked\n");
	assert_eq!(
		git(&machine, &["status", "--porcelain"]),
		" A more/extra.nix\n M packages.nix\n?? notes.txt\n"
	);

	// The saved source is what was built, and is activated as such.
	let closure = text(&published["candidate"], "closure");
	let program = machine.activation(closure, "");
	let run = machine
		.finish(
			machine
				.command()
				.env("NOXI_ACTIVATION_PROGRAM", &program)
				.args([
					"system",
					"switch",
					"--flake",
					&flake,
					"--store-path",
					closure,
				])
				.arg("--json"),
		)
		.success();
	assert_eq!(run.json()["running"]["after"], closure);
	let rebuilt = machine
		.run(&["system", "build", "--flake", &flake, "--json"])
		.success();
	assert_eq!(
		rebuilt.json()["derivation"],
		published["candidate"]["derivation"]
	);

	candidate(&machine, &["discard", id]).success();
	assert_eq!(machine.list("candidates"), ["locks"]);
}

#[test]
fn an_edit_after_staging_is_never_overwritten() {
	let machine = Machine::new();
	repository(&machine);
	let flake = format!("{}#host", machine.path("etc/nixos").display());
	let new = candidate(&machine, &["new", "--flake", &flake])
		.success()
		.json();
	let (id, source) = (
		text(&new["candidate"], "id").to_owned(),
		std::path::PathBuf::from(text(&new["candidate"], "source")),
	);
	fs::write(
		source.join("packages.nix"),
		"lib: [ (lib.package \"hello-2.0\" { }) ]\n",
	)
	.unwrap();
	candidate(&machine, &["build", &id]).success();

	// Someone edits another file while the candidate is built.
	let edited = machine.read("etc/nixos/lib.nix") + "# edited\n";
	machine.write("etc/nixos/lib.nix", &edited);
	let run = candidate(&machine, &["publish", &id]).failure();
	let report = run.json();
	assert_eq!(report["outcome"]["code"], "R0003");
	assert_eq!(report["outcome"]["files"], serde_json::json!(["lib.nix"]));
	assert!(machine.read("etc/nixos/packages.nix").contains("hello-1.0"));
	assert_eq!(machine.read("etc/nixos/lib.nix"), edited);

	// Refreshing carries the edit over; the candidate has to be built again.
	let report = candidate(&machine, &["refresh", &id]).success().json();
	assert_eq!(report["candidate"]["built"], false);
	assert_eq!(fs::read_to_string(source.join("lib.nix")).unwrap(), edited);
	let run = candidate(&machine, &["publish", &id]).failure();
	assert_eq!(run.json()["outcome"]["code"], "R0005");
	candidate(&machine, &["build", &id]).success();

	// Both sides changed the same file: neither is lost.
	machine.write("etc/nixos/packages.nix", "lib: [ ]\n");
	let run = candidate(&machine, &["refresh", &id]).failure();
	assert_eq!(
		run.json()["outcome"]["files"],
		serde_json::json!(["packages.nix"])
	);
	assert_eq!(machine.read("etc/nixos/packages.nix"), "lib: [ ]\n");
	let staged = fs::read_to_string(source.join("packages.nix")).unwrap();
	assert!(staged.contains("hello-2.0"));

	// Once the staged file is what both should become, it is used.
	candidate(&machine, &["refresh", &id, "--keep-staged"]).success();
	candidate(&machine, &["build", &id]).success();
	candidate(&machine, &["publish", &id]).success();
	assert_eq!(machine.read("etc/nixos/packages.nix"), staged);
	assert_eq!(machine.read("etc/nixos/lib.nix"), edited);
}

#[test]
fn a_candidate_made_by_a_git_hook_leaves_the_index_alone() {
	let machine = Machine::new();
	repository(&machine);
	machine.write("etc/nixos/packages.nix", "lib: [ ]\n");
	git(&machine, &["add", "packages.nix"]);
	let dir = machine.path("etc/nixos/.git");
	let files = |name: &str| fs::read(dir.join(name)).unwrap();
	let before = [files("index"), files("HEAD"), files("config")];
	let flake = machine.path("etc/nixos");
	let new = machine
		.finish(
			machine
				.command()
				.env("GIT_DIR", &dir)
				.env("GIT_INDEX_FILE", dir.join("index"))
				.env("GIT_PREFIX", "")
				.env("NOXI_CANDIDATE_DIR", machine.path("candidates"))
				.args(["system", "candidate", "new", "--json", "--flake"])
				.arg(format!("{}#host", flake.display())),
		)
		.success()
		.json();
	assert_eq!([files("index"), files("HEAD"), files("config")], before);
	assert!(!dir.join("objects/info/alternates").exists());
	assert_eq!(new["candidate"]["changes"], serde_json::json!([]));
	let copy = std::path::Path::new(text(&new["candidate"], "source"));
	assert!(copy.join(".git/index").is_file());
}

#[test]
fn a_candidate_that_is_discarded_while_it_is_built_leaves_nothing() {
	use std::io::BufRead;

	let machine = Machine::new();
	machine
		.flake("lib.system { packages = [ (lib.run \"slow\" \"$b sleep 4; echo > $out\" { }) ]; }");
	let new = candidate(&machine, &["new", "--flake", &machine.reference()]);
	let new = new.success().json();
	let id = text(&new["candidate"], "id");
	let mut build = machine
		.command()
		.env("NOXI_CANDIDATE_DIR", machine.path("candidates"))
		.args(["system", "candidate", "build", id, "--events"])
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::piped())
		.spawn()
		.unwrap();
	let mut lines = std::io::BufReader::new(build.stderr.take().unwrap()).lines();
	let mut said = String::new();
	// The builder runs from here on.
	while !(said.contains("activity-started") && said.contains("slow")) {
		said = lines.next().expect("the build ended").unwrap();
	}
	candidate(&machine, &["discard", id]).success();
	let rest: Vec<String> = lines.map(Result::unwrap).collect();
	assert_eq!(build.wait().unwrap().code(), Some(1));
	let rest = rest.join("\n");
	assert!(rest.contains("was discarded meanwhile"), "{rest}");
	assert_eq!(machine.list("candidates"), ["locks"]);
}

/// `<nixpkgs/nixos>` for a pretend Nixpkgs, whose configuration is found
/// through `<nixos-config>`.
fn channel(machine: &Machine, toplevel: &str) {
	machine.write(
		"nixpkgs/nixos/default.nix",
		"let configuration = import <nixos-config>; in { config.system.build.toplevel = configuration; }",
	);
	machine.write("etc/nixos/configuration.nix", toplevel);
}

#[test]
fn a_channel_configuration_that_evaluates_differently_when_saved_is_restored() {
	let mut machine = Machine::new();
	machine.config = format!(
		"nix-path = nixpkgs={} nixos-config={}",
		machine.path("nixpkgs").display(),
		machine.path("etc/nixos/configuration.nix").display()
	);
	let toplevel =
		|packages: &str| format!("let lib = import ./lib.nix; in lib.system {{ {packages} }}\n");
	channel(&machine, &toplevel(""));
	// A main file that is a link is edited where it really is, and what it
	// imports is found there. A module that is a link out of that directory
	// is written through.
	let real = machine.path("dotfiles/configuration.nix");
	fs::create_dir(machine.path("dotfiles")).unwrap();
	for name in ["configuration.nix", "lib.nix"] {
		fs::rename(
			machine.path("etc/nixos").join(name),
			machine.path("dotfiles").join(name),
		)
		.unwrap();
	}
	std::os::unix::fs::symlink(&real, machine.path("etc/nixos/configuration.nix")).unwrap();
	let module = machine.path("shared/packages.nix");
	machine.write("shared/packages.nix", "lib: [ ]\n");
	std::os::unix::fs::symlink(&module, machine.path("dotfiles/packages.nix")).unwrap();

	let new = candidate(&machine, &["new", "--file", "<nixpkgs/nixos>"])
		.success()
		.json();
	let id = text(&new["candidate"], "id").to_owned();
	let config = std::path::PathBuf::from(text(&new["candidate"], "nixos_config"));
	let wanted = toplevel("packages = import ./packages.nix lib;");
	let packages = "lib: [ (lib.package \"hello-2.0\" { }) ]\n";
	fs::write(&config, &wanted).unwrap();
	fs::write(config.with_file_name("packages.nix"), packages).unwrap();
	candidate(&machine, &["build", &id]).success();
	assert_ne!(fs::read_to_string(&real).unwrap(), wanted);
	assert_eq!(fs::read_to_string(&module).unwrap(), "lib: [ ]\n");
	candidate(&machine, &["publish", &id]).success();
	assert_eq!(fs::read_to_string(&real).unwrap(), wanted);
	assert_eq!(fs::read_to_string(&module).unwrap(), packages);
	assert!(machine.path("dotfiles/packages.nix").is_symlink());
	assert!(machine.path("etc/nixos/configuration.nix").is_symlink());

	// This one depends on where it is, so what was built is not what the
	// saved configuration describes.
	let new = candidate(&machine, &["new", "--file", "<nixpkgs/nixos>"])
		.success()
		.json();
	let id = text(&new["candidate"], "id").to_owned();
	let config = std::path::PathBuf::from(text(&new["candidate"], "nixos_config"));
	fs::write(&config, toplevel("extra.location = toString ./.;")).unwrap();
	fs::write(config.with_file_name("new.nix"), "{ }\n").unwrap();
	candidate(&machine, &["build", &id]).success();
	let run = candidate(&machine, &["publish", &id]).failure();
	let report = run.json();
	assert_eq!(report["outcome"]["code"], "E0002");
	assert_eq!(report["outcome"]["files"], serde_json::json!([]));
	assert_eq!(report["candidate"]["published"], false);
	assert_eq!(fs::read_to_string(&real).unwrap(), wanted);
	assert_eq!(
		machine.list("dotfiles"),
		["configuration.nix", "lib.nix", "packages.nix"]
	);
}

/// A `path:` flake contains its version-control directory, and here the
/// system depends on the whole flake.
fn whole_flake(machine: &Machine) {
	machine.write(
		"etc/nixos/flake.nix",
		"{ outputs = { self }: let lib = import ./lib.nix; packages = import ./packages.nix lib; in { nixosConfigurations.host.config.system.build.toplevel = lib.system { inherit packages; extra.source = \"${self}\"; }; home = lib.package \"home-1.0\" { inherit packages; }; }; }",
	);
	machine.write(
		"etc/nixos/packages.nix",
		"lib: [ (lib.package \"hello-1.0\" { }) ]\n",
	);
}

fn publishes_a_whole_flake(machine: &Machine) {
	let flake = format!("path:{}#host", machine.path("etc/nixos").display());
	let new = candidate(machine, &["new", "--flake", &flake])
		.success()
		.json();
	let (id, source) = (
		text(&new["candidate"], "id").to_owned(),
		std::path::PathBuf::from(text(&new["candidate"], "source")),
	);
	let packages = "lib: [ (lib.package \"hello-2.0\" { }) ] ++ import ./new.nix\n";
	fs::write(source.join("packages.nix"), packages).unwrap();
	fs::write(source.join("new.nix"), "[ ]\n").unwrap();
	// Another output of the flake is built and confirmed along with it.
	candidate(machine, &["build", &id]).success();
	let built = candidate(machine, &["build", &id, "--attr", "home"])
		.success()
		.json();
	let builds = built["candidate"]["builds"].as_array().unwrap();
	assert_eq!(builds.len(), 2, "{built:#}");
	assert_eq!(builds[1]["attribute"], "home");
	assert!(text(&builds[1], "closure").ends_with("home-1.0"));
	candidate(machine, &["publish", &id]).success();
	assert_eq!(machine.read("etc/nixos/packages.nix"), packages);
	assert_eq!(machine.read("etc/nixos/new.nix"), "[ ]\n");
}

#[test]
fn a_path_flake_is_published_with_its_git_directory_unchanged() {
	let machine = Machine::new();
	whole_flake(&machine);
	git(&machine, &["init", "--quiet"]);
	git(&machine, &["add", "--all"]);
	git(&machine, &["commit", "--quiet", "--message", "first"]);
	publishes_a_whole_flake(&machine);
	assert_eq!(
		git(&machine, &["status", "--porcelain"]),
		" M packages.nix\n?? new.nix\n"
	);
}

#[test]
fn a_jj_repository_without_git_is_published() {
	let machine = Machine::new();
	whole_flake(&machine);
	let jj = |args: &[&str]| {
		let output = std::process::Command::new("jj")
			.current_dir(machine.path("etc/nixos"))
			.args(args)
			.env("JJ_CONFIG", "/dev/null")
			.env("JJ_USER", "Test")
			.env("JJ_EMAIL", "test@localhost")
			.output()
			.unwrap();
		assert!(
			output.status.success(),
			"{args:?}: {}",
			String::from_utf8_lossy(&output.stderr)
		);
		String::from_utf8(output.stdout).unwrap()
	};
	jj(&["git", "init", "--no-colocate", "."]);
	jj(&["commit", "--message", "first"]);
	assert!(!machine.path("etc/nixos/.git").exists());
	publishes_a_whole_flake(&machine);
	assert_eq!(jj(&["diff", "--name-only"]), "new.nix\npackages.nix\n");
}

/// A configuration that is a file, whose module `mod.nix` is a link to
/// `out/mod.nix`.
fn linked(machine: &Machine) -> String {
	machine.write(
		"etc/nixos/default.nix",
		"let lib = import ./lib.nix; path = ./mod.nix; in { config.system.build.toplevel = lib.system (if builtins.pathExists path then { extra.v = import path; } else { }); }",
	);
	machine.write("out/mod.nix", "\"one\"\n");
	std::os::unix::fs::symlink(
		machine.path("out/mod.nix"),
		machine.path("etc/nixos/mod.nix"),
	)
	.unwrap();
	machine
		.path("etc/nixos/default.nix")
		.to_str()
		.unwrap()
		.to_owned()
}

#[test]
fn a_link_that_changed_after_staging_does_not_cost_the_file_it_led_to() {
	let staged = |machine: &Machine, file: &str| {
		let new = candidate(machine, &["new", "--file", file])
			.success()
			.json();
		(
			text(&new["candidate"], "id").to_owned(),
			std::path::PathBuf::from(text(&new["candidate"], "source")),
		)
	};
	let (module, precious) = ("etc/nixos/mod.nix", "\"precious\"\n");

	// The link became a file. Its old target belongs to nobody here now.
	let machine = Machine::new();
	let file = linked(&machine);
	let (id, source) = staged(&machine, &file);
	fs::write(source.join("mod.nix"), "\"staged\"\n").unwrap();
	candidate(&machine, &["build", &id]).success();
	fs::remove_file(machine.path(module)).unwrap();
	machine.write(module, "\"one\"\n");
	machine.write("out/mod.nix", precious);
	let published = candidate(&machine, &["publish", &id]);
	let saved = published.code == Some(0);
	assert_eq!(machine.read("out/mod.nix"), precious);
	assert_eq!(
		machine.read(module),
		if saved { "\"staged\"\n" } else { "\"one\"\n" }
	);
	candidate(&machine, &["refresh", &id, "--keep-staged"]).success();
	candidate(&machine, &["build", &id]).success();
	candidate(&machine, &["publish", &id]).success();
	assert_eq!(machine.read("out/mod.nix"), precious);
	assert_eq!(machine.read(module), "\"staged\"\n");

	// Deleting a link in the copy deletes the link, not what it leads to,
	// and what follows still works.
	let machine = Machine::new();
	let file = linked(&machine);
	let (id, source) = staged(&machine, &file);
	fs::remove_file(source.join("mod.nix")).unwrap();
	candidate(&machine, &["build", &id]).success();
	candidate(&machine, &["publish", &id]).success();
	assert_eq!(machine.read("out/mod.nix"), "\"one\"\n");
	assert_eq!(machine.list("etc/nixos"), ["default.nix", "lib.nix"]);
	candidate(&machine, &["refresh", &id]).success();
	candidate(&machine, &["discard", &id]).success();
	staged(&machine, &file);
}

#[test]
fn only_what_failed_is_reported_and_not_what_was_stopped_with_it() {
	let mut machine = Machine::new();
	machine.config = "max-jobs = 3\nfiletransfer-retry-attempts = 1".to_owned();
	let run = |builds: &str, url: Option<&str>| {
		let source = url.map_or_else(String::new, |url| {
			format!(
				"extra.source = derivation {{ name = \"src.tar\"; system = \"builtin\"; builder = \"builtin:fetchurl\"; url = \"{url}\"; urls = [ \"{url}\" ]; outputHashAlgo = \"sha256\"; outputHashMode = \"flat\"; outputHash = \"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\"; preferLocalBuild = true; unpack = false; executable = false; }};"
			)
		});
		machine.flake(&format!(
			"let slow = name: lib.run name \"$b sleep 6; echo > $out\" {{ }}; in lib.system {{ packages = [ {builds} ]; {source} }}"
		));
		let run = machine
			.run(&["system", "build", "--flake", &machine.reference(), "--json"])
			.failure();
		let outcome = run.json()["outcome"].clone();
		let failures: Vec<String> = outcome["failures"]
			.as_array()
			.unwrap()
			.iter()
			.map(|failure| text(failure, "name").to_owned())
			.collect();
		// The last line is about the whole run.
		assert!(!run.err.contains("Failed slow-"), "{}", run.err);
		(text(&outcome, "code").to_owned(), failures, run.err)
	};

	// A download fails while two builds run.
	let (code, failures, err) = run(
		"(slow \"slow-1\") (slow \"slow-2\")",
		Some("http://127.0.0.1:1/src.tar"),
	);
	assert_eq!(
		(code.as_str(), &failures[..]),
		("F0001", &["src.tar".to_owned()][..]),
		"{err}"
	);
	// A build fails while two others run.
	let crash = "(lib.run \"crash-1\" \"$b sleep 1; exit 3\" { })";
	let (code, failures, err) = run(
		&format!("(slow \"slow-1\") {crash} (slow \"slow-2\")"),
		None,
	);
	assert_eq!(
		(code.as_str(), &failures[..]),
		("B0001", &["crash-1".to_owned()][..]),
		"{err}"
	);
	// A build fails while a download waits for its server.
	let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	let url = format!("http://{}/src.tar", server.local_addr().unwrap());
	let (code, failures, err) = run(&format!("(slow \"slow-1\") {crash}"), Some(&url));
	assert_eq!(
		(code.as_str(), &failures[..]),
		("B0001", &["crash-1".to_owned()][..]),
		"{err}"
	);
}

#[test]
fn a_repository_that_cannot_be_reached_is_a_fetch_failure() {
	let mut machine = Machine::new();
	machine.config = "filetransfer-retry-attempts = 1".to_owned();
	machine.write(
		"etc/nixos/default.nix",
		"let lib = import ./lib.nix; in { config.system.build.toplevel = lib.system { extra.source = builtins.fetchGit { url = \"http://127.0.0.1:1/r.git\"; }; }; }",
	);
	let file = machine.path("etc/nixos/default.nix");
	let report = machine
		.run(&[
			"system",
			"build",
			"--file",
			file.to_str().unwrap(),
			"--json",
			"--events",
		])
		.failure()
		.json();
	assert_eq!(report["outcome"]["code"], "F0001", "{report:#}");
	assert_eq!(
		report["outcome"]["failures"][0]["artifact"],
		"http://127.0.0.1:1/r.git"
	);
}

/// The configuration `system`, which can use the flake input `pkgs` from
/// the directory `input` and its version `v`.
fn with_input(machine: &Machine, input: &str, system: &str) {
	machine.write(
		"etc/nixos/flake.nix",
		&format!(
			"{{ inputs.pkgs = {{ url = \"path:{}\"; flake = false; }}; outputs = {{ self, pkgs }}: let lib = import ./lib.nix; v = import \"${{pkgs}}/version.nix\"; in {{ nixosConfigurations.host.config.system.build.toplevel = {system}; }}; }}",
			machine.path(input).display()
		),
	);
}

#[test]
fn a_change_is_blamed_only_on_what_caused_it() {
	// Boots `before`, then updates the input and previews `after`.
	let origins = |before: &str, after: &str, input: &str, update: bool, names: &[&str]| {
		let machine = Machine::new();
		machine.write("pkgs/version.nix", "\"1.0\"");
		machine.write("other/version.nix", "\"2.0\"");
		with_input(&machine, "pkgs", before);
		machine.boot();
		machine.write("pkgs/version.nix", "\"1.1\"");
		with_input(&machine, input, after);
		if update {
			machine
				.run(&[
					"flake",
					"update",
					"--flake",
					machine.path("etc/nixos").to_str().unwrap(),
				])
				.success();
		}
		let report = machine
			.run(&[
				"system",
				"preview",
				"--no-build",
				"--json",
				"--flake",
				&machine.reference(),
			])
			.success()
			.json();
		names
			.iter()
			.map(|name| text(&build(&report, name)["origin"], "kind").to_owned())
			.collect::<Vec<_>>()
	};

	// The input changed `tool`, and the configuration only what it uses.
	let tool = |setting: u8| {
		format!(
			"let c = lib.package \"c-1.0\" {{ cfg = \"{setting}\"; }}; in lib.system {{ packages = [ (lib.package \"tool-1.0\" {{ inherit c v; }}) ]; }}"
		)
	};
	assert_eq!(
		origins(&tool(1), &tool(2), "pkgs", true, &["tool-1.0", "c-1.0"]),
		["inputs", "configuration"]
	);
	// The input changed `hello`, for which the configuration has a new use.
	let hello = |extra: &str| {
		format!(
			"let hello = lib.package \"hello-1.0\" {{ inherit v; }}; in lib.system {{ packages = [ (lib.package \"deep-1\" {{ inherit hello; }}) ]; {extra} }}"
		)
	};
	assert_eq!(
		origins(
			&hello(""),
			&hello("extra.new = lib.package \"new-1\" { inherit hello; };"),
			"pkgs",
			true,
			&["hello-1.0", "new-1"]
		),
		["inputs", "configuration"]
	);
	// The configuration changed `c`, for which the input has a new use.
	let used = |setting: u8| {
		format!(
			"let c = lib.package \"c-1.0\" {{ cfg = \"{setting}\"; }}; in lib.system ({{ packages = [ (lib.package \"deep-1\" {{ inherit c; }}) ]; }} // (if v == \"1.0\" then {{ }} else {{ extra.new = lib.package \"new-1\" {{ inherit c; }}; }}))"
		)
	};
	assert_eq!(
		origins(&used(1), &used(2), "pkgs", true, &["c-1.0"]),
		["configuration"]
	);
	// The input comes from elsewhere, so the earlier lock file says nothing
	// about it, whether the new one was written or not.
	let version = "lib.system { packages = [ (lib.package \"a-${v}\" { }) ]; }";
	assert_eq!(
		origins(version, version, "other", true, &["a-2.0"]),
		["unknown"]
	);
	assert_eq!(
		origins(version, version, "other", false, &["a-2.0"]),
		["unknown"]
	);
}

#[test]
fn a_traced_input_is_only_named_when_it_explains_the_change() {
	// Boots with the first version of three inputs, updates them, and traces
	// where the changes come from.
	let traced = |check: &str| {
		let machine = Machine::new();
		for input in ["a", "b", "c"] {
			machine.write(&format!("{input}/version.nix"), "\"1.0\"");
		}
		let input = |name: &str| {
			format!(
				"inputs.{name} = {{ url = \"path:{}\"; flake = false; }};",
				machine.path(name).display()
			)
		};
		machine.write(
			"etc/nixos/flake.nix",
			&format!(
				"{{ {} {} {} outputs = {{ self, a, b, c }}: let lib = import ./lib.nix; read = input: import \"${{input}}/version.nix\"; va = read a; vb = read b; vc = read c; in {{ nixosConfigurations.host.config.system.build.toplevel = {check} lib.system {{ packages = [ (lib.package \"both-1.0\" {{ inherit va vb; }}) (lib.package \"only-1.0\" {{ inherit vc; }}) (lib.package \"either-1.0\" {{ inherit vc; new = va != \"1.0\" || vb != \"1.0\"; }}) (lib.package \"cancel-1.0\" {{ inherit vc; one = (va != \"1.0\") != (vb != \"1.0\"); }}) ]; }}; }}; }}",
				input("a"),
				input("b"),
				input("c")
			),
		);
		machine.boot();
		for input in ["a", "b", "c"] {
			machine.write(&format!("{input}/version.nix"), "\"1.1\"");
		}
		let flake = machine.path("etc/nixos");
		machine
			.run(&["flake", "update", "--flake", flake.to_str().unwrap()])
			.success();
		let reference = machine.reference();
		let args = [
			"system",
			"preview",
			"--no-build",
			"--trace-inputs",
			"--flake",
			&reference,
		];
		let shown = machine.run(&args).success().out;
		let report = machine.run(&[&args[..], &["--json"]].concat()).success();
		(shown, report.json())
	};
	let named = |report: &serde_json::Value, name: &str| {
		let origin = &build(report, name)["origin"];
		assert_eq!(origin["kind"], "inputs", "{origin}");
		(
			origin["inputs"].to_string(),
			origin["each"].as_bool().unwrap(),
			origin["untested"].to_string(),
		)
	};
	let some =
		|inputs: &str, each: bool, untested: &str| (inputs.to_owned(), each, untested.to_owned());

	let (shown, report) = traced("");
	assert_eq!(named(&report, "both-1.0"), some(r#"["a","b"]"#, true, "[]"));
	assert_eq!(named(&report, "only-1.0"), some(r#"["c"]"#, true, "[]"));
	// Reverting `a` or `b` alone does not change it, and `c` is not all.
	assert_eq!(
		named(&report, "either-1.0"),
		some(r#"["a","b","c"]"#, false, "[]")
	);
	// Each of them changes it when it is reverted alone, but `a` and `b`
	// together do not.
	assert_eq!(
		named(&report, "cancel-1.0"),
		some(r#"["a","b","c"]"#, false, "[]")
	);
	assert!(
		shown.contains("changed by the flake inputs a and b\n"),
		"{shown}"
	);
	assert!(shown.contains("changed by flake input c\n"), "{shown}");

	// The earlier `a` does not evaluate with the new `b`.
	let (shown, report) = traced("if va == \"1.0\" && vb != \"1.0\" then throw \"too old\" else");
	assert_eq!(
		named(&report, "both-1.0"),
		some(r#"["a","b","c"]"#, false, r#"["a"]"#)
	);
	assert!(
		shown.contains(
			"changed by at least one of the flake inputs a, b, c (a could not be tested alone)\n"
		),
		"{shown}"
	);

	// The new `c` does not evaluate with both of the others as they were.
	let (shown, report) =
		traced("if va == \"1.0\" && vb == \"1.0\" && vc != \"1.0\" then throw \"too old\" else");
	assert_eq!(named(&report, "both-1.0"), some(r#"["a","b"]"#, true, "[]"));
	assert_eq!(
		named(&report, "only-1.0"),
		some(r#"["a","b","c"]"#, false, "[]")
	);
	assert_eq!(
		build(&report, "only-1.0")["origin"]["untested_together"],
		serde_json::json!(["a", "b"])
	);
	assert!(
		shown.contains("a, b, c (a, b could not be tested together)\n"),
		"{shown}"
	);
}

#[test]
fn a_system_is_activated_only_with_the_derivation_that_builds_it() {
	let machine = Machine::new();
	let build = |version: &str| {
		machine.flake(&format!(
			"lib.system {{ packages = [ (lib.package \"hello-{version}\" {{ }}) ]; }}"
		));
		let report = machine
			.run(&["system", "build", "--flake", &machine.reference(), "--json"])
			.success()
			.json();
		(
			text(&report, "closure").to_owned(),
			text(&report, "derivation").to_owned(),
		)
	};
	let old = build("1.0");
	let new = build("2.0");
	let program = machine.activation(&new.0, "");
	let switch = |closure: &str, derivation: &str| {
		machine.finish(
			machine
				.command()
				.env("NOXI_ACTIVATION_PROGRAM", &program)
				.args(["system", "switch", "--flake", &machine.reference()])
				.args(["--store-path", closure])
				.args(["--expect-derivation", derivation])
				.arg("--json"),
		)
	};
	// The path and the derivation have to belong together, and the
	// derivation to the configuration.
	let run = switch(&old.0, &new.1).failure();
	assert_eq!(run.json()["outcome"]["code"], "E0002");
	assert!(run.err.contains("was not built from"), "{}", run.err);
	let run = switch(&old.0, &old.1).failure();
	assert_eq!(run.json()["outcome"]["code"], "E0002");
	assert!(run.err.contains("what differs: "), "{}", run.err);
	assert!(run.err.contains("hello"), "{}", run.err);
	assert!(!machine.path("activation.log").exists());
	assert_eq!(machine.list("profiles"), Vec::<String>::new());
	switch(&new.0, &new.1).success();
	assert_eq!(machine.read("activation.log"), "switch\n");
}

#[test]
fn a_published_channel_configuration_is_activated_by_another_user() {
	let machine = Machine::new();
	channel(&machine, "let lib = import ./lib.nix; in lib.system { }\n");
	// The channel is the user's own.
	fs::create_dir_all(machine.path("home/.nix-defexpr/channels")).unwrap();
	fs::rename(
		machine.path("nixpkgs"),
		machine.path("home/.nix-defexpr/channels/nixpkgs"),
	)
	.unwrap();
	let config = machine.path("etc/nixos/configuration.nix");
	let new = candidate(
		&machine,
		&[
			"new",
			"--file",
			"<nixpkgs/nixos>",
			"--nixos-config",
			config.to_str().unwrap(),
		],
	)
	.success()
	.json();
	let id = text(&new["candidate"], "id");
	fs::write(
		text(&new["candidate"], "nixos_config"),
		"let lib = import ./lib.nix; in lib.system { packages = [ (lib.package \"hello-1.0\" { }) ]; }\n",
	)
	.unwrap();
	candidate(&machine, &["build", id]).success();
	let run = machine
		.finish(
			machine
				.command()
				.env("NOXI_CANDIDATE_DIR", machine.path("candidates"))
				.args(["system", "candidate", "publish", id]),
		)
		.success();
	let line = run
		.out
		.lines()
		.find_map(|line| line.strip_prefix("activate: noxi "))
		.unwrap();
	assert!(line.contains(" --expect-derivation "), "{line}");
	// As written, by a user with another home.
	let closure = run
		.out
		.lines()
		.find_map(|line| line.strip_prefix("closure: "))
		.unwrap();
	let program = machine.activation(closure, "");
	let noxi = machine.command();
	let mut shell = std::process::Command::new("sh");
	shell.arg("-c").arg(format!("exec \"$NOXI\" {line}"));
	shell.current_dir(machine.path("tmp")).env_clear();
	for (name, value) in noxi.get_envs() {
		shell.env(name, value.unwrap());
	}
	shell
		.env("NOXI", noxi.get_program())
		.env("HOME", machine.path("root"))
		.env("NOXI_ACTIVATION_PROGRAM", &program);
	machine.finish(&mut shell).success();
	assert_eq!(machine.read("activation.log"), "switch\n");
}
