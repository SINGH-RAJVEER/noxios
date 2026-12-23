# Systems with a boot loader installer in the shape of NixOS's own, for the
# boot partition `boot`. Kernels and initrds are packages with one file.
{ lib, boot }: rec {
	file = name: kib: lib.run name ''
		$b mkdir $out
		$b dd if=/dev/zero of=$out/image bs=1024 count=${toString kib}
	'' { };
	# Without the tabs of this file, which Nix keeps.
	text = name: content: lib.run name ''
		$b mkdir -p $out/bin
		echo "$content" > $out/bin/$name
	'' { content = builtins.replaceStrings [ "\t" ] [ "" ] content; };
	system = installer: { kernel, initrd, specialisation ? null }: lib.run "nixos-system-test-1.0" ''
		$b mkdir -p $out/bin $out/etc/systemd/system $out/specialisation
		echo "#!/bin/sh
		export INSTALL_BOOTLOADER='$installer'" > $out/bin/switch-to-configuration
		$b chmod +x $out/bin/switch-to-configuration
		echo "$spec" > $out/boot.json
		$b ln -s $kernel/image $out/kernel
		$b ln -s $initrd/image $out/initrd
		if [ -n "$other" ]; then
			$b mkdir $out/specialisation/other
			$b ln -s $kernel/image $out/specialisation/other/kernel
			$b ln -s $other/image $out/specialisation/other/initrd
		fi
	'' {
		inherit installer kernel initrd;
		other = specialisation;
		spec = builtins.toJSON (bootspec kernel initrd (
			if specialisation == null then { }
			else { other = bootspec kernel specialisation { }; }
		));
	};
	bootspec = kernel: initrd: specialisations: {
		"org.nixos.bootspec.v1" = {
			kernel = "${kernel}/image";
			initrd = "${initrd}/image";
			init = "/init";
			kernelParams = [ ];
			label = "test";
			system = "test";
			toplevel = "/toplevel";
		};
		"org.nixos.specialisation.v1" = specialisations;
	};
	systemdBoot = limit: systemdBootBuilder (text "systemd-boot" ''
			#!/bin/python3 -B
			EFI_SYS_MOUNT_POINT = Path("${boot}")
			BOOT_MOUNT_POINT = Path("${boot}")
			NIXOS_DIR = Path(
			    "/EFI/nixos".strip("/")
			)
			CONFIGURATION_LIMIT = int("${toString limit}")
	'');
	systemdBootBuilder = builder: system "${text "install-systemd-boot.sh" ''
		#!/bin/sh
		${builder}/bin/systemd-boot "$@"
	''}/bin/install-systemd-boot.sh";
	grub = let
		config = lib.run "grub-config.xml" "echo \"$xml\" > $out" {
			xml = builtins.toXML {
				bootPath = boot;
				configurationLimit = 100;
				copyKernels = false;
				font = "";
				splashImage = "";
			};
		};
	in system "${text "install-grub.sh" ''
		#!/bin/sh
		set -e
		export PERL5LIB=/lib
		/bin/perl /install-grub.pl ${config} $@
	''}/bin/install-grub.sh";
	other = system "${text "install-other" "ELF"}/bin/install-other";
}
