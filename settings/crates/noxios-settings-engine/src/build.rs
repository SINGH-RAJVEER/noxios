use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use crate::nix_cli::{nix_string, nix_strings};
use crate::nix_log::NixLog;

#[derive(Debug, Clone)]
pub enum BuildEvent {
	/// A plain output line.
	Line(String),
	/// A line of nix's structured log; see [`crate::nix_log`].
	Nix(NixLog),
	/// What the built configuration changes on this system, as text. Nothing
	/// is saved or activated yet.
	Preview(Vec<String>),
	/// The configuration was built from its staged copy, and the copy has
	/// replaced it.
	Saved,
	/// The rebuild stops because the staged copy and the configuration both
	/// changed these files. [`Finished`](Self::Finished) follows.
	Conflict(Vec<String>),
	/// Versions of files were put aside, a line for each that says where it
	/// is now.
	Kept(Vec<String>),
	/// What the user has to know about their files besides what was edited in
	/// them, such as that one has another owner now, a line each.
	Files(Vec<String>),
	Finished(Result<(), String>),
	Cancelled,
}

/// Prefer the engine shipped with this system over commands in user profiles.
pub fn engine_program(name: &str) -> String {
	std::env::var_os("NOXIOS_SETTINGS_ENGINE_DIR")
		.map(PathBuf::from)
		.map_or_else(
			|| name.to_owned(),
			|bin| bin.join(name).display().to_string(),
		)
}

/// Names a program to run in place of `sudo`, with the same arguments, such
/// as one that asks for the password its own way.
pub const SUDO_ENV: &str = "NOXIOS_SETTINGS_SUDO";

/// The program that runs a command as root.
#[must_use]
pub fn sudo_program() -> PathBuf {
	std::env::var_os(SUDO_ENV)
		.map(PathBuf::from)
		.or_else(|| find_in_nix_profiles("sudo"))
		.unwrap_or_else(|| "sudo".into())
}

pub fn system_host() -> String {
	std::env::var("NOXIOS_SETTINGS_HOST").unwrap_or_else(|_| NIXOS_HOST.into())
}

pub(crate) fn find_in_nix_profiles(name: &str) -> Option<PathBuf> {
	let home = std::env::var("HOME").unwrap_or_default();
	let user = std::env::var("USER").unwrap_or_default();
	let candidates = [
		format!("/run/wrappers/bin/{name}"),
		format!("{home}/.nix-profile/bin/{name}"),
		format!("/etc/profiles/per-user/{user}/bin/{name}"),
		format!("/run/current-system/sw/bin/{name}"),
		format!("/nix/var/nix/profiles/default/bin/{name}"),
	];
	candidates
		.into_iter()
		.map(PathBuf::from)
		.find(|p| p.exists())
}

/// The Home Manager user that every home rebuild and profile build targets.
#[must_use]
pub fn home_configuration_name() -> String {
	std::env::var("USER").unwrap_or_else(|_| "user".into())
}

/// `config_dir` as a flake reference needs it, which cannot be a link. One
/// that names its kind already stays as it is.
#[must_use]
pub fn flake_dir(config_dir: &Path) -> PathBuf {
	config_dir
		.canonicalize()
		.unwrap_or_else(|_| config_dir.to_path_buf())
}

/// Returns (command, args) for `home-manager switch --flake <config_dir>#<output>`.
/// Falls back to `nix run nixpkgs#home-manager -- switch` when the binary is absent.
pub fn home_manager_switch_cmd(config_dir: &Path, output: &str) -> (String, Vec<String>) {
	let flake_ref = format!("{}#{output}", flake_dir(config_dir).display());
	if let Some(bin) = find_in_nix_profiles("home-manager") {
		(
			bin.to_string_lossy().into_owned(),
			vec!["switch".into(), "--flake".into(), flake_ref],
		)
	} else {
		(
			engine_program("nix"),
			vec![
				"run".into(),
				"nixpkgs#home-manager".into(),
				"--".into(),
				"switch".into(),
				"--flake".into(),
				flake_ref,
			],
		)
	}
}

/// The names that the standalone Home Manager configuration of this user can
/// have, `USER` and `USER@HOST` as `home-manager` knows them.
fn home_outputs() -> Vec<String> {
	let user = home_configuration_name();
	let machine = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
	let hosts = [system_host(), machine.trim().to_owned()];
	let mut names = vec![user.clone()];
	for host in hosts {
		let name = format!("{user}@{host}");
		if !host.is_empty() && !names.contains(&name) {
			names.push(name);
		}
	}
	names
}

/// Which `homeConfigurations` output the flake at `config_dir` has for this
/// user. Without one, home-manager packages must be applied via
/// `nixos-rebuild`, because the user wires home-manager in as a NixOS module
/// rather than as a separate flake output.
pub async fn flake_home_configuration(config_dir: &Path) -> Option<String> {
	let nix = engine_program("nix");
	// As a path, so that files Git does not know yet are seen.
	let expr = format!(
		"let homes = (builtins.getFlake {}).homeConfigurations or {{ }}; in builtins.filter (name: builtins.hasAttr name homes) {}",
		nix_string(&format!("path:{}", flake_dir(config_dir).display())),
		nix_strings(home_outputs()),
	);
	let output = Command::new(nix)
		.args(["eval", "--impure", "--json", "--expr", &expr])
		.stdout(Stdio::piped())
		.stderr(Stdio::null())
		.output()
		.await
		.ok()
		.filter(|output| output.status.success())?;
	let found: Vec<String> = serde_json::from_slice(&output.stdout).ok()?;
	found.into_iter().next()
}

/// The `nixosConfigurations` output every NixOS rebuild applies, and so the
/// one whose options can be edited.
pub const NIXOS_HOST: &str = "noxios";

pub fn system_switch_cmd(config_dir: &Path, host: &str) -> (String, Vec<String>) {
	let flake_ref = format!("path:{}#{host}", flake_dir(config_dir).display());
	(
		"sudo".into(),
		vec![
			"/run/current-system/sw/bin/noxi".into(),
			"system".into(),
			"switch".into(),
			"--flake".into(),
			flake_ref,
		],
	)
}

/// Runs `command_name` with `args`, streaming its output to `tx` until it
/// exits or `cancel` fires. `envs` is added to the inherited environment;
/// a desktop front-end uses it to hand sudo an askpass helper.
pub async fn rebuild(
	command_name: &str,
	args: &[&str],
	envs: &[(String, String)],
	tx: mpsc::Sender<BuildEvent>,
	mut cancel: oneshot::Receiver<()>,
) -> Result<()> {
	let resolved = if command_name == "sudo" {
		sudo_program()
	} else {
		PathBuf::from(command_name)
	};

	let mut process = Command::new(&resolved);
	process
		.args(args)
		.envs(envs.iter().map(|(key, value)| (key, value)))
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.kill_on_drop(true);
	// Put wrappers such as sudo and every descendant they spawn in one group.
	// This lets cancellation stop nixos-rebuild itself, not only its parent.
	unsafe {
		process.pre_exec(|| {
			if libc::setpgid(0, 0) == -1 {
				return Err(std::io::Error::last_os_error());
			}
			Ok(())
		});
	}
	let mut child = process.spawn().with_context(|| {
		format!(
			"spawning `{}` (resolved: {})",
			command_name,
			resolved.display()
		)
	})?;

	let stdout = child.stdout.take().context("capturing stdout")?;
	let stderr = child.stderr.take().context("capturing stderr")?;

	let stdout_tx = tx.clone();
	let stderr_tx = tx.clone();

	let stdout_task = tokio::spawn(forward_output(stdout, stdout_tx));
	let stderr_task = tokio::spawn(forward_output(stderr, stderr_tx));

	let status = tokio::select! {
		status = child.wait() => Some(status?),
		_ = &mut cancel => {
			terminate_process_group(&mut child).await?;
			None
		}
	};
	let _ = stdout_task.await;
	let _ = stderr_task.await;

	let event = match status {
		None => BuildEvent::Cancelled,
		Some(status) if status.success() => BuildEvent::Finished(Ok(())),
		Some(status) => BuildEvent::Finished(Err(format!(
			"{} exited with status {}",
			command_name,
			status
				.code()
				.map_or_else(|| "<signal>".into(), |c| c.to_string())
		))),
	};
	let _ = tx.send(event).await;
	Ok(())
}

async fn terminate_process_group(child: &mut Child) -> Result<()> {
	let Some(pid) = child.id() else {
		return Ok(());
	};
	let group = -(pid as i32);
	let term_result = unsafe { libc::kill(group, libc::SIGTERM) };
	if term_result == -1 {
		let error = std::io::Error::last_os_error();
		if error.raw_os_error() != Some(libc::ESRCH) {
			return Err(error).context("terminating rebuild process group");
		}
	}

	match timeout(Duration::from_secs(3), child.wait()).await {
		Ok(status) => {
			status.context("reaping cancelled rebuild")?;
		}
		Err(_) => {
			unsafe {
				libc::kill(group, libc::SIGKILL);
			}
			child.wait().await.context("reaping cancelled rebuild")?;
		}
	}
	Ok(())
}

async fn forward_output<R>(stream: R, tx: mpsc::Sender<BuildEvent>)
where
	R: AsyncRead + Unpin,
{
	let mut reader = BufReader::new(stream).lines();
	while let Ok(Some(line)) = reader.next_line().await {
		let text = line.trim_end();
		let event =
			NixLog::parse(text).map_or_else(|| BuildEvent::Line(text.to_string()), BuildEvent::Nix);
		if tx.send(event).await.is_err() {
			break;
		}
	}
}

#[cfg(test)]
mod tests {
	use super::{BuildEvent, forward_output, system_switch_cmd};
	use tokio::io::{AsyncWriteExt, duplex};
	use tokio::sync::{mpsc, oneshot};
	use tokio::time::{Duration, timeout};

	#[tokio::test]
	async fn forwards_lines_and_reads_structured_ones() {
		let (mut writer, reader) = duplex(128);
		let (tx, mut rx) = mpsc::channel(8);
		let task = tokio::spawn(forward_output(reader, tx));

		writer
			.write_all(b"first line\n@nix {\"action\":\"stop\",\"id\":3}\nsecond line\n")
			.await
			.unwrap();
		drop(writer);
		task.await.unwrap();

		assert!(matches!(rx.recv().await, Some(BuildEvent::Line(line)) if line == "first line"));
		assert!(matches!(
			rx.recv().await,
			Some(BuildEvent::Nix(crate::nix_log::NixLog::Stop { id: 3 }))
		));
		assert!(matches!(rx.recv().await, Some(BuildEvent::Line(line)) if line == "second line"));
		assert!(rx.recv().await.is_none());
	}

	#[test]
	fn nixos_rebuild_uses_sudo_with_flake_ref() {
		let (cmd, args) = system_switch_cmd(
			std::path::Path::new("/tmp/noxios-settings-config"),
			"workstation",
		);

		assert_eq!(cmd, "sudo");
		assert_eq!(args[0], "/run/current-system/sw/bin/noxi");
		assert_eq!(args[1], "system");
		assert_eq!(args[2], "switch");
		assert_eq!(args[3], "--flake");
		assert_eq!(args[4], "path:/tmp/noxios-settings-config#workstation");
	}

	#[tokio::test]
	async fn cancellation_stops_rebuild_and_emits_cancelled() {
		let (tx, mut rx) = mpsc::channel(8);
		let (cancel_tx, cancel_rx) = oneshot::channel();
		let task = tokio::spawn(super::rebuild(
			"sh",
			&["-c", "sleep 30"],
			&[],
			tx,
			cancel_rx,
		));

		tokio::task::yield_now().await;
		cancel_tx.send(()).expect("send cancellation");

		let event = timeout(Duration::from_secs(5), rx.recv())
			.await
			.expect("rebuild should stop promptly")
			.expect("build event");
		assert!(matches!(event, BuildEvent::Cancelled));
		task.await.expect("join rebuild").expect("cancel rebuild");
	}
}
