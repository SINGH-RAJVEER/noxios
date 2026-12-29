# The noxi preview, or with `replacement`, the provisional engine package
# laid out like CppNix's: commands in bin, daemon units and tmpfiles rules in
# lib. It is unqualified and used only in disposable qualification VMs.
#
# `rust-overlay` may be a flake input or a plain store path string: the
# qualification guest evaluates this file from a copied source tree and must
# reach the same derivation as the host.
# `telemetryRecipient` is the base URL usage counts are sent to; without one
# nothing is ever counted or sent.
{ pkgs, rust-overlay, replacement ? false, telemetryRecipient ? null }:
let
	lib = pkgs.lib;
	rustPkgs = pkgs.extend (import rust-overlay);
	# llvm-profdata merges the profile-guided optimization counters.
	toolchain = rustPkgs.rust-bin.selectLatestNightlyWith (t: t.minimal.override {
		extensions = [ "llvm-tools-preview" ];
	});
	rustPlatform = pkgs.makeRustPlatform {
		cargo = toolchain;
		rustc = toolchain;
	};
	members = [ "noxi" ] ++ lib.optionals replacement [ "noxi-commands" "noxi-daemon" ];
	flags = lib.concatMap (member: [ "-p" member ]) members;
	# The executables CppNix 2.35.2 installs that noxi does not implement,
	# each installed as an explicit exit-127 placeholder. Every reference
	# command now has an engine executable; partial commands fail explicitly
	# themselves (for example `nix-channel --update`).
	unimplemented = [ ];
	implemented = [ "noxi" "nix" "nix-build" "nix-instantiate" "nix-store" "nix-env" "nix-collect-garbage" "nix-daemon" "nix-shell" "nix-copy-closure" "nix-hash" "nix-channel" "nix-prefetch-url" ];
	# The Settings crates share the workspace and have their own package.
	workspace = import ./workspace-source.nix {
		inherit lib;
		member = path: !lib.hasPrefix "crates/settings/" path;
	};
	crates = lib.fileset.difference ../crates ../crates/settings;
	notices = lib.fileset.toSource {
		root = ../.;
		fileset = lib.fileset.unions (
			[ (lib.fileset.intersection crates (lib.fileset.fileFilter (file: builtins.elem file.name [ "LICENSE" "PROVENANCE.md" ]) ../crates)) ]
			++ lib.filter builtins.pathExists [ ../LICENSE ]
		);
	};
	# noxi uses libarchive to unpack archives and for binary cache
	# compression, neither of which needs OpenSSL or libxml2. Without them
	# each launch maps two fewer large libraries, which saved about 0.8 ms per
	# launch (docs/performance.md, "Shared library startup cost"). The only
	# formats lost are AES-encrypted zip and xar. libarchive's test suite fails
	# exactly its AES-encrypted zip test without OpenSSL, so it is skipped.
	libarchive = (pkgs.libarchive.override { xarSupport = false; }).overrideAttrs (old: {
		buildInputs = lib.remove pkgs.openssl old.buildInputs;
		configureFlags = old.configureFlags ++ [ "--without-openssl" ];
		doCheck = false;
	});
	version = (builtins.fromTOML (builtins.readFile ../crates/noxi-cli/Cargo.toml)).package.version;
	src = lib.fileset.toSource {
		root = ../.;
		fileset = lib.fileset.unions [ ../.cargo crates ];
	};
	nativeBuildInputs = [ pkgs.pkg-config ];
	buildInputs = [ pkgs.xz pkgs.zstd pkgs.sqlite libarchive pkgs.brotli ];
	# Profile-guided optimization: an instrumented evaluator runs the training
	# workload of `just pgo-build`, and the release build uses its profile.
	pgoTraining = lib.fileset.toSource {
		root = ../.;
		fileset = lib.fileset.unions [ ../benchmarks/pgo-profile.sh ../benchmarks/pgo-train.nix ];
	};
	pgoProfile = rustPlatform.buildRustPackage {
		pname = "noxi-pgo-profile";
		inherit version src nativeBuildInputs buildInputs;
		postPatch = workspace.install;
		cargoLock.lockFileContents = workspace.lock;
		# The same packages as the release build, so the same crate hashes,
		# and only the evaluating executables pgo-profile.sh trains.
		cargoBuildFlags = flags ++ lib.concatMap (bin: [ "--bin" bin ])
			([ "noxi" ] ++ lib.optionals replacement [ "nix" "nix-instantiate" ]);
		env.RUSTFLAGS = "-Cprofile-generate=/build/pgo-raw";
		doCheck = false;
		installPhase = ''
			runHook preInstall
			mkdir -p "$out"
			# Installed systems rebuild this package against newer Nixpkgs. A
			# training run that no longer evaluates leaves no profile, and the
			# release build then goes without one instead of failing.
			bash ${pgoTraining}/benchmarks/pgo-profile.sh "$(dirname "$(find target -path '*/release/noxi' -type f | head -n1)")" "$PWD/pgo-raw" ${pkgs.path} "$out/noxi.profdata" \
				|| echo "warning: PGO training failed; building without a profile" >&2
			runHook postInstall
		'';
	};
	binaryPackage = rustPlatform.buildRustPackage {
		pname = if replacement then "noxi-replacement-provisional" else "noxi-preview";
		inherit version src nativeBuildInputs buildInputs;
		postPatch = workspace.install;
		cargoLock.lockFileContents = workspace.lock;
		# The profile only steers inlining and code layout.
		preBuild = ''
			if [ -f ${pgoProfile}/noxi.profdata ]; then
				export RUSTFLAGS="-Cprofile-use=${pgoProfile}/noxi.profdata"
			fi
		'';
		# CppNix's package compiles in a static busybox as the sandbox's
		# /bin/sh; noxi reads the same setting at build time.
		env = lib.optionalAttrs replacement {
			NOXI_SANDBOX_SHELL = "${pkgs.busybox-sandbox-shell}/bin/busybox";
		} // lib.optionalAttrs (telemetryRecipient != null) {
			NOXI_TELEMETRY_RECIPIENT = telemetryRecipient;
		};
		cargoBuildFlags = flags;
		# The unit tests and the tests of the command line itself. The other test
		# files build in fixture stores with a static busybox or compare with the
		# reference, and run in the development shell.
		cargoTestFlags = flags ++ [ "--bins" "--test" "cli" ];
		cargoInstallFlags = flags;
		postInstall = ''
			mkdir -p "$out/share/doc/noxi"
			cp -r ${notices}/. "$out/share/doc/noxi/"
		'';
		# The engine crates' tests need the reference executables and fixture
		# stores; they run in the development shell, not the package build.
		doCheck = !replacement;
		meta = {
			description = if replacement then "Unqualified noxi replacement layout for disposable VMs" else "noxi preview evaluator";
			platforms = [ "x86_64-linux" ];
			license = lib.licenses.gpl3Plus;
			mainProgram = "noxi";
		};
	};
in
if !replacement then binaryPackage else pkgs.runCommand "noxi-replacement-provisional-${binaryPackage.version}" {
	inherit (binaryPackage) pname version meta;
	passthru = { inherit binaryPackage implemented unimplemented; };
} ''
	mkdir -p "$out/bin" "$out/libexec/noxi" "$out/share/noxi" "$out/lib/systemd/system" "$out/lib/tmpfiles.d"
	cp -r ${binaryPackage}/share/doc "$out/share/"
	for command in ${lib.escapeShellArgs implemented}; do
		cp ${binaryPackage}/bin/"$command" "$out/libexec/noxi/$command"
		ln -s "../libexec/noxi/$command" "$out/bin/$command"
	done
${lib.optionalString (unimplemented != [ ]) ''
	# Reserve the reference layout without delegating to CppNix. These entry
	# points fail until their engine implementations exist.
	cat > "$out/libexec/noxi/unimplemented" <<-'EOF'
	#!${pkgs.runtimeShell}
	printf 'noxi qualification gap: %s is not implemented\n' "''${0##*/}" >&2
	exit 127
	EOF
	chmod +x "$out/libexec/noxi/unimplemented"
	for command in ${lib.escapeShellArgs unimplemented}; do
		ln -s ../libexec/noxi/unimplemented "$out/bin/$command"
	done
	echo ${lib.escapeShellArgs unimplemented} > "$out/share/noxi/unimplemented-commands"
''}

	# The units and tmpfiles rules CppNix 2.35.2 installs, pointing at this
	# package. The NixOS daemon module takes them through systemd.packages.
	# Each unit also declares its noxi-daemon name with Alias=, which
	# `systemctl enable` turns into the alias link on other distributions.
	# NixOS ignores the [Install] section of systemd.packages units and links
	# every packaged file as a unit of its own (nixos/lib/systemd-lib.nix),
	# so a NixOS host gets the aliases from systemd.services.nix-daemon.aliases
	# and systemd.sockets.nix-daemon.aliases, set by nix/noxios/module.nix,
	# instead. The package deliberately ships no noxi-daemon.* symbolic
	# links: NixOS links package units by
	# absolute store path, outside the unit load path, so systemd would load
	# such a link as a separate linked unit and not as an alias
	# (systemd.unit(5), "linked unit files").
	cat > "$out/lib/systemd/system/nix-daemon.service" <<-EOF
	[Unit]
	Description=Nix Daemon
	Documentation=man:nix-daemon https://nixos.org/manual
	RequiresMountsFor=/nix/store
	RequiresMountsFor=/nix/var
	RequiresMountsFor=/nix/var/nix/db
	ConditionPathIsReadWrite=/nix/var/nix/daemon-socket

	[Service]
	ExecStart=@$out/bin/nix-daemon nix-daemon --daemon
	KillMode=process
	LimitNOFILE=1048576
	TasksMax=1048576
	Delegate=

	[Install]
	WantedBy=multi-user.target
	Alias=noxi-daemon.service
	EOF
	cat > "$out/lib/systemd/system/nix-daemon.socket" <<-EOF
	[Unit]
	Description=Nix Daemon Socket
	Before=multi-user.target
	RequiresMountsFor=/nix/store
	ConditionPathIsReadWrite=/nix/var/nix/daemon-socket

	[Socket]
	ListenStream=/nix/var/nix/daemon-socket/socket

	[Install]
	WantedBy=sockets.target
	Alias=noxi-daemon.socket
	EOF
	cat > "$out/lib/tmpfiles.d/nix-daemon.conf" <<-EOF
	d /nix/var/nix/daemon-socket 0755 root root -  -
	d /nix/var/nix/builds        0755 root root 7d -
	EOF
''
