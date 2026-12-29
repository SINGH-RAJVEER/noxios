pub mod build;
pub mod config_migration;
pub mod declared;
pub mod dendritic;
pub mod failure;
pub mod flakes;
pub mod format;
pub mod hardware;
pub mod inline;
pub mod manifest;
pub mod nix_cli;
pub mod nix_log;
pub mod noxi_log;
pub mod options;
pub mod overrides;
pub mod package_status;
pub mod preflight;
pub mod project;
pub mod scan;
pub mod search;
pub mod settings;
pub mod source;
pub mod system_options;
pub mod wiring;

pub use build::{
	BuildEvent, NIXOS_HOST, engine_program, flake_home_configuration, home_configuration_name,
	home_manager_switch_cmd, rebuild, system_host, system_switch_cmd,
};
pub use flakes::{FlakeDetails, FlakeHit, fetch_flake_details, search_flakes};
pub use manifest::{
	FlakeManifest, FlakeOutput, ImportStatus, ManagedFile, ManagedFlakeFile, Manifest, PackageMode,
	ensure_home_nix, ensure_imported, remove_import, write_home_integration, write_profile_module,
};
pub use options::{OptionEntry, OptionKind, OptionQuery, OptionSet, OptionSource, fetch_options};
pub use scan::{
	ExternalFlakePackage, ExternalPackage, ScanTarget, remove_flake_package_from_source,
	remove_from_source, scan, scan_flake_packages,
};
pub use search::SearchHit;
pub use settings::{OptionPath, SettingValue, SettingsFile, SettingsManifest};
