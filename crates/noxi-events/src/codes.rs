//! Stable diagnostic codes. A code never changes meaning once published;
//! retired codes stay in the table. `noxi explain CODE` prints the entry.
//!
//! The letter names the area: `R` resolving and updating sources, `E`
//! evaluation, `F` fetching, `S` substitution, `B` building, `A`
//! activation and verification, `D` the daemon.

/// One diagnostic code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Code {
	pub id: &'static str,
	/// One line: what went wrong.
	pub summary: &'static str,
	/// Why it happens and what to do, as plain paragraphs.
	pub explanation: &'static str,
}

pub const RESOLVE_SOURCE: &str = "R0001";
pub const UPDATE_INPUTS: &str = "R0002";
pub const SOURCE_CHANGED: &str = "R0003";
pub const PUBLISH: &str = "R0004";
pub const CANDIDATE: &str = "R0005";
pub const EVALUATION: &str = "E0001";
pub const DERIVATION_MISMATCH: &str = "E0002";
pub const FETCH_SOURCE: &str = "F0001";
pub const SUBSTITUTION: &str = "S0001";
pub const BUILD: &str = "B0001";
pub const BUILD_RESULT: &str = "B0002";
pub const ACTIVATION_REFUSED: &str = "A0001";
pub const PREPARE_ACTIVATION: &str = "A0002";
pub const ACTIVATION_FAILED: &str = "A0003";
pub const VERIFY: &str = "A0004";
pub const ROLLBACK_TARGET: &str = "A0005";
pub const BOOTLOADER: &str = "A0006";
pub const ACTIVATION_SCRIPT: &str = "A0007";
pub const SERVICE_ACTIVATION: &str = "A0008";
pub const REBOOT_REQUIRED: &str = "A0009";
pub const BOOT_SPACE: &str = "A0010";
pub const ACTIVATION_INCOMPLETE: &str = "A0011";
pub const DATA_INCOMPATIBLE: &str = "A0012";
pub const DATA_BACKUP: &str = "A0013";
pub const SOURCE_RESTORE: &str = "R0006";

pub const CODES: &[Code] = &[
	Code {
		id: RESOLVE_SOURCE,
		summary: "the configuration source could not be resolved",
		explanation: "noxi could not find the configuration to build: the flake directory or file does not exist, has no lock file where one is required, or does not provide the selected attribute.\n\nNothing was built or activated. Check the --flake or --file argument, and for a flake without a #HOST fragment, that nixosConfigurations has an entry for this machine's host name.",
	},
	Code {
		id: UPDATE_INPUTS,
		summary: "flake inputs could not be updated",
		explanation: "--update re-locks flake inputs before evaluation, and it failed: an input could not be fetched, does not exist, or the lock file could not be written.\n\nNothing was built or activated, and the existing lock file is unchanged. Fix the input reference, check network access, or rebuild without --update.",
	},
	Code {
		id: EVALUATION,
		summary: "the configuration failed to evaluate",
		explanation: "Evaluating the Nix expression for the system failed before any build started: a syntax error, an undefined variable or option, a type error, an assertion, or infinite recursion.\n\nThe diagnostic points at the source location when one is known. Nothing was built or activated.\n\n`noxi why FLAKE#nixosConfigurations.HOST.config.system.build.toplevel` evaluates the system again and shows the expression in your files behind the failure, where the values it used were written, and how it was reached.",
	},
	Code {
		id: SOURCE_CHANGED,
		summary: "the configuration was edited after the candidate was staged",
		explanation: "A candidate records the content digest of every source file when it is staged. Before publishing, noxi reads the files again, and at least one of them no longer has the recorded content, or appeared or disappeared.\n\nNothing was activated, and your edit is kept as it is. If the edit was noticed while files were being replaced, those are put back, and the diagnostic names any that are not. Run `noxi system candidate refresh` to carry the edited files over, or stage a new candidate, then build it again.",
	},
	Code {
		id: PUBLISH,
		summary: "the candidate could not be published",
		explanation: "Writing the candidate's files over the configuration failed part way, or a file could not be replaced. The replacement is journaled: noxi restores the files it had already written, except those someone else has edited since.\n\nThe diagnostic lists any file it could not restore and where its earlier version is. The next command for a candidate of the same configuration tries again. Nothing was activated.",
	},
	Code {
		id: CANDIDATE,
		summary: "the candidate cannot be used",
		explanation: "The named candidate does not exist, its record cannot be read, or it is not in the state the command needs: only a candidate that was built successfully, and not edited since, can be published.\n\n`noxi system candidate list` shows the candidates and their states.",
	},
	Code {
		id: DERIVATION_MISMATCH,
		summary: "the configuration evaluates to another system than the one that was built",
		explanation: "The configuration was evaluated a second time, after it was published or with --expect-derivation, and it produced a different system derivation, or with --store-path, one that does not build that system. The usual cause is an expression that depends on where the source is, such as `toString ./.`, or on something outside it, such as an unlocked input, the current time or an environment variable.\n\nThe system that was built is therefore not the one the saved source describes, so noxi does not activate it. After a publish it also restores the files it had replaced.",
	},
	Code {
		id: FETCH_SOURCE,
		summary: "a source could not be fetched",
		explanation: "A flake input, or a source that a derivation downloads, could not be fetched: the host is unreachable, the file is gone, or its content does not have the locked hash.\n\nThe diagnostic names the URL or the derivation. Nothing was activated. Check network access, or update the input or the source hash if upstream replaced the file.",
	},
	Code {
		id: SUBSTITUTION,
		summary: "a path could not be substituted from a binary cache",
		explanation: "A binary cache has a path the system needs, but it could not be copied: the download failed, or its content does not match the hash in the cache's metadata.\n\nNothing was activated. Paths that were already copied stay in the store. Retry, or set `fallback = true` to build such paths locally instead.",
	},
	Code {
		id: BUILD,
		summary: "a derivation failed to build",
		explanation: "A builder exited unsuccessfully. The diagnostic names the derivation, the step it failed in, and an excerpt of its output; the full log is kept and `noxi log DERIVATION` shows it.\n\nNothing was activated. Builds that had already finished stay in the store and are reused by the next attempt.",
	},
	Code {
		id: BUILD_RESULT,
		summary: "the build finished but its result could not be used",
		explanation: "The build succeeded, but noxi could not record its result: the out-link or temporary directory could not be created, or the result is not where the build said it would be.\n\nNothing was activated. Check permissions on the out-link location and TMPDIR.",
	},
	Code {
		id: ACTIVATION_REFUSED,
		summary: "the action needs root",
		explanation: "test, boot, switch and rollback change the system profile or the running system, which only root may do. noxi checks this before reading or building anything.\n\nRun the command as root, or use `noxi system build` to build without activating.",
	},
	Code {
		id: PREPARE_ACTIVATION,
		summary: "activation could not be prepared",
		explanation: "The build succeeded, but the new generation could not be set up for activation: the snapshot journal could not be written, the closure has no activation program, or the profile could not be updated.\n\nThe diagnostic says whether the profile changed. The running system was not touched.",
	},
	Code {
		id: ACTIVATION_FAILED,
		summary: "activation failed",
		explanation: "The activation program (switch-to-configuration) exited unsuccessfully. Activation is not atomic: units may already have been stopped, started or restarted before the failure.\n\nThe diagnostic says whether the running system and the boot default changed. Inspect failed units with `journalctl -u UNIT -b`, and return to the previous generation with `noxi system rollback`.",
	},
	Code {
		id: VERIFY,
		summary: "the system state after activation is not what was requested",
		explanation: "After activation, noxi reads back the profile, the running system and the boot default. They did not match what the action should have produced.\n\nThe report shows the observed state; trust it over the requested action.",
	},
	Code {
		id: ROLLBACK_TARGET,
		summary: "there is no generation to roll back to",
		explanation: "Rollback selects the newest generation older than the current one, or the one given with --to. That generation does not exist.\n\nList the profile's generations, and pass an existing one with --to.",
	},
	Code {
		id: BOOTLOADER,
		summary: "the boot loader could not be installed",
		explanation: "The activation program's boot loader step failed, before it stopped or started any unit. The profile already names the new generation, but the boot menu may still start the previous one.\n\nCheck the output above, free space on /boot, and the boot.loader options. `noxi system rollback` returns the profile to the previous generation.",
	},
	Code {
		id: ACTIVATION_SCRIPT,
		summary: "the activation script failed",
		explanation: "The new system's activation script, which updates /etc, users and other state, exited unsuccessfully. The activation program carried on with the units, so the system may be partly on the new generation.\n\nThe output above names the snippet that failed. `noxi system rollback` returns to the previous generation.",
	},
	Code {
		id: SERVICE_ACTIVATION,
		summary: "the system was switched, but some units failed",
		explanation: "Every activation step ran, but one or more units could not be started, restarted or reloaded, or failed shortly afterwards. The rest of the new system is in effect.\n\nThe diagnostic names the units. Inspect them with `systemctl status UNIT` and `journalctl -u UNIT -b`. `noxi system rollback` returns to the previous generation.",
	},
	Code {
		id: REBOOT_REQUIRED,
		summary: "the new system only takes effect after a reboot",
		explanation: "The new system's init is incompatible with the running one, so the activation program refused to switch units in place. After `switch`, the boot loader already starts the new generation.\n\nReboot to use it, or run `noxi system rollback` to keep the previous generation.",
	},
	Code {
		id: BOOT_SPACE,
		summary: "the boot partition has no room for the new generation",
		explanation: "Before the profile moves, noxi reads from the new system which files its boot loader installer copies to the boot partition, leaves out the ones that are there, and follows the installer's order of copying and removing. The files need more space than is free at some point, or the boot menu would lose a generation chosen with `noxi system fallback add`.\n\nDelete the generations the message names. The running, booted and current generations and the chosen fallbacks are never among them. `noxi system boot-space` shows the estimate, and --ignore-boot-space installs anyway.",
	},
	Code {
		id: ACTIVATION_INCOMPLETE,
		summary: "the last activation is not complete",
		explanation: "The activation was interrupted, failed, or left units that are not as the system wants them: failed, still running their old version, still running although they are gone, or not running. Running the activation program again does not notice those, because /etc is the new system's already.\n\n`noxi system recover` shows the state. With --retry it runs the program again and then puts the remaining units right. With --previous it returns to the system before the activation.\n\nA command that would activate a system stops with this code, too, while another activation is still going on.",
	},
	Code {
		id: DATA_INCOMPATIBLE,
		summary: "the target cannot read the data of a service",
		explanation: "A generation does not include the data of its services. The target generation declares in /etc/noxi/data.d which versions of the data it reads, and the data has another version now. Nothing was changed.\n\n--restore-data puts the backup back that was made when the target was replaced, and keeps the current data next to it. --keep-data goes on with the data as it is. `noxi system data check` shows what is known.",
	},
	Code {
		id: DATA_BACKUP,
		summary: "the data of a service could not be backed up or restored",
		explanation: "The system declares in /etc/noxi/data.d that the data of a service is backed up before a switch. The units are stopped for that, the paths are copied and compared, and the units are started again. One of these steps failed, so the switch did not begin and the data is as it was.\n\nFix the reason in the message, such as the space in the backup directory. --no-data-backup switches without a backup.",
	},
	Code {
		id: SOURCE_RESTORE,
		summary: "the source of a generation cannot be restored",
		explanation: "An activation keeps the files of the configuration it was built from. For this generation they were not kept, are not readable, or belong to another directory than the configuration is in now. An older snapshot can only be restored when the configuration was a clean Git commit.\n\n`noxi system source show` says what is known. The generation itself can be activated without its source.",
	},
];

/// The entry for `id`, ignoring ASCII case.
pub fn lookup(id: &str) -> Option<&'static Code> {
	CODES.iter().find(|code| code.id.eq_ignore_ascii_case(id))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn codes_are_unique_and_well_formed() {
		let mut seen = std::collections::HashSet::new();
		for code in CODES {
			assert!(seen.insert(code.id), "duplicate {}", code.id);
			let (area, number) = code.id.split_at(1);
			assert!("REFSBAD".contains(area), "{}", code.id);
			assert!(number.len() == 4 && number.bytes().all(|b| b.is_ascii_digit()));
			assert!(!code.summary.ends_with('.'));
		}
		assert_eq!(lookup("b0001").map(|code| code.id), Some(BUILD));
		assert_eq!(lookup("X9999"), None);
	}
}
