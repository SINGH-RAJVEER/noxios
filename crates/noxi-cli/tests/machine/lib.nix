let
	busybox = builtins.appendContext "@busybox@" { "@busybox@".path = true; };
in rec {
	run = name: script: attrs: derivation ({
		inherit name;
		system = "@system@";
		builder = "${busybox}/bin/busybox";
		args = [ "sh" "-ec" "b=$builder; ${script}" ];
	} // attrs);
	package = name: attrs: run name ''
		echo "making $name"
		$b mkdir -p $out/bin
		echo "$name" > $out/bin/tool
	'' attrs;
	broken = name: run name ''
		echo '@nix { "action": "setPhase", "phase": "buildPhase" }' >&2
		echo "compiling $name"
		echo "$name.c:3: error: expected ';'"
		exit 2
	'' { };
	unit = name: text: run "unit-${name}" ''
		$b mkdir -p $out
		echo "$text" > "$out/$unitName"
	'' { inherit text; unitName = name; };
	# `files` are texts by their path below the toplevel.
	system = { units ? { }, packages ? [ ], files ? { }, extra ? { } }: let
		path = run "system-path" ''
			$b mkdir -p $out/bin
			for p in $pkgs; do $b ln -s $p $out/bin/; done
		'' { pkgs = packages; preferLocalBuild = true; allowSubstitutes = false; };
		systemUnits = run "system-units" ''
			$b mkdir -p $out
			for u in $units; do for f in $u/*; do $b ln -s $f $out/; done; done
		'' { units = map (n: unit n units.${n}) (builtins.attrNames units); };
	in run "nixos-system-test-1.0" ''
		$b mkdir -p $out/bin $out/etc/systemd
		$b ln -s $path $out/sw
		$b ln -s $systemUnits $out/etc/systemd/system
		echo "#!/bin/sh" > $out/bin/switch-to-configuration
		$b chmod +x $out/bin/switch-to-configuration
		${builtins.concatStringsSep "\n" (map (name: ''
			$b mkdir -p $out/${builtins.dirOf name}
			echo '${files.${name}}' > $out/${name}
		'') (builtins.attrNames files))}
	'' ({ inherit path systemUnits; } // extra);
}
