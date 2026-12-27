//! What a switch does to the boot partition, estimated before it happens:
//! real systems on a pretend machine whose boot partition is a small tmpfs
//! in a user namespace. The tests that need one are skipped where
//! unprivileged user namespaces are disabled.

mod machine;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use machine::{Machine, Run};
use serde_json::{Value, json};

fn userns_available() -> bool {
	Command::new("unshare")
		.args(["-r", "-m", "true"])
		.status()
		.is_ok_and(|status| status.success())
}

/// A machine whose systems come from `boot.nix`.
fn machine() -> Machine {
	let machine = Machine::new();
	machine.write("etc/nixos/boot.nix", include_str!("machine/boot.nix"));
	fs::create_dir(machine.path("boot")).unwrap();
	machine
}

/// Build the system `expression`, with `boot.nix` in scope.
fn build(machine: &Machine, expression: &str) -> String {
	machine.flake(&format!(
		"with import ./boot.nix {{ inherit lib; boot = \"{}\"; }}; {expression}",
		machine.path("boot").display()
	));
	let run = machine
		.run(&[
			"system",
			"build",
			"--flake",
			&machine.reference(),
			"--json",
			"--no-snapshot",
		])
		.success();
	run.json()["closure"].as_str().unwrap().to_owned()
}

/// Make `closures` the generations from 1, with the last one running.
fn generations(machine: &Machine, closures: &[&str]) {
	for (at, closure) in closures.iter().enumerate() {
		let link = machine.path(&format!("profiles/system-{}-link", at + 1));
		symlink(closure, link).unwrap();
	}
	let current = format!("system-{}-link", closures.len());
	symlink(current, machine.path("profiles/system")).unwrap();
	for link in ["current-system", "booted-system"] {
		symlink(closures.last().unwrap(), machine.path(link)).unwrap();
	}
}

/// The store file a link of a system leads to, and where it is.
fn image(machine: &Machine, closure: &str, link: &str) -> (String, PathBuf) {
	let logical = fs::read_link(machine.physical(closure).join(link)).unwrap();
	let logical = logical.to_str().unwrap().to_owned();
	let physical = machine.physical(&logical);
	(logical, physical)
}

fn flat(logical: &str) -> String {
	logical.trim_start_matches("/nix/store/").replace('/', "-")
}

/// The name systemd-boot's builder gives a store file.
fn efi(logical: &str) -> String {
	format!("EFI/nixos/{}.efi", flat(logical))
}

/// The name GRUB's installer gives a store file.
fn kernels(logical: &str) -> String {
	format!("kernels/{}", flat(logical))
}

/// Put the kernel and initrd of `closures` on the boot partition.
fn install(machine: &Machine, closures: &[&str], name: fn(&str) -> String) {
	for closure in closures {
		for link in ["kernel", "initrd"] {
			let (logical, physical) = image(machine, closure, link);
			let to = machine.path("boot").join(name(&logical));
			fs::create_dir_all(to.parent().unwrap()).unwrap();
			if !to.exists() {
				fs::write(to, fs::read(physical).unwrap()).unwrap();
			}
		}
	}
}

/// Run `noxi` with `kib` for the boot partition, which starts with the files
/// in the directory it is mounted on. What it has afterwards replaces them.
fn on_partition(machine: &Machine, kib: u32, activation: Option<&Path>, args: &[&str]) -> Run {
	const SCRIPT: &str = r#"
boot=$1 before=$2 after=$3 size=$4; shift 4
mount -t tmpfs -o "size=${size}k" tmpfs "$boot" && cp -a "$before/." "$boot" || exit 99
"$@"
code=$?
cp -a "$boot" "$after" || exit 98
exit "$code"
"#;
	let (boot, before, after) = (
		machine.path("boot"),
		machine.path("boot-before"),
		machine.path("boot-after"),
	);
	fs::rename(&boot, &before).unwrap();
	fs::create_dir(&boot).unwrap();
	let mut noxi = machine.command();
	noxi.env("NOXI_BOOTED_SYSTEM", machine.path("booted-system"));
	if let Some(program) = activation {
		noxi.env("NOXI_ACTIVATION_PROGRAM", program);
	}
	let mut command = Command::new("unshare");
	command
		.args(["-r", "-m", "sh", "-c", SCRIPT, "sh"])
		.args([&boot, &before, &after])
		.arg(kib.to_string())
		.arg(noxi.get_program())
		.args(args)
		.current_dir(machine.path("tmp"))
		.env_clear()
		.envs(
			noxi.get_envs()
				.filter_map(|(name, value)| Some((name, value?))),
		);
	let run = machine.finish(&mut command);
	fs::remove_dir(&boot).unwrap();
	fs::rename(&after, &boot).unwrap_or_else(|e| panic!("{e}: {}", run.err));
	fs::remove_dir_all(&before).unwrap();
	run
}

fn profile(machine: &Machine) -> String {
	fs::read_link(machine.path("profiles/system"))
		.unwrap()
		.to_string_lossy()
		.into_owned()
}

const KERNEL: &str = "kernel = file \"linux\" 500";

fn with_initrd(installer: &str, name: &str) -> String {
	format!("{installer} {{ {KERNEL}; initrd = file \"initrd-{name}\" 1000; }}")
}

#[test]
fn a_switch_that_does_not_fit_on_the_partition_is_refused_before_the_profile_moves() {
	if !userns_available() {
		return;
	}
	let machine = machine();
	let systems: Vec<String> = ["a", "b", "c", "d"]
		.iter()
		.map(|name| build(&machine, &with_initrd("systemdBoot 0", name)))
		.collect();
	let old: Vec<&str> = systems[..3].iter().map(String::as_str).collect();
	let new = systems[3].as_str();
	generations(&machine, &old);
	install(&machine, &old, efi);
	// What the builder does: remove what no generation needs, then copy.
	let (logical, physical) = image(&machine, new, "initrd");
	let (unused, _) = image(&machine, old[0], "initrd");
	let boot = machine.path("boot");
	let activation = machine.activation(
		new,
		&format!(
			"[ -L '{link}' ] || unlink '{unused}'\ncp '{from}' '{to}' || exit 1",
			link = machine.path("profiles/system-1-link").display(),
			unused = boot.join(efi(&unused)).display(),
			from = physical.display(),
			to = boot.join(efi(&logical)).display(),
		),
	);
	let switch = ["system", "switch", "--store-path", new, "--json"];

	// 500 KiB for the shared kernel and three times 1000 are taken.
	let run = on_partition(&machine, 4096, Some(&activation), &switch).failure();
	let report = run.json();
	assert_eq!(report["outcome"]["status"], "not-applied");
	assert_eq!(report["outcome"]["phase"], "prepare-activation");
	assert_eq!(report["outcome"]["code"], "A0010");
	let partition = &report["boot_space"]["partitions"][0];
	assert_eq!(partition["mounted"], true);
	assert_eq!(
		partition["added"],
		json!([{ "file": efi(&logical), "size": 1000 * 1024 }]),
		"the kernel is there already"
	);
	assert!(partition["short_by"].as_u64().unwrap() > 0, "{partition}");
	assert_eq!(
		report["boot_space"]["remedy"]["delete"][0]["generations"],
		json!([1])
	);
	assert!(
		run.err.contains(&format!(
			"nix-env --profile {} --delete-generations 1`",
			machine.path("profiles/system").display()
		)),
		"{}",
		run.err
	);
	assert_eq!(profile(&machine), "system-3-link");
	assert!(!machine.path("profiles/system-4-link").exists());
	assert!(!machine.path("activation.log").exists());

	// The user's fallback is not suggested, and is said to be kept.
	let run = machine.run(&["system", "fallback", "add", "1", "--json"]);
	assert_eq!(run.success().json()["fallbacks"][0]["closure"], old[0]);
	let report = on_partition(
		&machine,
		4096,
		None,
		&["system", "boot-space", "--store-path", new, "--json"],
	)
	.failure()
	.json();
	assert_eq!(report["status"], "short");
	assert_eq!(report["remedy"]["delete"][0]["generations"], json!([2]));
	let kept: Vec<&Value> = report["generations"]
		.as_array()
		.unwrap()
		.iter()
		.map(|generation| &generation["kept_because"])
		.collect();
	assert_eq!(
		kept,
		[
			&json!(["fallback"]),
			&json!([]),
			&json!(["current", "running", "booted"]),
			&json!(["selected"])
		]
	);
	machine
		.run(&["system", "fallback", "remove", "1"])
		.success();

	// The estimate was right: the installer does run out of space.
	let forced = [&switch[..], &["--ignore-boot-space"]].concat();
	let run = on_partition(&machine, 4096, Some(&activation), &forced).failure();
	assert!(run.err.contains("No space left on device"), "{}", run.err);
	assert_eq!(run.json()["outcome"]["phase"], "activate");
	assert_eq!(profile(&machine), "system-4-link");
	fs::remove_file(machine.path("profiles/system")).unwrap();
	fs::remove_file(machine.path("profiles/system-4-link")).unwrap();
	symlink("system-3-link", machine.path("profiles/system")).unwrap();
	fs::remove_file(boot.join(efi(&logical))).unwrap();

	// What was suggested is enough.
	fs::remove_file(machine.path("profiles/system-1-link")).unwrap();
	let run = on_partition(&machine, 4096, Some(&activation), &switch).success();
	assert_eq!(run.json()["boot_space"]["status"], "fits");
	assert!(boot.join(efi(&logical)).exists());
}

#[test]
fn a_generation_limit_does_not_silently_drop_a_chosen_fallback() {
	if !userns_available() {
		return;
	}
	let machine = machine();
	let systems: Vec<String> = ["a", "b", "c"]
		.iter()
		.map(|name| build(&machine, &with_initrd("systemdBoot 2", name)))
		.collect();
	generations(&machine, &[&systems[0], &systems[1]]);
	let switch = ["system", "switch", "--store-path", &systems[2], "--json"];
	machine.run(&["system", "fallback", "add", "1"]).success();
	let activation = machine.activation(&systems[2], "");
	let run = on_partition(&machine, 8192, Some(&activation), &switch).failure();
	assert_eq!(run.json()["outcome"]["code"], "A0010");
	assert!(
		run.err
			.contains("generation 1 (fallback) would not be in the boot menu any more"),
		"{}",
		run.err
	);
	assert_eq!(profile(&machine), "system-2-link");

	// A generation number that was used again is not the chosen one.
	fs::remove_file(machine.path("profiles/system-1-link")).unwrap();
	symlink(&systems[2], machine.path("profiles/system-1-link")).unwrap();
	let run = machine
		.run(&["system", "fallback", "list", "--json"])
		.success();
	assert_eq!(run.json()["fallbacks"][0]["exists"], false);
	let run = on_partition(
		&machine,
		8192,
		None,
		&["system", "boot-space", "--store-path", &systems[2]],
	)
	.success();
	assert!(
		run.out
			.contains("generation 1, a chosen fallback, does not exist any more"),
		"{}",
		run.out
	);
	let run = machine.run(&["system", "fallback", "add", "7"]).failure();
	assert!(run.err.contains("generation 7"), "{}", run.err);
}

#[test]
fn a_rollback_that_does_not_fit_is_warned_about_and_not_stopped() {
	if !userns_available() {
		return;
	}
	let machine = machine();
	let (a, b) = (
		build(&machine, &with_initrd("systemdBoot 0", "a")),
		build(&machine, &with_initrd("systemdBoot 0", "b")),
	);
	generations(&machine, &[&a, &b]);
	// The files of the older generation are gone from the partition.
	install(&machine, &[&b], efi);
	let activation = machine.activation(&a, "");
	let rollback = ["system", "rollback", "--json"];
	let run = on_partition(&machine, 2048, Some(&activation), &rollback).success();
	assert!(
		run.err
			.contains("this does not stop here, but installing the boot loader can fail"),
		"{}",
		run.err
	);
	assert_eq!(profile(&machine), "system-1-link");
}

#[test]
fn grub_needs_room_for_everything_until_it_has_run_once_more() {
	if !userns_available() {
		return;
	}
	let machine = machine();
	let (a, b, new) = (
		build(&machine, &with_initrd("grub", "a")),
		build(&machine, &with_initrd("grub", "b")),
		build(
			&machine,
			&format!(
				"grub {{ {KERNEL}; initrd = file \"initrd-c\" 1000; specialisation = file \"initrd-s\" 300; }}"
			),
		),
	);
	generations(&machine, &[&a, &b]);
	install(&machine, &[&a, &b], kernels);
	let boot_space = ["system", "boot-space", "--store-path", &new, "--json"];
	let report = on_partition(&machine, 3500, None, &boot_space)
		.failure()
		.json();
	assert_eq!(report["loader"], "grub");
	let added: Vec<u64> = report["partitions"][0]["added"]
		.as_array()
		.unwrap()
		.iter()
		.map(|file| file["size"].as_u64().unwrap() / 1024)
		.collect();
	assert_eq!(added, [1000, 300], "the specialisation has its own initrd");
	let system = machine.path("profiles/system");
	let install_again = format!("{}/bin/switch-to-configuration boot", system.display());
	assert_eq!(
		report["remedy"]["commands"],
		json!([
			format!(
				"nix-env --profile {} --delete-generations 1",
				system.display()
			),
			install_again,
		])
	);
	// Its files are only removed after the new ones are copied.
	fs::remove_file(machine.path("profiles/system-1-link")).unwrap();
	let report = on_partition(&machine, 3500, None, &boot_space)
		.failure()
		.json();
	assert_eq!(report["partitions"][0]["stale_size"], 1000 * 1024);
	assert_eq!(report["remedy"]["commands"], json!([install_again]));
	assert_eq!(report["remedy"]["sufficient"], true);
	let (stale, _) = image(&machine, &a, "initrd");
	fs::remove_file(machine.path("boot").join(kernels(&stale))).unwrap();
	on_partition(&machine, 3500, None, &boot_space).success();
}

#[test]
fn what_cannot_be_told_is_said_and_does_not_stop_a_switch() {
	let machine = machine();
	let running = build(&machine, &with_initrd("systemdBoot 0", "a"));
	generations(&machine, &[&running]);
	// Another installer is not guessed at.
	let other = build(&machine, &with_initrd("other", "b"));
	let activation = machine.activation(&other, "");
	let run = machine
		.finish(
			machine
				.command()
				.env("NOXI_ACTIVATION_PROGRAM", &activation)
				.args(["system", "switch", "--store-path", &other, "--json"]),
		)
		.success();
	let report = run.json();
	assert_eq!(report["boot_space"]["status"], "unknown");
	assert_eq!(report["boot_space"]["partitions"], json!([]));
	for generation in report["boot_space"]["generations"].as_array().unwrap() {
		assert_eq!(generation["in_menu"], Value::Null, "{generation}");
	}
	let run_text = machine
		.run(&["system", "boot-space", "--store-path", &other])
		.success();
	assert!(
		!run_text.out.contains("not in the menu"),
		"{}",
		run_text.out
	);
	assert!(
		run.err
			.contains("cannot tell whether the boot partition has room"),
		"{}",
		run.err
	);
	// A directory that is no partition has the space of its parent, which
	// says nothing about the partition.
	let boot_space = ["system", "boot-space", "--store-path", &running];
	let run = machine.run(&boot_space).success();
	assert!(run.out.contains("nothing is mounted at "), "{}", run.out);
	fs::remove_dir(machine.path("boot")).unwrap();
	let run = machine.run(&boot_space).success();
	assert!(
		run.out.starts_with("Boot partition: not known"),
		"{}",
		run.out
	);
}

fn with_specialisation(installer: &str, name: &str) -> String {
	format!(
		"{installer} {{ {KERNEL}; initrd = file \"initrd-{name}\" 1000; specialisation = file \"initrd-{name}-s\" 100; }}"
	)
}

#[test]
fn a_specialisation_has_an_entry_of_its_own_in_the_menu() {
	if !userns_available() {
		return;
	}
	let machine = machine();
	let systems: Vec<String> = ["a", "b"]
		.iter()
		.map(|name| build(&machine, &with_specialisation("systemdBoot 0", name)))
		.collect();
	generations(&machine, &[&systems[0]]);
	let used = |report: &Value| {
		let partition = &report["partitions"][0];
		let of = |key: &str| partition[key].as_i64().unwrap();
		(of("free") - of("free_after") - of("added_size")) / 4096
	};
	let boot_space = [
		"system",
		"boot-space",
		"--store-path",
		&systems[1],
		"--json",
	];
	let report = on_partition(&machine, 8192, None, &boot_space)
		.success()
		.json();
	assert_eq!(used(&report), 5, "two for each system, and loader.conf");
	// Those that are there are not space to be had.
	for (at, init) in ["/init", "/init", "/gone"].iter().enumerate() {
		machine.write(
			&format!("boot/loader/entries/nixos-{at}.conf"),
			&format!("title NixOS\noptions init={init} quiet\n"),
		);
	}
	let report = on_partition(&machine, 8192, None, &boot_space)
		.success()
		.json();
	assert_eq!(used(&report), 2, "two more, one less, and loader.conf");
}

#[test]
fn a_generation_whose_specialisation_runs_is_not_suggested_for_removal() {
	if !userns_available() {
		return;
	}
	let machine = machine();
	let systems: Vec<String> = ["a", "b", "c", "d"]
		.iter()
		.map(|name| build(&machine, &with_specialisation("systemdBoot 0", name)))
		.collect();
	let old: Vec<&str> = systems[..3].iter().map(String::as_str).collect();
	generations(&machine, &old);
	install(&machine, &old, efi);
	for (link, system) in [("current-system", old[0]), ("booted-system", old[1])] {
		fs::remove_file(machine.path(link)).unwrap();
		symlink(format!("{system}/specialisation/other"), machine.path(link)).unwrap();
	}
	let report = on_partition(
		&machine,
		4096,
		None,
		&[
			"system",
			"boot-space",
			"--store-path",
			&systems[3],
			"--json",
		],
	)
	.failure()
	.json();
	assert_eq!(report["generations"][0]["kept_because"], json!(["running"]));
	assert_eq!(report["generations"][1]["kept_because"], json!(["booted"]));
	assert_eq!(report["remedy"]["delete"], json!([]));
	assert_eq!(report["remedy"]["sufficient"], false);
}

/// The estimate, compared with what the builder of Nixpkgs really does to a
/// partition. Only `bootctl` and `nix-env` are stand-ins.
#[test]
#[ignore = "needs NOXI_NIXPKGS set to a Nixpkgs source tree, python3 and user namespaces"]
fn the_estimate_is_what_the_builder_of_nixpkgs_does() {
	let nixpkgs = std::env::var("NOXI_NIXPKGS").expect("NOXI_NIXPKGS");
	let machine = machine();
	let script = |name: &str, text: &str| {
		let path = machine.path(name);
		machine.write(name, &format!("#!/bin/sh\n{text}\n"));
		fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
		path.to_str().unwrap().to_owned()
	};
	script("stubs/bin/bootctl", "printf '{\"parameters\":{}}\\0'");
	script(
		"stubs/bin/nix-env",
		"cd /nix/var/nix/profiles && ls -d system-*-link | sed 's/system-\\(.*\\)-link/\\1/' | sort -n",
	);
	let boot = machine.path("boot").to_str().unwrap().to_owned();
	machine.write("extra", &"x".repeat(300 * 1024));
	let install = std::env::split_paths(&std::env::var_os("PATH").unwrap())
		.map(|dir| dir.join("install"))
		.find(|program| program.is_file())
		.expect("install");
	let copy = script(
		"copy-extra-files",
		&format!(
			"{install} -Dp \"{}\" \"{boot}/\"'extra.efi'\n{install} -D /dev/null \"{boot}/EFI/nixos/.extra-files/\"'extra.efi'",
			machine.path("extra").display(),
			install = install.display()
		),
	);
	let stubs = machine.path("stubs").to_str().unwrap().to_owned();
	let mut builder = fs::read_to_string(format!(
		"{nixpkgs}/nixos/modules/system/boot/loader/systemd-boot/systemd-boot-builder.py"
	))
	.unwrap();
	let nothing = script("nothing", "exit 0");
	for (name, value) in [
		("efiSysMountPoint", boot.as_str()),
		("bootMountPoint", &boot),
		("nixosDir", "/EFI/nixos"),
		("configurationLimit", "0"),
		("nix", &stubs),
		("systemd", &stubs),
		("copyExtraFiles", &copy),
		("checkMountpoints", &nothing),
		("storeDir", "/nix/store"),
	] {
		builder = builder.replace(&format!("@{name}@"), value);
	}
	machine.write("etc/nixos/builder.py", &builder);
	let systems: Vec<String> = ["a", "b", "c", "d"]
		.iter()
		.map(|name| {
			let installer =
				"systemdBootBuilder (text \"systemd-boot\" (builtins.readFile ./builder.py))";
			let system = match *name {
				"a" | "b" => with_initrd(installer, name),
				_ => with_specialisation(installer, name),
			};
			build(&machine, &system)
		})
		.collect();
	generations(&machine, &[&systems[0], &systems[1]]);

	// The fixture's store and profiles are where the builder expects them,
	// in the namespace only.
	let install = |new: &str, args: &[&str], kib: u32| {
		let program = machine.activation(
			new,
			&format!(
				"mount -t overlay overlay -o 'lowerdir={store}:/nix/store' /nix/store || exit 97\n\
				 mount --bind '{profiles}' /nix/var/nix/profiles || exit 97\n\
				 python3 '{builder}' '{new}' || exit 1\n\
				 stat -f -c '%a %S' '{boot}' > '{free}'",
				store = machine.path("store/nix/store").display(),
				profiles = machine.path("profiles").display(),
				builder = machine.path("etc/nixos/builder.py").display(),
				free = machine.path("free").display(),
			),
		);
		let switch = ["system", "switch", "--store-path", new, "--json"];
		on_partition(&machine, kib, Some(&program), &[&switch[..], args].concat())
	};
	let agrees = |report: &Value| {
		let free = machine.read("free");
		let (blocks, size) = free.trim().split_once(' ').unwrap();
		let free = blocks.parse::<i64>().unwrap() * size.parse::<i64>().unwrap();
		let partition = &report["boot_space"]["partitions"][0];
		assert_eq!(partition["free_after"], free, "{partition}");
		for file in partition["added"].as_array().unwrap() {
			let path = machine.path("boot").join(file["file"].as_str().unwrap());
			assert_eq!(path.metadata().unwrap().len(), file["size"], "{file}");
		}
	};
	// Everything is new, then one generation goes and one comes.
	let report = install(&systems[2], &[], 8192).success().json();
	assert_eq!(
		report["boot_space"]["partitions"][0]["added"]
			.as_array()
			.unwrap()
			.len(),
		6
	);
	agrees(&report);
	fs::remove_file(machine.path("profiles/system-1-link")).unwrap();
	let report = install(&systems[3], &[], 8192).success().json();
	assert_eq!(
		report["boot_space"]["partitions"][0]["removed_size"],
		1300 * 1024
	);
	agrees(&report);

	// The same system again, in the space its estimate says it needs, and in
	// a little less.
	let taken = |report: &Value| {
		let partition = &report["boot_space"]["partitions"][0];
		(partition["total"].as_i64().unwrap() - partition["lowest_free"].as_i64().unwrap()) / 1024
	};
	fs::remove_file(machine.path("profiles/system-2-link")).unwrap();
	let new = {
		let installer =
			"systemdBootBuilder (text \"systemd-boot\" (builtins.readFile ./builder.py))";
		build(&machine, &with_initrd(installer, "e"))
	};
	let boot_space = ["system", "boot-space", "--store-path", &new, "--json"];
	let report = on_partition(&machine, 8192, None, &boot_space)
		.success()
		.json();
	let kib = u32::try_from(taken(&json!({ "boot_space": report }))).unwrap();
	let before = machine.path("saved");
	assert!(
		Command::new("cp")
			.arg("-a")
			.arg(machine.path("boot"))
			.arg(&before)
			.status()
			.unwrap()
			.success()
	);
	install(&new, &[], kib - 4).failure();
	assert_eq!(profile(&machine), "system-4-link");
	let run = install(&new, &["--ignore-boot-space"], kib - 4).failure();
	assert!(run.err.contains("No space left on device"), "{}", run.err);
	fs::remove_dir_all(machine.path("boot")).unwrap();
	fs::rename(&before, machine.path("boot")).unwrap();
	fs::remove_file(machine.path("profiles/system-5-link")).unwrap();
	fs::remove_file(machine.path("profiles/system")).unwrap();
	symlink("system-4-link", machine.path("profiles/system")).unwrap();
	agrees(&install(&new, &[], kib).success().json());
}
