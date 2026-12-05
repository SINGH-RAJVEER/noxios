# SPDX-License-Identifier: Apache-2.0
# Noxi adaptation of the bootstrap logic in cachix/devenv's bootstrapLib.nix at
# 50b339bab7c7cfefd7786c2ee9f31b2afd6d486c (Apache-2.0).
{ root, yaml, inputs, system, operation }:
let
	lib = inputs.nixpkgs.lib or (import (inputs.nixpkgs.outPath + "/lib"));
	nixpkgsConfig = yaml.nixpkgs or { };
	importModule = reference:
		let
			parts = lib.splitString "/" reference;
			name = builtins.head parts;
			subpath = lib.concatStringsSep "/" (builtins.tail parts);
			path = lib.removePrefix "path:" reference;
			base =
				if lib.hasPrefix "path:" reference then
					/. + (if lib.hasPrefix "/" path then path else root + "/" + path)
				else if lib.hasPrefix "/" reference then /. + reference
				else if lib.hasPrefix "./" reference || lib.hasPrefix "../" reference then /. + (root + "/" + reference)
				else (inputs.${name} or (throw "Unknown devenv input ${name}")).outPath
					+ lib.optionalString (subpath != "") "/${subpath}";
		in
		if lib.hasSuffix ".nix" reference then [ base ] else localModules base;
	localModules = base:
		[ (base + "/devenv.nix") ]
		++ lib.optional (builtins.pathExists (base + "/devenv.local.nix")) (base + "/devenv.local.nix");
	overlays = lib.concatLists (lib.mapAttrsToList
		(name: spec: map (overlay: inputs.${name}.overlays.${overlay}) (spec.overlays or [ ]))
		yaml.inputs);
	pkgs = import inputs.nixpkgs.outPath {
		inherit system overlays;
		config = {
			allowUnfree = nixpkgsConfig.allow_unfree or (yaml.allow_unfree or false);
			allowBroken = nixpkgsConfig.allow_broken or (yaml.allow_broken or false);
			permittedInsecurePackages = nixpkgsConfig.permitted_insecure_packages or [ ];
		};
	};
	project = lib.evalModules {
		class = "devenv";
		specialArgs = inputs // { inherit inputs; };
		modules = [
			(inputs.devenv.modules + "/top-level.nix")
			({ config, ... }: {
				_module.args.pkgs = pkgs.appendOverlays (config.overlays or [ ]);
				_module.args.secretspec = null;
				_module.args.devenvPrimops = { };
				devenv.root = root;
				devenv.dotfile = root + "/.devenv";
				devenv.cli.version = "2.4.1";
				devenv.tmpdir = "/tmp";
				devenv.warnOnNewVersion = lib.mkDefault false;
			})
		] ++ lib.concatMap importModule (yaml.imports or [ ]) ++ localModules (/. + root);
	};
	config = project.config;
in
if operation == "show" then {
	inherit system;
	packages = map (package: package.name) config.packages;
	scripts = builtins.attrNames config.scripts;
} else config.shell
