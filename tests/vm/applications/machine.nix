{
	lib,
	path,
	settings,
	nixReference,
	...
}:
{
	# The disk image of the original has no room for a second generation.
	disabledModules = [ "virtualisation/qemu-vm.nix" ];
	imports = [ (import ../../../nix/qualification-qemu-vm.nix { nixpkgs = toString path; }) ];

	virtualisation = {
		memorySize = 2048;
		# Boots what the disk's boot loader names, so a reboot starts the
		# generation that the rebuild made the default.
		useBootLoader = true;
		mountHostNixStore = false;
		writableStore = false;
	};
	boot.loader.grub.enable = true;

	# Test machines leave these out.
	system.switch.enable = true;
	system.tools.nixos-rebuild.enable = true;

	nix = {
		package = nixReference;
		settings = {
			substituters = lib.mkForce [ ];
			# The packages name their builder by its path alone.
			sandbox = false;
		};
	};

	users.users.admin = {
		isNormalUser = true;
		extraGroups = [ "wheel" ];
	};
	users.users.tester.isNormalUser = true;
	security.sudo.wheelNeedsPassword = false;

	environment = {
		systemPackages = [ settings ];
		variables = {
			NOXIOS_SETTINGS_CONFIG_DIR = "/etc/settings-test";
			NOXIOS_SETTINGS_ENGINE_DIR = "${nixReference}/bin";
		};
		# What `apps --machine connect` adds to a configuration.
		profiles = [ "/nix/var/nix/profiles/noxios-applications" ];
		etc."settings-test/configuration.nix".text = "{ ... }: { }\n";
	};
	system.stateVersion = "26.05";
}
