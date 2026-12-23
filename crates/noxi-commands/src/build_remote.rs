//! `nix __build-remote`, CppNix 2.35.2's build hook (`build-remote.cc`):
//! find a machine for each derivation the worker offers, and build the one
//! it accepts there.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

use nix_compat::log::logger::{self, Activity};
use nix_compat::log::{ActivityType, VerbosityLevel};
use nix_compat::nixcpp::machines::Machine;
use nix_compat::nixcpp::settings::Settings;
use nix_compat::nixcpp::store_reference::{StoreReference, Variant};
use nix_compat::store_path::StorePath;
use noxi_build::backend::LocalBackend;
use noxi_build::settings::BuildSettings;
use noxi_daemon::peer::{Peer, basic_derivation};
use noxi_daemon::ssh::close_on_exec;
use noxi_daemon::wire::Reader;
use noxi_store::build_derivation::OutputFeatures;
use noxi_store::lock::{LockType, lock_file, open_lock_file};
use noxi_store::{Realisation, Store, ValidPathInfo};

use crate::builder_pool::{self, Occupant, Pool};
use crate::cli::Failure;
use crate::machine;

/// Where the hook's parent reads the builder's output, and the other end of
/// that pipe, from which messages of a failed `ssh` are read back.
const BUILDER_OUT: i32 = 4;
const BUILDER_OUT_READ: i32 = 5;

/// The store the worker builds for.
enum Primary {
	Local(Box<LocalBackend>),
	Other(Rc<dyn Store>),
}

impl Primary {
	fn store(&self) -> &dyn Store {
		match self {
			Primary::Local(store) => store.as_ref(),
			Primary::Other(store) => store.as_ref(),
		}
	}
}

/// What noxi's builder pool, if `noxi builders` set one up, changes in the
/// choice of a machine for one derivation.
struct Plan {
	/// The derivation's name, under which builds are measured.
	name: String,
	/// The machines left out, by index, with a message that says why.
	skipped: BTreeMap<usize, String>,
	/// Under the cost policy, for a derivation that was built before: the
	/// seconds it is expected to take on each machine, and the history.
	costs: Option<(Vec<f64>, builder_pool::History)>,
	/// The memory builds may use on each machine, where it is limited.
	limits: Vec<Option<u64>>,
	/// The memory the derivation needed in earlier local builds.
	measured: Option<u64>,
	/// Whether some machine in question has room for the build when it is
	/// idle. If none has, an idle one takes it all the same.
	fits_somewhere: bool,
}

/// The least number of seconds worth waiting for a busy machine.
const WORTH_WAITING: f64 = 10.0;

/// The memory a build is counted with.
fn need(measured: Option<u64>) -> u64 {
	measured.unwrap_or(noxi_build::adaptive::UNMEASURED)
}

fn escape_uri(uri: &str) -> String {
	uri.replace('/', "_")
}

fn message(error: impl std::fmt::Display) -> Failure {
	Failure::Error(error.to_string())
}

/// `printError`.
fn print(level: VerbosityLevel, text: &str) {
	logger::log(level, text);
}

fn reply(text: &str) {
	let _ = io::stderr()
		.lock()
		.write_all(format!("{text}\n").as_bytes());
}

fn activity(text: String) -> Activity {
	Activity::new(
		VerbosityLevel::Talkative,
		ActivityType::Unknown,
		text,
		vec![],
		0,
	)
}

/// A request to build one derivation.
struct Request {
	willing: bool,
	system: String,
	drv_path: StorePath,
	features: BTreeSet<String>,
}

struct Hook {
	settings: Settings,
	/// `max-jobs` as the worker has it.
	max_jobs: u64,
	build: BuildSettings,
	store: Primary,
	current_load: PathBuf,
	/// The state directory of the store, which holds noxi's builder pool.
	state_dir: PathBuf,
	machines: Vec<(Machine, bool)>,
	/// The pool's state cannot be used, and a warning said so.
	pool_unusable: bool,
}

pub fn main(mut settings: Settings, args: Vec<String>) -> Result<ExitCode, Failure> {
	logger::set_log_format(logger::LogFormat::InternalJson);
	// No passphrase or host key popups from `ssh`.
	// SAFETY: the command's other thread only waits for this one.
	unsafe {
		std::env::remove_var("DISPLAY");
		std::env::remove_var("SSH_ASKPASS");
	}
	let args = match args.split_first() {
		Some((first, rest)) if first == "__build-remote" => rest,
		_ => &args[..],
	};
	let [verbosity] = args else {
		return Err(Failure::Usage("called without required arguments".into()));
	};
	nix_compat::log::set_verbosity(
		verbosity
			.parse()
			.map_err(|_| Failure::Error("stoll".into()))?,
	);
	// Only `ssh` is meant to have them.
	close_on_exec(BUILDER_OUT);
	close_on_exec(BUILDER_OUT_READ);

	let mut source = Reader::new(io::BufReader::new(io::stdin().lock()));
	while source.read_int().map_err(message)? != 0 {
		let name = source.read_string().map_err(message)?;
		let value = source.read_string().map_err(message)?;
		settings
			.set(&name, &value)
			.map_err(|e| Failure::Error(e.to_string()))?;
	}
	let max_jobs = BuildSettings::from_settings(&settings).max_build_jobs;
	// A machine that is a local store builds in this process.
	settings
		.set("max-jobs", "1")
		.map_err(|e| Failure::Error(e.to_string()))?;

	let uri = crate::store::store_uri(None, &settings);
	let cwd = std::env::current_dir()?;
	let reference = parse_reference(&uri, &cwd)?;
	// The store is opened as the commands open it, so any local store type
	// works, as CppNix's `openStore` does.
	let local = match crate::store::resolves_to_local(&uri) {
		Ok(true) => Some(machine::backend(&uri, &reference, &settings)?),
		_ => machine::local(&reference, &settings).ok().flatten(),
	};
	let (store, state_dir) = match local {
		Some(store) => {
			let state_dir = store.store.config().state_dir.clone();
			(Primary::Local(Box::new(store)), state_dir)
		}
		None => {
			let opened = crate::store::open(&uri, &settings)?
				.ok_or_else(|| Failure::Error(format!("cannot open store '{uri}'")))?;
			(
				Primary::Other(opened.store),
				noxi_store::LocalStoreConfig::system().state_dir,
			)
		}
	};
	let build = BuildSettings::from_settings(&settings);
	let mut warnings = Vec::new();
	let machines = Machine::parse_config(
		&BTreeSet::from([build.system.clone()]),
		settings.get("builders").unwrap_or_default(),
		&cwd,
		&mut warnings,
	)
	.map_err(|e| match e {
		nix_compat::nixcpp::machines::Error::Usage(text) => Failure::Usage(text),
		e => message(e),
	})?;
	for warning in warnings {
		logger::warn(&warning);
	}
	print(
		VerbosityLevel::Debug,
		&format!("got {} remote builders", machines.len()),
	);
	if machines.is_empty() {
		reply("# decline-permanently");
		return Ok(ExitCode::SUCCESS);
	}
	let mut hook = Hook {
		settings,
		max_jobs,
		build,
		store,
		current_load: state_dir.join("current-load"),
		state_dir,
		machines: machines.into_iter().map(|m| (m, true)).collect(),
		pool_unusable: false,
	};
	loop {
		match source.read_string() {
			Ok(request) if request == "try" => {}
			Ok(_) | Err(noxi_daemon::Error::EndOfFile) => return Ok(ExitCode::SUCCESS),
			Err(error) => return Err(message(error)),
		}
		let request = Request {
			willing: source.read_int().map_err(message)? != 0,
			system: source.read_string().map_err(message)?,
			drv_path: source.read_store_path().map_err(message)?,
			features: source
				.read_strings()
				.map_err(message)?
				.into_iter()
				.collect(),
		};
		if let Some((index, peer, _slot)) = hook.find_machine(&request)? {
			let started = Instant::now();
			let result = hook.build_on(index, peer.as_ref(), &request.drv_path, &mut source);
			builder_pool::record_build(
				&hook.state_dir,
				&hook.machines[index].0.store_uri.render(true),
				&noxi_build::adaptive::derivation_name(&request.drv_path),
				started.elapsed().as_secs_f64(),
				result.is_ok(),
			);
			return result;
		}
	}
}

/// Whether `machine` can build the derivation of `request`.
fn builds(machine: &Machine, request: &Request) -> bool {
	machine.system_supported(&request.system)
		&& machine.all_supported(&request.features)
		&& machine.mandatory_met(&request.features)
}

fn parse_reference(uri: &str, cwd: &Path) -> Result<StoreReference, Failure> {
	StoreReference::parse(uri, &Default::default(), cwd, &mut Vec::new()).map_err(message)
}

/// `drainFD` of a descriptor without blocking, then `chomp`.
fn drain_available(fd: i32) -> String {
	let mut out = Vec::new();
	// SAFETY: the descriptor was given to this process; its flags are only
	// changed for this process's copy of the pipe end. It stays open.
	let mut file = std::mem::ManuallyDrop::new(unsafe {
		let flags = libc::fcntl(fd, libc::F_GETFL);
		if flags == -1 {
			return String::new();
		}
		libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
		File::from_raw_fd(fd)
	});
	let mut chunk = [0; 4096];
	while let Ok(n) = file.read(&mut chunk) {
		if n == 0 {
			break;
		}
		out.extend(&chunk[..n]);
	}
	String::from_utf8_lossy(out.trim_ascii_end()).into_owned()
}

impl Hook {
	/// The builder pool, if there is one that can be used.
	fn pool(&mut self) -> Option<Pool> {
		match Pool::load(&self.state_dir) {
			Ok(pool) => pool,
			Err(error) => {
				if !std::mem::replace(&mut self.pool_unusable, true) {
					logger::warn(&format!(
						"ignoring the builder pool, so drained machines may get builds: {error}"
					));
				}
				None
			}
		}
	}

	/// What `pool` changes for `request`.
	fn plan(&self, pool: &Pool, request: &Request, could_build_locally: bool) -> Plan {
		let name = noxi_build::adaptive::derivation_name(&request.drv_path);
		let now = builder_pool::now();
		let mut skipped = BTreeMap::new();
		let mut suitable = Vec::new();
		let mut unreachable = Vec::new();
		let uris: Vec<String> = self
			.machines
			.iter()
			.map(|(machine, _)| machine.store_uri.render(true))
			.collect();
		for (index, uri) in uris.iter().enumerate() {
			let (machine, enabled) = &self.machines[index];
			if !*enabled || !builds(machine, request) {
				continue;
			}
			let state = pool.machine(uri);
			if state.drained {
				skipped.insert(
					index,
					format!(
						"noxi: '{uri}' is drained; 'noxi builders undrain {uri}' gives it builds again"
					),
				);
			} else if pool.policy == builder_pool::Policy::Cost
				&& let Some(left) = state.backoff(now)
			{
				unreachable.push((index, left, state.error));
			} else {
				suitable.push(index);
			}
		}
		// A machine that could not be reached is the last choice, but it is
		// one: without it this build could only fail.
		if suitable.is_empty() && !could_build_locally {
			suitable.extend(unreachable.iter().map(|(index, ..)| *index));
		} else {
			for (index, left, error) in unreachable {
				skipped.insert(
					index,
					format!(
						"noxi: '{}' could not be reached ({}); other builds do without it for {left} s, or until 'noxi builders probe' reaches it",
						uris[index],
						error.as_deref().unwrap_or("unknown error")
					),
				);
			}
		}
		let costs = (pool.policy == builder_pool::Policy::Cost)
			.then(|| {
				let machines: Vec<(String, f32)> = uris
					.iter()
					.cloned()
					.zip(self.machines.iter().map(|(m, _)| m.speed_factor))
					.collect();
				let history = builder_pool::History::load(&self.state_dir);
				Some((history.estimates(&machines, &name)?, history))
			})
			.flatten();
		let limits: Vec<Option<u64>> = uris.iter().map(|uri| pool.machine(uri).memory).collect();
		let measured = limits
			.iter()
			.any(Option::is_some)
			.then(|| noxi_build::adaptive::History::load(&self.state_dir).estimate(&name))
			.flatten();
		Plan {
			name,
			skipped,
			costs,
			fits_somewhere: suitable.iter().any(|index| {
				self.machines[*index].0.max_jobs > 0
					&& limits[*index].is_none_or(|limit| limit >= need(measured))
			}),
			limits,
			measured,
		}
	}

	/// Whether to wait for a busy machine rather than build on the free
	/// machine `free`: the expected ends of the builds that run there say
	/// that it would finish the build in less than half the time, counting
	/// what was already waited, which also bounds the wait. `busy` are the
	/// machines without room and what they run.
	fn worth_waiting(
		&self,
		plan: &Plan,
		drv_path: &StorePath,
		free: usize,
		busy: &[(usize, Vec<Occupant>)],
	) -> bool {
		let Some((estimates, history)) = &plan.costs else {
			return false;
		};
		let uri = |index: usize| self.machines[index].0.store_uri.render(true);
		let now = builder_pool::now();
		let here = estimates[free];
		let soonest = busy
			.iter()
			.filter(|(index, _)| uri(*index) != uri(free))
			.filter_map(|(index, occupants)| {
				let used: u64 = occupants
					.iter()
					.fold(0, |sum, o| need(o.memory).saturating_add(sum));
				let left = occupants
					.iter()
					.filter(|occupant| {
						plan.limits[*index].is_none_or(|limit| {
							(used - need(occupant.memory)).saturating_add(need(plan.measured))
								<= limit
						})
					})
					.filter_map(|occupant| {
						let mean = history.mean(&uri(*index), occupant.name.as_deref()?)?;
						let left = mean - now.saturating_sub(occupant.started) as f64;
						// One that takes longer than before may take any time.
						(left > 0.0).then_some(left)
					})
					.reduce(f64::min)?;
				Some((*index, left + estimates[*index]))
			})
			.min_by(|(_, a), (_, b)| a.total_cmp(b));
		let Some((index, there)) = soonest else {
			return false;
		};
		let worth = |waited: f64| {
			let there = waited + there;
			there * 2.0 <= here && here - there >= WORTH_WAITING
		};
		if !worth(0.0) {
			return false;
		}
		let drv = drv_path.to_absolute_path();
		let interval = self.settings.get_int("build-poll-interval", 5).max(1) as u64;
		// Without a record of when the wait began there would be no bound.
		let Some(waited) = builder_pool::waited(&self.state_dir, &drv, 60 + 4 * interval) else {
			return false;
		};
		if !worth(waited as f64) {
			return false;
		}
		if waited == 0 {
			print(
				VerbosityLevel::Info,
				&format!(
					"noxi: '{drv}' waits for the busy machine '{}', where it is expected to end in {there:.0} s, against {here:.0} s on '{}'",
					uri(index),
					uri(free)
				),
			);
		}
		true
	}

	/// Answer a request. An accepted one returns the machine, its store and
	/// the lock on its build slot.
	fn find_machine(
		&mut self,
		request: &Request,
	) -> Result<Option<(usize, Box<dyn Peer>, File)>, Failure> {
		let experimental = self.settings.experimental_features();
		let available = |feature: &String| {
			self.build.system_features.contains(feature)
				|| matches!(feature.as_str(), "ca-derivations" | "recursive-nix")
					&& experimental.contains(feature.as_str())
		};
		let could_build_locally = self.max_jobs > 0
			&& self.build.can_build_platform(&request.system)
			&& request.features.iter().all(available);
		let can_build_locally = request.willing && could_build_locally;
		let _ = std::fs::create_dir(&self.current_load);
		loop {
			let main_lock = open_lock(&self.current_load.join("main-lock"))?;
			lock_file(&main_lock, LockType::Write, true)?;
			let plan = self
				.pool()
				.map(|pool| self.plan(&pool, request, could_build_locally));
			let mut busy = Vec::new();
			let mut right_type = false;
			let mut best: Option<(usize, f32, (u32, File))> = None;
			for (index, (machine, enabled)) in self.machines.iter().enumerate() {
				let uri = machine.store_uri.render(true);
				print(
					VerbosityLevel::Debug,
					&format!("considering building on remote machine '{uri}'"),
				);
				if !*enabled || !builds(machine, request) {
					continue;
				}
				if let Some(plan) = &plan
					&& plan.skipped.contains_key(&index)
				{
					continue;
				}
				right_type = true;
				let mut free = None;
				let mut load = 0u64;
				let mut occupants = Vec::new();
				for slot in 0..machine.max_jobs {
					let name = builder_pool::slot_name(&uri, slot);
					let lock = open_lock(&self.current_load.join(&name))?;
					if !lock_file(&lock, LockType::Write, false)? {
						load += 1;
						if plan.is_some() {
							occupants.push(builder_pool::occupant(&self.state_dir, &name, &lock));
						}
					} else if free.is_none() {
						free = Some((slot, lock));
					}
				}
				// Memory the pool sets aside for builds there. An idle machine
				// always has room, unless the build fits on another one.
				let room = plan.as_ref().is_none_or(|plan| {
					plan.limits[index].is_none_or(|limit| {
						let used = occupants
							.iter()
							.fold(0, |sum: u64, o| sum.saturating_add(need(o.memory)));
						used.saturating_add(need(plan.measured)) <= limit
							|| occupants.is_empty() && !plan.fits_somewhere
					})
				});
				let Some(free) = free.filter(|_| room) else {
					busy.push((index, occupants));
					continue;
				};
				let load = load as f32;
				let better = best.as_ref().is_none_or(|(best, best_load, _)| {
					// The cost policy: the estimated duration, longer while
					// the machine's other slots are busy. A derivation that
					// was never built is placed as CppNix does.
					if let Some(Plan {
						costs: Some((estimates, _)),
						..
					}) = &plan
					{
						let finish = |index: usize, load: f32| {
							let slots = f64::from(self.machines[index].0.max_jobs.max(1));
							estimates[index] * (1.0 + f64::from(load) / slots)
						};
						let (mine, theirs) = (finish(index, load), finish(*best, *best_load));
						return mine < theirs || mine == theirs && load < *best_load;
					}
					let speed = machine.speed_factor;
					let best_speed = self.machines[*best].0.speed_factor;
					let (relative, best_relative) = (load / speed, best_load / best_speed);
					relative < best_relative
						|| relative == best_relative
							&& (speed > best_speed || speed == best_speed && load < *best_load)
				});
				if better {
					best = Some((index, load, free));
				}
			}
			let Some((index, _, slot)) = best else {
				if right_type && !can_build_locally {
					reply("# postpone");
				} else {
					print(
						if could_build_locally {
							VerbosityLevel::Chatty
						} else {
							VerbosityLevel::Warn
						},
						&self.no_machine(request),
					);
					for note in plan.iter().flat_map(|plan| plan.skipped.values()) {
						print(
							if could_build_locally {
								VerbosityLevel::Chatty
							} else {
								VerbosityLevel::Warn
							},
							note,
						);
					}
					reply("# decline");
				}
				return Ok(None);
			};
			let (number, slot) = slot;
			if let Some(plan) = &plan
				&& self.worth_waiting(plan, &request.drv_path, index, &busy)
			{
				reply("# postpone");
				return Ok(None);
			}
			let _ = slot.set_modified(SystemTime::now());
			if let Some(plan) = &plan {
				builder_pool::record_occupant(
					&self.state_dir,
					&builder_pool::slot_name(
						&self.machines[index].0.store_uri.render(true),
						number,
					),
					&slot,
					&plan.name,
					plan.measured,
				);
			}
			drop(main_lock);
			let machine = &self.machines[index].0;
			let uri = machine.store_uri.render(true);
			let connecting = Instant::now();
			let connected = {
				let _act = activity(format!("connecting to '{uri}'"));
				machine::open(&machine::complete_reference(machine), &self.settings)
					.and_then(|peer| peer.connect().map(|()| peer).map_err(|e| e.to_string()))
			};
			match connected {
				Ok(peer) => {
					builder_pool::record_connection(
						&self.state_dir,
						&uri,
						Ok(connecting.elapsed()),
					);
					return Ok(Some((index, peer, slot)));
				}
				Err(error) => {
					let said = drain_available(BUILDER_OUT_READ);
					let said = if said.is_empty() {
						said
					} else {
						format!(": {said}")
					};
					print(
						VerbosityLevel::Error,
						&format!("cannot build on '{uri}': error: {error}{said}"),
					);
					// An interrupted connection says nothing about the machine.
					if plan.is_some() && !builder_pool::interrupted_meanwhile() {
						builder_pool::record_connection(
							&self.state_dir,
							&uri,
							Err(&format!("{error}{said}")),
						);
					}
					self.machines[index].1 = false;
				}
			}
		}
	}

	fn no_machine(&self, request: &Request) -> String {
		let join = |set: &BTreeSet<String>| set.iter().cloned().collect::<Vec<_>>().join(", ");
		let mut text = format!(
			"Failed to find a machine for remote build!\nderivation: {}\nrequired (system, features): ({}, [{}])\n{} available machines:\n(systems, maxjobs, supportedFeatures, mandatoryFeatures)",
			request.drv_path,
			request.system,
			join(&request.features),
			self.machines.len()
		);
		for (machine, _) in &self.machines {
			text += &format!(
				"\n([{}], {}, [{}], [{}])",
				join(&machine.system_types),
				machine.max_jobs,
				join(&machine.supported_features),
				join(&machine.mandatory_features)
			);
		}
		text
	}

	fn build_on(
		&self,
		index: usize,
		peer: &dyn Peer,
		drv_path: &StorePath,
		source: &mut Reader<impl Read>,
	) -> Result<ExitCode, Failure> {
		// SAFETY: nothing else in this process uses the descriptor.
		unsafe { libc::close(BUILDER_OUT_READ) };
		let machine = &self.machines[index].0;
		let uri = machine.store_uri.render(true);
		reply(&format!("# accept\n{uri}"));
		let inputs = source.read_store_paths().map_err(message)?;
		let wanted = source.read_strings().map_err(message)?;
		let store = self.store.store();

		let upload_lock = self.upload_lock(&uri)?;
		{
			let _act = activity(format!("waiting for the upload lock to '{uri}'"));
			let deadline = Instant::now() + Duration::from_secs(15 * 60);
			while !lock_file(&upload_lock, LockType::Write, false)? {
				if Instant::now() > deadline {
					// The reference's message has no argument for its `%s`.
					print(
						VerbosityLevel::Error,
						"somebody is hogging the upload lock for '%s', continuing...",
					);
					break;
				}
				std::thread::sleep(Duration::from_millis(50));
			}
		}
		let substitute = self.settings.get_bool("builders-use-substitutes", false);
		let names = (
			Name::of(&self.build_uri()),
			Name::of(&machine::complete_reference(machine)),
		);
		{
			let _act = activity(format!("copying dependencies to '{uri}'"));
			self.copy_to(peer, &inputs, substitute, &names)?;
		}
		drop(upload_lock);

		let drv = store.read_build_derivation(drv_path)?;
		let content_addressed = drv.is_fixed() || drv.has_floating_outputs() || drv.is_impure();
		let result = if peer.trusted()?.unwrap_or(true) || content_addressed {
			// The outputs of the input derivations are on the machine as
			// sources. Changing the sources of a derivation without input
			// derivations would change the outputs of a content-addressed
			// one.
			let sources = if drv.basic.input_derivations().is_empty() {
				drv.basic.input_sources().clone()
			} else {
				inputs.clone()
			};
			let basic =
				basic_derivation(drv_path, &drv, &sources, self.features()).map_err(message)?;
			let result = peer.build_derivation(drv_path, &basic)?;
			if !result.success() {
				if self.build.keep_failed {
					logger::warn(&format!(
						"The failed build directory was kept on the remote builder due to `--keep-failed`.{}",
						if self
							.build
							.can_build_platform(&String::from_utf8_lossy(drv.basic.system()))
						{
							" You can re-run the command with `--builders ''` to disable remote building for this invocation."
						} else {
							""
						}
					));
				}
				return Err(Failure::Error(format!(
					"build of '{}' on '{uri}' failed: {}",
					drv_path.to_absolute_path(),
					result.message
				)));
			}
			result
		} else {
			// The machine believes the derivation's closure, not the plan.
			let closure = store.compute_closure(&BTreeSet::from([drv_path.clone()]))?;
			self.copy_to(peer, &closure, substitute, &names)?;
			peer.build_registered(drv_path)?
		};

		let mut missing = BTreeSet::new();
		let mut realisations = BTreeMap::new();
		if self.features().ca_derivations && !noxi_build::local::has_known_output_paths(&drv) {
			for output in &wanted {
				if store.query_realisation(drv_path, output)?.is_some() || !result.success() {
					continue;
				}
				print(VerbosityLevel::Debug, &format!("missing output {output}"));
				let path = result.outputs.get(output).ok_or_else(|| {
					Failure::Error(format!(
						"'{uri}' did not return the output '{output}' of '{}'",
						drv_path.to_absolute_path()
					))
				})?;
				missing.insert(path.clone());
				realisations.insert(output.clone(), path.clone());
			}
		} else {
			for path in store
				.query_partial_derivation_output_map(drv_path)?
				.into_values()
				.flatten()
			{
				if !store.is_valid_path(&path)? {
					missing.insert(path);
				}
			}
		}
		if !missing.is_empty() {
			let _act = activity(format!("copying outputs from '{uri}'"));
			if let Primary::Local(local) = &self.store {
				for path in &missing {
					local.store.assume_locked(path);
				}
			}
			self.copy_from(peer, &missing, &names)?;
		}
		for (output, path) in realisations {
			store.register_drv_output(
				drv_path,
				&output,
				&Realisation {
					out_path: path,
					signatures: BTreeSet::new(),
				},
			)?;
		}
		Ok(ExitCode::SUCCESS)
	}

	fn features(&self) -> OutputFeatures {
		let features = self.settings.experimental_features();
		OutputFeatures {
			ca_derivations: features.contains("ca-derivations"),
			impure_derivations: features.contains("impure-derivations"),
			dynamic_derivations: features.contains("dynamic-derivations"),
			git_hashing: features.contains("git-hashing"),
		}
	}

	fn build_uri(&self) -> StoreReference {
		let uri = crate::store::store_uri(None, &self.settings);
		parse_reference(&uri, Path::new("/")).unwrap_or(StoreReference {
			variant: Variant::Auto,
			params: Default::default(),
		})
	}

	/// Uploads to a machine happen one at a time. A URI too long for a file
	/// name is replaced by its hash.
	fn upload_lock(&self, uri: &str) -> Result<File, Failure> {
		let path = |name: &str| {
			self.current_load
				.join(format!("{}.upload-lock", escape_uri(name)))
		};
		if uri.len() + ".upload-lock".len() > 255 {
			use nix_compat::nixhash::{HashAlgo, NixHashDigester};
			let mut hash = NixHashDigester::new(HashAlgo::Md5);
			hash.update(uri.as_bytes());
			let hash = hash.finalize().to_sri_string();
			let hash = hash.split_once('-').map_or(hash.as_str(), |(_, hash)| hash);
			return open_lock(&path(hash));
		}
		open_lock(&path(uri))
	}

	fn copy_to(
		&self,
		peer: &dyn Peer,
		paths: &BTreeSet<StorePath>,
		substitute: bool,
		(here, there): &(Name, Name),
	) -> Result<(), Failure> {
		let valid = peer.valid_paths(paths, substitute)?;
		let missing: BTreeSet<StorePath> = paths.difference(&valid).cloned().collect();
		let store = self.store.store();
		copy_paths(
			&missing,
			&|path| store.query_path_info(path),
			&mut |path, sink| store.nar_from_path(path, sink),
			&mut |infos, nar| peer.add_paths(infos, nar),
			here,
			there,
		)
	}

	fn copy_from(
		&self,
		peer: &dyn Peer,
		paths: &BTreeSet<StorePath>,
		(here, there): &(Name, Name),
	) -> Result<(), Failure> {
		let store = self.store.store();
		copy_paths(
			paths,
			&|path| peer.path_info(path),
			&mut |path, sink| peer.nar(path, sink),
			&mut |infos, nar| store.add_multiple_to_store(infos, nar, false, false),
			there,
			here,
		)
	}
}

fn open_lock(path: &Path) -> Result<File, Failure> {
	open_lock_file(path, true)?
		.ok_or_else(|| Failure::Error(format!("opening lock file \"{}\"", path.display())))
}

/// A store in the message of a copied path.
struct Name {
	uri: String,
	/// `local` or the daemon, without a path.
	shorthand: bool,
}

impl Name {
	/// The store `reference` names. `LocalStore` is called `local` whatever
	/// its root, and `local://` if it has parameters.
	fn of(reference: &StoreReference) -> Self {
		let scheme = match &reference.variant {
			Variant::Specified { scheme, .. } => scheme.as_str(),
			Variant::Daemon => "unix",
			Variant::Auto | Variant::Local => "local",
		};
		let parameters = !reference.params.is_empty();
		match scheme {
			"local" => Self {
				uri: if parameters { "local://" } else { "local" }.to_owned(),
				shorthand: true,
			},
			"unix" => Self {
				shorthand: reference.render(false) == "unix://"
					|| reference.variant == Variant::Daemon,
				uri: reference.render(false),
			},
			_ => Self {
				uri: reference.render(false),
				shorthand: false,
			},
		}
	}
}

type Nar<'a> = dyn FnMut(&StorePath, &mut dyn Write) -> noxi_store::Result<()> + 'a;

/// `copyPaths` of paths the destination does not have, references first.
fn copy_paths(
	paths: &BTreeSet<StorePath>,
	info: &dyn Fn(&StorePath) -> noxi_store::Result<Option<ValidPathInfo>>,
	nar: &mut Nar<'_>,
	add: &mut dyn FnMut(&[ValidPathInfo], &mut Nar<'_>) -> noxi_store::Result<()>,
	from: &Name,
	to: &Name,
) -> Result<(), Failure> {
	if paths.is_empty() {
		return Ok(());
	}
	let _act = Activity::new(
		VerbosityLevel::Info,
		ActivityType::CopyPaths,
		format!("copying {} paths", paths.len()),
		vec![],
		0,
	);
	let mut known: BTreeMap<StorePath, ValidPathInfo> = BTreeMap::new();
	for path in paths {
		let info = info(path)?.ok_or_else(|| {
			Failure::Error(format!("path '{}' is not valid", path.to_absolute_path()))
		})?;
		known.insert(path.clone(), info);
	}
	let sorted = crate::paths::topo_sort_by(paths, |path| Ok(known[path].references.clone()))?;
	let infos: Vec<ValidPathInfo> = sorted
		.into_iter()
		.rev()
		.map(|path| {
			let mut info = known[&path].clone();
			info.ultimate = false;
			info
		})
		.collect();
	add(&infos, &mut |path, sink| {
		let text = path.to_absolute_path();
		let message = if from.shorthand {
			format!("copying path '{text}' to '{}'", to.uri)
		} else if to.shorthand {
			format!("copying path '{text}' from '{}'", from.uri)
		} else {
			format!("copying path '{text}' from '{}' to '{}'", from.uri, to.uri)
		};
		let _act = Activity::new(
			VerbosityLevel::Info,
			ActivityType::CopyPath,
			message,
			vec![
				text.into(),
				from.uri.as_str().into(),
				to.uri.as_str().into(),
			],
			0,
		);
		nar(path, sink)
	})?;
	Ok(())
}
