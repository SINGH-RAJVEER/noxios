# `telemetryRecipient` is the base URL usage counts are sent to; without one
# nothing is ever counted or sent.
{ pkgs, rust-overlay, desktop ? false, telemetryRecipient ? null }:
let
	inherit (pkgs) lib;
	rustPkgs = pkgs.extend (import rust-overlay);
	toolchain = rustPkgs.rust-bin.selectLatestNightlyWith (t: t.minimal);
	rustPlatform = pkgs.makeRustPlatform {
		cargo = toolchain;
		rustc = toolchain;
	};
	workspace = import ../workspace-source.nix {
		inherit lib;
		member = lib.hasPrefix "crates/settings/";
	};
	targets = if desktop then [ "noxios-settings-gui" ] else [ "noxios-settings-cli" "noxios-settings-tui" ];
	flags = lib.concatMap (target: [ "-p" target ]) targets ++ lib.optionals desktop [ "--features" "native" ];
	guiLibraries = with pkgs; [
		vulkan-loader
		wayland
		libxkbcommon
		libx11
		libxcb
	];
in
rustPlatform.buildRustPackage {
	pname = if desktop then "noxios-settings-desktop" else "noxios-settings-console";
	inherit ((builtins.fromTOML (builtins.readFile ../../crates/settings/noxios-settings-cli/Cargo.toml)).package) version;
	src = lib.fileset.toSource {
		root = ../../.;
		# With the members outside crates/settings that these depend on.
		fileset = lib.fileset.unions (
			[ ../../crates/settings ] ++ map (path: ../../. + "/${path}") workspace.members
		);
	};
	postPatch = workspace.install;
	cargoLock.lockFileContents = workspace.lock;
	# The release settings these executables have always had, without the
	# whole-program optimisation noxi's release profile adds.
	buildType = "settings";
	env = lib.optionalAttrs (telemetryRecipient != null) {
		NOXI_TELEMETRY_RECIPIENT = telemetryRecipient;
	};
	cargoBuildFlags = flags;
	cargoInstallFlags = flags;
	nativeBuildInputs = lib.optionals desktop (with pkgs; [ makeWrapper pkg-config desktop-file-utils ]);
	buildInputs = lib.optionals desktop (guiLibraries ++ [ pkgs.fontconfig pkgs.freetype ]);
	# The Settings tests run in the development shell. Some fixtures
	# need a Nix daemon, a writable worktree, or a graphical test context.
	doCheck = false;
	postInstall = ''
		install -Dm644 crates/settings/LICENSE "$out/share/licenses/noxios-settings/LICENSE"
	'' + lib.optionalString desktop ''
		wrapProgram "$out/bin/noxios-settings-gui" \
			--prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath guiLibraries}
		install -Dm644 crates/settings/assets/noxios-settings.svg "$out/share/icons/hicolor/scalable/apps/noxios-settings.svg"
		install -Dm644 crates/settings/assets/noxios-settings.desktop.in "$out/share/applications/noxios-settings.desktop"
		substituteInPlace "$out/share/applications/noxios-settings.desktop" \
			--replace-fail '@NOXIOS_SETTINGS_EXEC@' 'noxios-settings-gui'
		desktop-file-validate "$out/share/applications/noxios-settings.desktop"
	'';
	meta = {
		description = "Built-in settings for noxios";
		license = lib.licenses.gpl3Plus;
		platforms = lib.platforms.linux;
	};
}
