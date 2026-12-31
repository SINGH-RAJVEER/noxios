use std::collections::BTreeMap;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use bstr::ByteSlice;
use nix_compat::log::logger;
use nix_compat::nixcpp::settings::Settings;
use noxi_eval::ErrorKind;

type TrustedSettings = BTreeMap<String, BTreeMap<String, bool>>;

fn trust_file() -> Option<PathBuf> {
	if let Some(dir) = std::env::var_os("NIX_DATA_HOME") {
		return Some(PathBuf::from(dir).join("trusted-settings.json"));
	}
	std::env::var_os("XDG_DATA_HOME")
		.filter(|home| !home.is_empty())
		.map(PathBuf::from)
		.or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
		.map(|data| data.join("nix/trusted-settings.json"))
}

fn read_trust(path: &Path) -> io::Result<TrustedSettings> {
	let contents = fs::read(path);
	noxi_eval::ambient::reads("read", path, &contents);
	match contents {
		Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
		Err(error) => Err(error),
	}
}

fn ask(question: &str) -> io::Result<bool> {
	if !logger::is_tty() || !io::stdin().is_terminal() {
		return Ok(false);
	}
	eprint!("{question} (y/N)? ");
	io::stderr().flush()?;
	let mut line = String::new();
	io::stdin().read_line(&mut line)?;
	Ok(line.trim().eq_ignore_ascii_case("y"))
}

fn trusted(name: &str, value: &str) -> io::Result<bool> {
	let path = trust_file();
	let mut saved = path
		.as_deref()
		.map(read_trust)
		.transpose()?
		.unwrap_or_default();
	if let Some(trusted) = saved.get(name).and_then(|values| values.get(value)) {
		return Ok(*trusted);
	}
	let trusted = ask(&format!(
		"do you want to allow configuration setting '{}' to be set to '{}'",
		name.escape_debug(),
		value.escape_debug(),
	))?;
	let decision = if trusted { "trusted" } else { "untrusted" };
	if let Some(path) = path
		&& ask(&format!(
			"do you want to permanently mark this value as {decision}"
		))? {
		let dir = path.parent().expect("trusted-settings directory");
		fs::create_dir_all(dir)?;
		saved
			.entry(name.into())
			.or_default()
			.insert(value.into(), trusted);
		let mut file = tempfile::NamedTempFile::new_in(dir)?;
		serde_json::to_writer(file.as_file_mut(), &saved)?;
		file.persist(path)?;
	}
	Ok(trusted)
}

fn apply(settings: &mut Settings, config: BTreeMap<String, String>) -> Result<bool, ErrorKind> {
	let mut changed = false;
	for (name, value) in config {
		let base = name.strip_prefix("extra-").unwrap_or(&name);
		if !settings.get_bool("accept-flake-config", false)
			&& !matches!(
				base,
				"bash-prompt"
					| "bash-prompt-prefix"
					| "bash-prompt-suffix"
					| "flake-registry"
					| "commit-lock-file-summary"
					| "commit-lockfile-summary"
			)
			&& !trusted(&name, &value)?
		{
			logger::warn(&format!(
				"ignoring untrusted flake configuration setting '{name}'.\nPass '--accept-flake-config' to trust it"
			));
			continue;
		}
		changed |= settings
			.set(&name, &value)
			.map_err(|error| ErrorKind::EvalError(error.to_string()))?;
	}
	for warning in settings.finish() {
		logger::warn(&warning);
	}
	Ok(changed)
}

#[derive(Default)]
pub(crate) struct FlakeConfig {
	settings: Option<Settings>,
	applied: std::collections::BTreeSet<String>,
}

impl FlakeConfig {
	/// The settings after those of the flakes were applied.
	pub(crate) fn settings(&self) -> &Option<Settings> {
		&self.settings
	}
}

impl crate::EvaluatorStore {
	pub fn configure_flake_settings(&self, settings: Settings) {
		self.flake_config.borrow_mut().settings = Some(settings);
	}

	/// One of the settings available to the command after applying nixConfig.
	pub fn flake_setting(&self, name: &str) -> Option<String> {
		self.flake_config
			.borrow()
			.settings
			.as_ref()?
			.get(name)
			.map(str::to_owned)
	}
}

pub(super) async fn read_and_apply(
	store: &crate::EvaluatorStore,
	co: &noxi_eval::generators::GenCo,
	config: noxi_eval::Value,
	reference: &noxi_flakeref::flake_ref::FlakeRef,
) -> Result<(), ErrorKind> {
	use noxi_eval::{Value, generators};
	let reference = reference.to_string();
	{
		let state = store.flake_config.borrow();
		if state.settings.is_none() || state.applied.contains(&reference) {
			return Ok(());
		}
	}
	let config = generators::request_force(co, config).await.to_attrs()?;
	let mut values = BTreeMap::new();
	for (name, value) in config.iter_sorted() {
		let name = name.to_str()?;
		let value = generators::request_force(co, value.clone()).await;
		let value = match value {
			Value::String(value) => setting_string(&value)?,
			Value::Path(path) => generators::request_string_coerce(
				co,
				Value::Path(path),
				noxi_eval::CoercionKind {
					strong: false,
					import_paths: true,
				},
			)
			.await
			.map_err(ErrorKind::CatchableError)?
			.to_str()?
			.to_owned(),
			Value::Integer(value) => value.to_string(),
			Value::Bool(value) => value.to_string(),
			Value::List(list) => {
				let mut words = Vec::new();
				for word in list.iter() {
					let word = generators::request_force(co, word.clone()).await;
					let Value::String(word) = word else {
						return Err(ErrorKind::EvalError(format!(
							"list element in flake configuration setting '{name}' is {} while a string is expected",
							word.type_of()
						)));
					};
					words.push(setting_string(&word)?);
				}
				words
					.into_iter()
					.skip_while(String::is_empty)
					.collect::<Vec<_>>()
					.join(" ")
			}
			Value::Catchable(error) => return Err(ErrorKind::CatchableError(*error)),
			value => {
				return Err(ErrorKind::EvalError(format!(
					"flake configuration setting '{name}' is {}",
					value.type_of()
				)));
			}
		};
		values.insert(name.to_owned(), value);
	}
	let mut state = store.flake_config.borrow_mut();
	let settings = state.settings.as_mut().expect("configured flake settings");
	if apply(settings, values)? {
		let mut fetch = store.fetch_config.borrow_mut();
		let registry = settings
			.get("flake-registry")
			.unwrap_or(&fetch.settings.flake_registry)
			.to_owned();
		if registry != fetch.settings.flake_registry {
			fetch.settings.flake_registry = registry;
			store.fetch_state.borrow_mut().registries = None;
		}
		fetch.settings.allow_dirty = settings.get_bool("allow-dirty", true);
		fetch.settings.allow_dirty_locks = settings.get_bool("allow-dirty-locks", false);
		fetch.settings.tarball_ttl = settings.get_int("tarball-ttl", 3600).max(0) as u64;
		fetch.settings.use_registries = settings.get_bool("use-registries", true);
		drop(fetch);
		store.allow_import_from_derivation(settings.get_bool("allow-import-from-derivation", true));
		store
			.trace_import_from_derivation(settings.get_bool("trace-import-from-derivation", false));
		if let Some(owner) = store.store() {
			owner.apply_build_settings(settings);
		}
	}
	state.applied.insert(reference);
	Ok(())
}

fn setting_string(value: &noxi_eval::NixString) -> Result<String, ErrorKind> {
	if value.has_context() {
		return Err(ErrorKind::EvalError(
			"flake configuration strings must not refer to store paths".into(),
		));
	}
	Ok(value.to_str()?.to_owned())
}
