# Machine applications of noxios Settings on a running NixOS system: they stay
# through an ordinary rebuild and a reboot, and changing them switches no
# system. The packages are the small set of the Settings tests, so nothing is
# downloaded in the guest.
{
	path,
	pkgsStatic,
	runCommand,
	settings,
	nixReference,
	testers,
}:
let
	packages = version: runCommand "applications-nixpkgs-${version}" { } ''
		mkdir $out
		substitute ${../../../crates/settings/noxios-settings-cli/tests/fixtures/packages.nix} $out/default.nix \
			--replace-fail @busybox@ ${pkgsStatic.busybox}/bin/busybox \
			--replace-fail @version@ ${version}
	'';
in
testers.runNixOSTest ({ lib, ... }: {
	name = "noxios-settings-applications";

	node.specialArgs = { inherit packages path settings nixReference; };

	nodes = {
		machine = { nodes, ... }: {
			imports = [ ./machine.nix ];
			# What the rebuild switches to, built ahead: the guest is offline.
			system.extraDependencies = [ nodes.rebuilt.system.build.toplevel (packages "2.0") ];
			nix.nixPath = [ "nixpkgs=${packages "1.0"}" ];
		};
		# Never started. Another host name and a newer channel, as a rebuild
		# after an update brings.
		rebuilt = {
			imports = [ ./machine.nix ];
			networking.hostName = lib.mkForce "rebuilt";
			nix.nixPath = [ "nixpkgs=${packages "2.0"}" ];
		};
	};

	testScript = { nodes, ... }:
		"REBUILT = \"${nodes.rebuilt.system.build.toplevel}\"\n"
		+ builtins.readFile ./test-script.py;
})
