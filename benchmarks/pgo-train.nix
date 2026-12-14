# Profile-guided optimization training workload. It requests none of the
# results EVAL-07 and EVAL-08 measure and evaluates no Home Manager, but the
# evaluator code it exercises is shared: stdenv, the NixOS module system and
# common dependencies such as curl and perl are evaluated by all of them.
# Check a change to this file against a held-out workload in neither set.
{ nixpkgs }:
let
	pkgs = import nixpkgs { system = "x86_64-linux"; };
	server = import "${nixpkgs}/nixos/lib/eval-config.nix" {
		system = "x86_64-linux";
		modules = [
			({ ... }: {
				system.stateVersion = "26.05";
				networking.hostName = "noxi-training";
				fileSystems."/" = { device = "/dev/vda1"; fsType = "ext4"; };
				boot.loader.systemd-boot.enable = true;
				services.nginx.enable = true;
				services.nginx.virtualHosts."example.org".root = "/var/www";
				services.postgresql.enable = true;
				services.openssh.enable = true;
				services.prometheus.exporters.node.enable = true;
				networking.firewall.allowedTCPPorts = [ 80 443 ];
				users.users.training = { isNormalUser = true; extraGroups = [ "wheel" ]; };
				environment.systemPackages = [ pkgs.htop pkgs.jq ];
			})
		];
	};
in
[
	server.config.system.build.toplevel.drvPath
	pkgs.nodejs.drvPath
	pkgs.vim.drvPath
	pkgs.ffmpeg.drvPath
	pkgs.perl.outPath
	pkgs.curl.drvPath
	(builtins.length (pkgs.lib.attrNames pkgs.haskellPackages))
	(builtins.toJSON (pkgs.lib.mapAttrs (n: v: builtins.typeOf v) pkgs.lib.strings))
]
