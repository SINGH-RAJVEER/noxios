{ pkgs, ... }:
let
	rustOverlayLock = (builtins.fromJSON (builtins.readFile ./flake.lock)).nodes.rust-overlay.locked;
	rustOverlay = import (builtins.fetchTree {
		inherit (rustOverlayLock) type owner repo rev narHash;
	});
	rustPkgs = pkgs.extend rustOverlay;
	rustToolchain = rustPkgs.rust-bin.selectLatestNightlyWith (t: t.minimal.override {
		extensions = [ "clippy" "llvm-tools-preview" "rust-analyzer" "rustfmt" ];
	});
in
{
	dotenv.disableHint = true;
	cachix.pull = [ "noxios" ];
	env.LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath (with pkgs; [
		vulkan-loader
		wayland
		libxkbcommon
		libx11
		libxcb
	]);
	packages = [
		# Rust and native code compiled by Cargo dependencies.
		rustToolchain
		pkgs.cargo-nextest
		pkgs.stdenv.cc
		pkgs.gnumake
		pkgs.cmake
		pkgs.meson
		pkgs.ninja
		pkgs.pkg-config

		# The usage count receiver in telemetry-server/.
		pkgs.bun

		# Repository workflows, fixture scripts and release inspection.
		pkgs.bash
		pkgs.coreutils
		pkgs.findutils
		pkgs.gawk
		pkgs.gnugrep
		pkgs.gnused
		pkgs.gnutar
		pkgs.gzip
		pkgs.bzip2
		pkgs.xz
		pkgs.libarchive
		pkgs.brotli
		pkgs.curl
		pkgs.git
		pkgs.mercurial
		pkgs.jujutsu
		pkgs.just
		pkgs.jq
		pkgs.ripgrep
		pkgs.nix
		pkgs.cachix
		pkgs.actionlint
		pkgs.python3
		pkgs.uv
		pkgs.sqlite
		pkgs.zstd
		pkgs.cargo-deny

		# Tools used by the upstream functional scripts in the VM.
		pkgs.file
		pkgs.openssl
		pkgs.graphviz
		pkgs.unzip
		pkgs.lsof
		pkgs.expect

		# Native noxios Settings desktop compilation.
		pkgs.fontconfig
		pkgs.freetype
		pkgs.libxkbcommon
		pkgs.libx11
		pkgs.libxcb
		pkgs.vulkan-loader
		pkgs.wayland
		pkgs.desktop-file-utils

		# System call faults in the Settings tests.
		pkgs.strace

		# Evaluator profiling.
		pkgs.perf

		# VM disk inspection and the reference VM's monitor connection.
		pkgs.qemu_kvm
		pkgs.socat
	];
}
