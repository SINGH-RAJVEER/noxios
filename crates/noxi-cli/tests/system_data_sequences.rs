//! Random sequences of what happens to the data of services: they write,
//! systems change with and without noxi, backups are made, restored and
//! undone, and noxi is killed or gets errors at any system call.
//!
//! The model is what the services wrote. Each write adds a line that nothing
//! else has, and a service never removes one, so:
//!
//! - every line that was ever written is on the disk after every step, unless
//!   the user deleted the backup with it;
//! - what noxi says is in place begins with what was in the backup, and what
//!   it says is back begins with what was there;
//! - everything it put aside is named, at the latest by the command that
//!   completes an interrupted one;
//! - a unit that is down is named, and `noxi system recover` knows it;
//! - data is only called compatible when the target reads the version of the
//!   last program that converted it, and those of all that used it since.
//!
//! `NOXI_TEST_SEED` runs one sequence, and prints it. With `NOXI_TEST_LOST`
//! only the first of these is looked at.

mod machine;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use machine::{Machine, Run};
use serde_json::{Value, json};

const STEPS: usize = 34;
/// The schema of each system, and the versions it declares to read.
const SYSTEMS: [(u32, Option<&[u32]>); 4] = [
	(1, None),
	(2, None),
	(3, Some(&[2, 3])),
	(2, Some(&[1, 2, 3])),
];
const UNITS: [&str; 4] = ["ali.service", "ali.socket", "app.service", "web.service"];
/// The files with data, by service. `extra` is only used from version 2 on.
const FILES: [(&str, &str); 4] = [
	("app", "app/db"),
	("app", "app.json"),
	("app", "extra/db"),
	("ali", "ali/db"),
];

struct Random(u64);

impl Random {
	fn below(&mut self, limit: usize) -> usize {
		self.0 ^= self.0 << 13;
		self.0 ^= self.0 >> 7;
		self.0 ^= self.0 << 17;
		usize::try_from(self.0 % limit as u64).unwrap()
	}

	fn one_in(&mut self, number: usize) -> bool {
		self.below(number) == 0
	}

	fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
		&from[self.below(from.len())]
	}
}

fn system(at: usize) -> String {
	let (schema, reads) = SYSTEMS[at];
	let declaration = |service: &str, paths: &[&str], backup: &str| {
		let mut value = json!({
			"version": 1,
			"units": [format!("{service}.service")],
			"paths": paths,
			"schema": schema,
			"backup": backup,
		});
		if let Some(reads) = reads {
			value["reads"] = json!(reads);
		}
		format!(
			"files.\"etc/noxi/data.d/{service}.json\" = builtins.fromJSON ''{}''; ",
			serde_json::to_string(&value.to_string()).unwrap()
		)
	};
	let mut text = "lib.system { ".to_owned();
	for service in ["app", "web", "ali"] {
		let _ = write!(
			text,
			"units.\"{service}.service\" = \"[Service]\\nExecStart=/bin/{service}-{at}\\n\"; "
		);
	}
	text.push_str("units.\"ali.socket\" = \"[Socket]\\nListenStream=/run/ali\\n\"; ");
	let app = ["/var/lib/app", "/var/lib/app.json", "/var/lib/extra"];
	text.push_str(&declaration("app", &app, "schema-change"));
	// The same directory, for another service.
	text.push_str(&declaration("web", &app[..1], "schema-change"));
	text.push_str(&declaration("ali", &["/var/lib/ali"], "always"));
	text + "}"
}

/// What the programs of system `$1` do when they start: write their own
/// version, if they can read what is there or are newer, and otherwise write
/// to it all the same.
const START: &str = r#"#!/bin/sh
cd '@data@' || exit 1
schema=$(echo "@schemas@" | cut -d' ' -f$(($1 + 1)))
for file in app/db app.json extra/db ali/db; do
	[ "$file" = extra/db ] && [ "$schema" = 1 ] && continue
	case $file in */*) mkdir -p "${file%/*}" ;; esac
	n=$(($(cat ../../../lines) + 1))
	echo "$n" > ../../../lines
	has=$(grep -o '^v[0-9]*' "$file" 2> /dev/null | tail -1 | tr -d v)
	kind=x
	[ "${has:-0}" -le "$schema" ] || [ "$1" = 3 ] && kind=v
	# The file is replaced as a whole, so its inode is another one.
	{ cat "$file" 2> /dev/null; echo "$kind$schema line$n"; } > "$file.tmp"
	mv "$file.tmp" "$file"
done
"#;

struct World {
	machine: Machine,
	systems: Vec<String>,
	random: Random,
	log: String,
	/// Every line that must be on the disk.
	lines: BTreeSet<String>,
	/// What noxi put aside and did not name yet.
	unnamed: BTreeSet<String>,
	/// A restoration that was interrupted: what was there before, and what
	/// the backup has.
	open: Option<(Contents, Contents)>,
	/// What was there before the last one.
	before: Option<Contents>,
	/// The newest version a system had so far.
	newest: u32,
	/// The units that were down after the last step.
	down: BTreeSet<String>,
	/// How many lines there were before the last restoration, and whether it
	/// was interrupted: services ran in the middle of it then, and what they
	/// wrote belongs to the data that was replaced. One that was refused
	/// changes nothing about it.
	begun: (usize, bool),
}

/// The files at the paths of an operation; `None` where there is none.
type Contents = BTreeMap<&'static str, Option<String>>;

impl World {
	fn new(seed: u64) -> Self {
		let machine = Machine::new();
		let systems: Vec<String> = (0..SYSTEMS.len())
			.map(|at| machine.build(&system(at)))
			.collect();
		machine.set_running(&systems[0]);
		machine.service_manager(&UNITS);
		machine.write("units/ali.socket.triggers", "ali.service\n");
		machine.write("lines", "0");
		fs::create_dir_all(machine.path("data/var/lib")).unwrap();
		let schemas: Vec<String> = SYSTEMS.iter().map(|(it, _)| it.to_string()).collect();
		machine.write(
			"start.sh",
			&START
				.replace("@data@", machine.path("data/var/lib").to_str().unwrap())
				.replace("@schemas@", &schemas.join(" ")),
		);
		let mut world = World {
			machine,
			systems,
			random: Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1),
			log: format!("seed {seed}\n"),
			lines: BTreeSet::new(),
			unnamed: BTreeSet::new(),
			open: None,
			before: None,
			newest: 1,
			down: BTreeSet::new(),
			begun: (0, false),
		};
		world.starts(0);
		world.activation();
		world
	}

	fn note(&mut self, text: &str) {
		let _ = writeln!(self.log, "{text}");
	}

	#[track_caller]
	fn check(&self, right: bool, what: &str) {
		if std::env::var_os("NOXI_TEST_LOST").is_some() && !what.starts_with("lost") {
			return;
		}
		assert!(
			right,
			"{what}\n{}\n{}\n{}",
			self.log,
			fs::read_to_string(self.machine.path("backups/versions.json")).unwrap_or_default(),
			self.disk()
				.iter()
				.map(|(name, text)| format!("{name}: {}", text.replace('\n', ", ")))
				.collect::<Vec<_>>()
				.join("\n")
		);
	}

	/// The programs of a system start.
	fn starts(&mut self, at: usize) {
		let done = Command::new("sh")
			.arg(self.machine.path("start.sh"))
			.arg(at.to_string())
			.status()
			.unwrap();
		assert!(done.success());
		self.written();
	}

	fn written(&mut self) {
		let lines: Vec<String> = self
			.disk()
			.values()
			.flat_map(|text| text.lines().map(str::to_owned).collect::<Vec<_>>())
			.collect();
		self.lines.extend(lines);
		self.newest = self.newest.max(SYSTEMS[self.running()].0);
	}

	/// The activation program: it starts the programs of the system that the
	/// profile leads to, or that noxi wrote down for a `test`.
	fn activation(&self) {
		let root = self.machine.path("");
		let root = root.to_str().unwrap().trim_end_matches('/');
		let cases: String = self
			.systems
			.iter()
			.enumerate()
			.map(|(at, system)| format!("'{system}') at={at} ;; "))
			.collect();
		self.machine.write(
			"switch-to-configuration",
			&format!(
				"#!/bin/sh\ncd '{root}'\nif [ -e fails ]; then rm fails; exit 1; fi\nif [ \"$1\" = test ]; then to=$(sed -n 's/^  \"to\": \"\\(.*\\)\",*$/\\1/p' snapshots/activation.json); else to=$(readlink \"profiles/$(readlink profiles/system)\"); fi\n[ \"$1\" = boot ] && exit 0\ncase $to in {cases}esac\nln -sfn \"$to\" current-system\n./systemctl stop ali.service ali.socket > /dev/null 2>&1\n./systemctl start ali.socket > /dev/null 2>&1\n./systemctl restart {} > /dev/null 2>&1\nsh start.sh $at\n",
				"app.service web.service ali.service"
			),
		);
		let program = self.machine.path("switch-to-configuration");
		let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
		fs::set_permissions(program, mode).unwrap();
	}

	/// All files with data and copies of it.
	fn disk(&self) -> BTreeMap<String, String> {
		let mut found = BTreeMap::new();
		let mut queue: Vec<PathBuf> = vec![
			self.machine.path("data/var/lib"),
			self.machine.path("backups"),
		];
		while let Some(dir) = queue.pop() {
			for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
				let path = entry.path();
				if path.is_dir() {
					queue.push(path);
				} else if !matches!(path.extension(), Some(it) if it == "json" && path.parent() == Some(&self.machine.path("backups")))
					&& path.file_name().is_some_and(|name| name != "backup.json")
				{
					let name = path.strip_prefix(self.machine.path("")).unwrap();
					let text = fs::read_to_string(&path).unwrap_or_default();
					found.insert(name.to_str().unwrap().to_owned(), text);
				}
			}
		}
		found.retain(|name, _| !name.contains(".tmp-"));
		found
	}

	fn live(&self) -> Contents {
		FILES
			.iter()
			.map(|(_, file)| {
				let path = self.machine.path("data/var/lib").join(file);
				(*file, fs::read_to_string(path).ok())
			})
			.collect()
	}

	/// What noxi has next to the data.
	fn put_aside(&self) -> BTreeSet<String> {
		let names = self.machine.list("data/var/lib").into_iter();
		names.filter(|name| name.contains(".noxi-")).collect()
	}

	fn command(&self, args: &[&str]) -> Command {
		let mut command = self.machine.command();
		command
			.env("NOXI_SYSTEMCTL", self.machine.path("systemctl"))
			.env(
				"NOXI_ACTIVATION_PROGRAM",
				self.machine.path("switch-to-configuration"),
			)
			.env("NOXI_DATA_ROOT", self.machine.path("data"))
			.env("NOXI_BACKUP_DIR", self.machine.path("backups"))
			.args(args);
		command
	}

	/// Run noxi, now and then with a fault at a random system call.
	fn noxi(&mut self, args: &[&str], faults: bool) -> (Run, bool) {
		let mut command = self.command(args);
		let mut fault = String::new();
		if faults && self.random.one_in(2) {
			let nth = 1 + self.random.below(14);
			let call = *self.random.pick(&[
				"renameat2",
				"rename",
				"fsync",
				"renameat2",
				"unlink",
				"mkdir",
			]);
			fault = match self.random.below(6) {
				0 => "inject=renameat2:error=EINVAL".to_owned(),
				1 => format!("inject={call}:error=ENOSPC:when={nth}+"),
				2 => format!("inject={call}:error=ENOSPC:when={nth}"),
				_ => format!("inject={call}:signal=KILL:when={nth}"),
			};
			command = self.machine.traced(
				&command,
				&[
					"-e",
					"trace=renameat2,rename,fsync,unlink,mkdir",
					"-e",
					&fault,
				],
			);
		}
		let run = self.machine.finish(&mut command);
		self.note(&format!(
			"noxi {} [{fault}] -> {:?}\n    {}",
			args.join(" "),
			run.code,
			format!("{}{}", run.out, run.err)
				.lines()
				.filter(|line| ["error", "warning", "note", "the ", "data"]
					.iter()
					.any(|it| line.starts_with(it)))
				.collect::<Vec<_>>()
				.join("\n    ")
		));
		let killed = run.code.is_none_or(|code| code > 128);
		(run, killed)
	}

	/// What holds after every step, whatever it was.
	fn after(&mut self, run: Option<&Run>, killed: bool, aside: &BTreeSet<String>) {
		let was_down = std::mem::take(&mut self.down);
		let there: BTreeSet<String> = self
			.disk()
			.values()
			.flat_map(|text| text.lines().map(str::to_owned).collect::<Vec<_>>())
			.collect();
		let lost: Vec<&String> = self.lines.difference(&there).collect();
		self.check(lost.is_empty(), &format!("lost: {lost:?}"));
		self.lines = there;
		let new: Vec<String> = self.put_aside().difference(aside).cloned().collect();
		self.unnamed.extend(new);
		let text = run.map_or_else(String::new, |run| format!("{}{}", run.out, run.err));
		// Killed with everything done, and nothing said yet.
		if killed && !self.interrupted() && !self.recovering() {
			self.unnamed.clear();
		}
		let now = self.put_aside();
		self.unnamed
			.retain(|name| now.contains(name) && !text.contains(name.as_str()));
		let open = self.interrupted();
		if run.is_some() && !killed && !open {
			self.check(
				self.unnamed.is_empty(),
				&format!("put aside and not named: {:?}", self.unnamed),
			);
		}
		let down: Vec<&str> = UNITS
			.into_iter()
			.filter(|unit| self.machine.unit_state(unit) != "active")
			.collect();
		self.down = down.iter().map(|unit| (*unit).to_owned()).collect();
		if down.is_empty() {
			return;
		}
		let known = self
			.machine
			.finish(&mut self.command(&["system", "recover"]));
		let report = format!("{}{}", known.out, known.err);
		self.check(
			known.code == Some(1),
			&format!("{down:?} are down, and recover says {report}"),
		);
		for unit in down {
			self.check(
				report.contains(unit),
				&format!("recover does not name {unit}: {report}"),
			);
			if run.is_some() && !killed && !was_down.contains(unit) {
				self.check(
					text.contains(unit),
					&format!("{unit} is down without a word"),
				);
			}
		}
	}

	/// Whether a restoration is half way.
	fn interrupted(&self) -> bool {
		let path = self.machine.path("backups/restore.json");
		fs::read(path)
			.ok()
			.and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
			.is_some_and(|journal| journal["done"] == false)
	}

	fn count(&self) -> usize {
		self.machine.read("lines").trim().parse().unwrap()
	}

	/// The last restoration that is done.
	fn done(&self) -> Option<Value> {
		let bytes = fs::read(self.machine.path("backups/restore.json")).ok()?;
		let journal: Value = serde_json::from_slice(&bytes).ok()?;
		(journal["done"] == true).then(|| journal["id"].clone())
	}

	fn backups(&self) -> Vec<String> {
		let names = self.machine.list("backups").into_iter();
		names.filter(|name| name.starts_with('2')).collect()
	}

	/// What a backup has, for its services among `only`.
	fn content(&self, id: &str, only: Option<&str>) -> Contents {
		let text = self.machine.read(&format!("backups/{id}/backup.json"));
		let backup: Value = serde_json::from_str(&text).unwrap();
		let mut found = Contents::new();
		for (name, service) in backup["services"].as_object().unwrap() {
			if only.is_some_and(|only| only != name) {
				continue;
			}
			for path in service["paths"].as_array().unwrap() {
				let of = path["path"]
					.as_str()
					.unwrap()
					.trim_start_matches("/var/lib/");
				let (_, file) = FILES
					.into_iter()
					.find(|(_, file)| file.split('/').next() == Some(of))
					.unwrap();
				let copy = path["copy"].as_str().map(|copy| {
					let inner = file.split_once('/').map_or("", |(_, inner)| inner);
					let path = self
						.machine
						.path(&format!("backups/{id}/{copy}"))
						.join(inner);
					fs::read_to_string(if inner.is_empty() {
						self.machine.path(&format!("backups/{id}/{copy}"))
					} else {
						path
					})
					.unwrap()
				});
				found.insert(file, copy);
			}
		}
		found
	}

	/// The live data goes on from `from`.
	fn goes_on_from(&self, from: &Contents, what: &str) {
		let live = self.live();
		for (file, text) in from {
			let right = match (text, &live[file]) {
				(Some(text), Some(live)) => live.starts_with(text.as_str()),
				(None, None) => true,
				// A service made it since, where services ran in between.
				(None, Some(live)) => {
					(self.begun.1 || what.contains("rolled"))
						&& live.lines().all(|line| {
							let number = line.rsplit_once("line").unwrap().1;
							number.parse::<usize>().unwrap() > self.begun.0
						})
				}
				(Some(_), None) => false,
			};
			self.check(
				right,
				&format!("{what}: {file} is {:?}, not {text:?}", live[file]),
			);
		}
	}

	fn generations(&self) -> Vec<(usize, usize)> {
		self.machine
			.list("profiles")
			.iter()
			.filter_map(|name| {
				let number = name.strip_prefix("system-")?.strip_suffix("-link")?;
				let to = fs::read_link(self.machine.path("profiles").join(name)).unwrap();
				let at = self
					.systems
					.iter()
					.position(|it| Some(it.as_str()) == to.to_str())?;
				Some((number.parse().ok()?, at))
			})
			.collect()
	}

	/// A system starts that nothing told noxi.
	fn without_noxi(&mut self, at: usize, reboot: bool) {
		self.machine.started_with(&self.systems[at].clone());
		if reboot {
			for unit in UNITS {
				let number = 1000 + self.random.below(100_000);
				self.machine
					.write(&format!("units/{unit}"), &format!("active {number}\n"));
			}
			let path = self.machine.path("snapshots/activation.json");
			if let Ok(text) = fs::read_to_string(&path) {
				let mut record: Value = serde_json::from_str(&text).unwrap();
				record["process"]["boot"] = json!("another");
				fs::write(path, record.to_string()).unwrap();
			}
		}
		self.starts(at);
	}

	/// Complete what was interrupted, one way or the other.
	fn complete(&mut self) {
		self.begun.1 = true;
		for attempt in 0..6 {
			let aside = self.put_aside();
			let was_open = self.interrupted();
			let back = was_open && (attempt > 2 || self.random.one_in(2));
			let args: &[&str] = if back {
				&["system", "data", "undo", "--any-version"]
			} else {
				&["system", "recover", "--retry"]
			};
			let (run, killed) = self.noxi(args, attempt < 2);
			let text = format!("{}{}", run.out, run.err);
			self.after(Some(&run), killed, &aside);
			if killed || self.interrupted() {
				if self.random.one_in(2) {
					let at = self.running();
					self.note("reboot");
					self.without_noxi(at, true);
				}
				continue;
			}
			if let (true, Some((before, backup))) = (was_open, self.open.take()) {
				if text.contains("is in place") {
					self.goes_on_from(&backup, "it said that the backup is in place");
					self.before = Some(before);
				} else {
					self.goes_on_from(&before, "it said that the data is back");
					self.before = None;
				}
			}
			let left = self
				.machine
				.finish(&mut self.command(&["system", "recover", "--json"]));
			let data = &left.json()["data"];
			if data.is_null() {
				return;
			}
		}
		self.check(false, "it cannot be completed");
	}

	fn running(&self) -> usize {
		let link = fs::read_link(self.machine.path("current-system")).unwrap();
		self.systems
			.iter()
			.position(|it| Some(it.as_str()) == link.to_str())
			.unwrap()
	}

	/// The version the last program wrote that knew the data, and those of
	/// other programs that used it since.
	fn truth(&self, service: &str) -> Vec<u32> {
		let file = if service == "ali" { "ali/db" } else { "app/db" };
		let mut found = Vec::new();
		for line in self.live()[file].as_deref().unwrap_or_default().lines() {
			if line.starts_with('v') {
				found.clear();
			}
			found.push(line[1..2].parse().unwrap());
		}
		found
	}

	fn compatible_is_true(&mut self) {
		let generations = self.generations();
		let (number, at) = *self.random.pick(&generations);
		let number = number.to_string();
		let run = self
			.machine
			.finish(&mut self.command(&["system", "data", "check", "--json", "--to", &number]));
		if run.out.is_empty() {
			return;
		}
		let (schema, reads) = SYSTEMS[at];
		for service in run.json()["services"].as_array().unwrap() {
			let name = service["service"].as_str().unwrap();
			let versions = self.truth(name);
			let read = versions.iter().all(|version| {
				*version == schema || reads.is_some_and(|reads| reads.contains(version))
			});
			if service["verdict"] == "compatible" {
				self.check(
					read,
					&format!(
						"{name} has versions {versions:?}, and is called compatible with generation {number}: {service}"
					),
				);
			}
		}
	}

	fn step(&mut self) {
		let aside = self.put_aside();
		let before = self.live();
		match self.random.below(16) {
			0..=2 => {
				let at = self.running();
				self.note("the services write");
				self.starts(at);
				self.after(None, false, &aside);
			}
			3 | 4 => {
				let mut args = vec!["system", "data", "backup"];
				args.extend([&[][..], &["app"], &["ali"], &["web"]][self.random.below(4)]);
				let (run, killed) = self.noxi(&args, true);
				self.after(Some(&run), killed, &aside);
				self.check(self.live() == before, "a backup changed the data");
			}
			5..=7 => self.restore(&aside, &before),
			8 | 9 => {
				let done = fs::exists(self.machine.path("backups/restore.json")).unwrap();
				if self.random.one_in(3) {
					// Something starts a service in the middle of it.
					self.machine.write(
						"units/onshow.sh",
						"./../systemctl start ali.service web.service\n",
					);
					let after = 1 + self.random.below(7);
					self.machine.write("units/onshow", &after.to_string());
				}
				let (run, killed) = self.noxi(&["system", "data", "undo", "--any-version"], true);
				let _ = fs::remove_file(self.machine.path("units/onshow"));
				self.after(Some(&run), killed, &aside);
				if run.code == Some(0) {
					self.check(done, "there was nothing to undo");
					if let Some(before) = self.before.take() {
						self.goes_on_from(&before, "undone");
					}
				} else if !killed
					&& !self.interrupted()
					&& done
					&& run.err.contains("nothing was changed")
				{
					self.check(self.live() == before, "it said that nothing was changed");
				}
				if self.interrupted() {
					self.open = self.before.take().map(|it| (it, Contents::new()));
				} else if self.done().is_none() {
					self.before = None;
				}
			}
			10 | 11 => self.switch(&aside),
			12 | 13 => self.rollback(&aside, &before),
			14 => {
				let at = if self.random.one_in(2) {
					self.random.pick(&self.generations().clone()).1
				} else {
					self.running()
				};
				let reboot = self.random.one_in(2);
				self.note(&format!(
					"system {at} starts without noxi, reboot: {reboot}"
				));
				self.without_noxi(at, reboot);
				self.after(None, false, &aside);
			}
			_ => {
				let Some(id) = self.backups().first().cloned() else {
					return;
				};
				let (_, killed) = self.noxi(&["system", "data", "delete", &id], false);
				assert!(!killed);
				self.lines.clear();
				self.written();
			}
		}
		if self.interrupted() || self.recovering() {
			if self.random.one_in(2) {
				let at = self.running();
				self.note("reboot");
				self.without_noxi(at, true);
			}
			self.complete();
		}
		self.compatible_is_true();
	}

	/// Whether units or an incomplete copy were left.
	fn recovering(&self) -> bool {
		fs::exists(self.machine.path("backups/stopped.json")).unwrap()
	}

	fn restore(&mut self, aside: &BTreeSet<String>, before: &Contents) {
		let backups = self.backups();
		if backups.is_empty() {
			return;
		}
		let id = self.random.pick(&backups).clone();
		let text = self.machine.read(&format!("backups/{id}/backup.json"));
		let has: Value = serde_json::from_str(&text).unwrap();
		let names: Vec<String> = has["services"]
			.as_object()
			.unwrap()
			.keys()
			.cloned()
			.collect();
		let only = self
			.random
			.one_in(3)
			.then(|| self.random.pick(&names).clone());
		let mut args = vec!["system", "data", "restore", &id];
		args.extend(only.as_deref());
		if self.random.one_in(2) {
			args.push("--any-version");
		}
		let backup = self.content(&id, only.as_deref());
		let begun = (self.count(), false);
		let last = self.done();
		let (run, killed) = self.noxi(&args, true);
		self.after(Some(&run), killed, aside);
		let mine: Contents = before
			.iter()
			.filter(|(file, _)| backup.contains_key(*file))
			.map(|(file, text)| (*file, text.clone()))
			.collect();
		if run.code == Some(0) || run.err.contains("is in place") {
			self.begun = begun;
			self.goes_on_from(&backup, "restored");
			self.before = Some(mine);
		} else if self.interrupted() {
			self.begun = begun;
			self.open = Some((mine, backup));
		} else if killed && self.done() != last {
			// It was all done but for saying so.
			self.begun = begun;
			self.before = Some(mine);
		} else if !killed {
			self.check(
				self.live() == *before,
				"a restoration that failed changed the data",
			);
		}
	}

	fn switch(&mut self, aside: &BTreeSet<String>) {
		// A version is not newer than one that was never there.
		let newest = self.newest;
		let known: Vec<usize> = (0..SYSTEMS.len())
			.filter(|at| SYSTEMS[*at].0 <= newest + 1)
			.collect();
		let at = *self.random.pick(&known);
		let closure = self.systems[at].clone();
		let action = *self.random.pick(&["switch", "switch", "test"]);
		if self.random.one_in(6) {
			self.machine.write("fails", "");
		}
		let (run, killed) = self.noxi(&["system", action, "--store-path", &closure], true);
		let _ = fs::remove_file(self.machine.path("fails"));
		self.written();
		self.after(Some(&run), killed, aside);
	}

	fn rollback(&mut self, aside: &BTreeSet<String>, before: &Contents) {
		let generations = self.generations();
		let to = self.random.pick(&generations).0.to_string();
		let mut args = vec!["system", "rollback", "--to", &to];
		let restores = self.random.below(3) < 2;
		args.push(if restores {
			"--restore-data"
		} else {
			"--keep-data"
		});
		if self.random.one_in(5) {
			self.machine.write("fails", "");
		}
		let begun = (self.count(), false);
		let last = self.done();
		let (run, killed) = self.noxi(&args, true);
		let _ = fs::remove_file(self.machine.path("fails"));
		self.written();
		self.after(Some(&run), killed, aside);
		let taken = self.taken(&run);
		let mine: Contents = before
			.iter()
			.filter(|(file, _)| taken.contains_key(*file))
			.map(|(file, text)| (*file, text.clone()))
			.collect();
		if self.interrupted() {
			self.begun = begun;
			self.open = Some((mine, taken));
		} else if killed && self.done() != last {
			self.begun = begun;
			self.before = Some(mine);
		} else if run.err.contains("is in place") {
			self.begun = begun;
			self.goes_on_from(&taken, "rolled back");
			self.before = Some(mine);
		} else if run.err.contains("put back") || run.err.contains("as it was") {
			self.goes_on_from(&mine, "put back");
		}
	}

	/// What a rollback says that it restores.
	fn taken(&self, run: &Run) -> Contents {
		let mut found = Contents::new();
		let Some(line) = run
			.err
			.lines()
			.find_map(|line| line.strip_prefix("note: restoring the data of "))
		else {
			return found;
		};
		for part in line.split(", and of ") {
			let (names, id) = part.split_once(" from backup ").unwrap();
			for name in names.split(", ") {
				found.extend(self.content(id, Some(name)));
			}
		}
		found
	}
}

fn sequence(seed: u64) {
	let mut world = World::new(seed);
	for step in 0..STEPS {
		world.note(&format!("-- {step}"));
		world.step();
	}
	if std::env::var_os("NOXI_TEST_SEED").is_some() {
		eprintln!("{}", world.log);
	}
}

/// Three sequences for each of them, which run side by side.
fn shard(number: u64) {
	if let Some(seed) = std::env::var_os("NOXI_TEST_SEED") {
		if number == 0 {
			sequence(seed.to_str().unwrap().parse().unwrap());
		}
		return;
	}
	for seed in 0..3 {
		sequence(number * 3 + seed + 1);
	}
}

macro_rules! shards {
	($($name:ident $number:literal)*) => {
		$(
			#[test]
			fn $name() {
				shard($number);
			}
		)*
	};
}

shards! {
	no_version_is_lost_0 0
	no_version_is_lost_1 1
	no_version_is_lost_2 2
	no_version_is_lost_3 3
	no_version_is_lost_4 4
	no_version_is_lost_5 5
	no_version_is_lost_6 6
	no_version_is_lost_7 7
}
