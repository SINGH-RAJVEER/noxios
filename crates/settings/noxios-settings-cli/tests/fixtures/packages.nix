# A package set with the shape of nixpkgs and one package for each case the
# tests ask about. `@busybox@` and `@version@` are filled in by the tests.
{
	system,
	config ? { },
	overlays ? [ ],
}:
let
	allowed =
		package:
		if package.meta.broken or false && !(config.allowBroken or false) then
			throw "Package '${package.name}' is marked as broken, refusing to evaluate."
		else if
			package.meta.unfree or false
			&& !(config.allowUnfree or false || (config.allowUnfreePredicate or (_: false)) package)
		then
			throw "Package '${package.name}' has an unfree license, refusing to evaluate."
		else if
			package.meta.knownVulnerabilities or [ ] != [ ]
			&& !(
				(config.allowInsecurePredicate or (_: false)) package
				|| builtins.elem package.name (config.permittedInsecurePackages or [ ])
			)
		then
			throw "Package '${package.name}' is marked as insecure, refusing to evaluate."
		else
			true;
	shell =
		attrs: script:
		derivation (
			{
				inherit system;
				builder = "@busybox@";
				args = [
					"sh"
					"-c"
					"set -e; bb=@busybox@; ${script}"
				];
			}
			// attrs
		);
	tool =
		{
			pname,
			version ? "@version@",
			executable ? pname,
			extra ? { },
			meta ? { },
			script ? "$bb mkdir -p $out/bin; $bb printf '#!@busybox@ sh\\necho ${pname} ${version}\\n' > $out/bin/${executable}; $bb chmod +x $out/bin/${executable}",
		}:
		let
			full = {
				description = "Fixture ${pname}";
				mainProgram = executable;
				license = {
					shortName = "mit";
					free = true;
				};
				maintainers = [ { name = "Fixture Maintainer"; } ];
				platforms = [ system ];
			}
			// meta;
			built = shell (
				{
					name = "${pname}-${version}";
					inherit pname version;
				}
				// extra
			) script;
			package = built // {
				inherit pname version;
				meta = full;
				name = "${pname}-${version}";
			};
		in
		package
		// {
			drvPath = builtins.seq (allowed package) built.drvPath;
			outPath = builtins.seq (allowed package) built.outPath;
		};
	aliases = {
		seek = packages.finder;
		gone = throw "'gone' has been removed because upstream stopped, use 'finder' instead";
	};
	packages = {
		finder = tool { pname = "finder"; };
		finder-ng = tool {
			pname = "finder-ng";
			executable = "finder";
		};
		# Another package with the same name, for a command of its own.
		finder_2 = tool {
			pname = "finder";
			executable = "finder2";
		};
		# The attribute, the package, and the command have three names.
		dnsutils = tool {
			pname = "bind";
			executable = "dig";
		};
		haskellPackages = {
			recurseForDerivations = true;
			"3d-view" = tool { pname = "3d-view"; };
		};
		viewer = tool { pname = "viewer"; };
		# Takes its version from a package that nixpkgs warns about.
		veneer =
			let
				inner = builtins.warn "libinner is deprecated, use 'viewer' instead" packages.viewer;
			in
			tool {
				pname = "veneer";
				version = inner.version;
				extra.dependency = inner;
			};
		orphan = tool {
			pname = "orphan";
			meta.maintainers = [ ];
		};
		wrecked = tool {
			pname = "wrecked";
			executable = "finder";
			meta.broken = true;
		};
		closed = tool {
			pname = "closed";
			meta = {
				unfree = true;
				license = {
					shortName = "unfree";
					free = false;
				};
			};
		};
		leaky = tool {
			pname = "leaky";
			meta.knownVulnerabilities = [ "CVE-2000-0001: fixture" ];
		};
		# Depends on a package by a name nixpkgs warns about.
		consumer = tool {
			pname = "consumer";
			extra.dependency = builtins.warn "'oldviewer' has been renamed to 'viewer'" packages.viewer;
		};
		# Named with ordinary words, which other packages' warnings use.
		file = tool {
			pname = "file";
			extra.dependency = builtins.warn "the 'src' file of oldviewer has been renamed to 'viewer'" packages.viewer;
		};
		# Its own warning does not spell its name.
		node_18 = builtins.warn "Node.js 18 reached its end of life:\nuse 'finder' instead" (tool {
			pname = "node";
		});
		asserted = throw "asserted needs a newer kernel here";
		outrun = throw "kernel 5.4 is no longer supported, boot a newer kernel";
		# It has a file of that name, which cannot be run.
		husk = tool {
			pname = "husk";
			script = "$bb mkdir -p $out/bin; echo finder > $out/bin/finder; $bb ln -s $out/absent $out/bin/dangling";
		};
		elsewhere = tool {
			pname = "elsewhere";
			meta.platforms = [ "riscv64-linux" ];
		};
		failing = tool {
			pname = "failing";
			script = "echo the fixture build fails; exit 1";
		};
		# The executable is in an output that is not installed by default.
		resolver = tool {
			pname = "resolver";
			extra.outputs = [
				"out"
				"tools"
			];
			script = "$bb mkdir -p $out/share $tools/bin; $bb printf '#!@busybox@ sh\\necho lookup\\n' > $tools/bin/lookup; $bb chmod +x $tools/bin/lookup";
			meta.outputsToInstall = [ "out" ];
		};
		appendOverlays = _: packages;
		writeTextDir =
			path: text:
			shell {
				name = baseNameOf path;
				inherit text;
				passAsFile = [ "text" ];
			} "$bb mkdir -p $out/$($bb dirname ${path}); $bb cat $textPath > $out/${path}";
		# Links a directory only one package has as a whole, as nixpkgs does.
		buildEnv =
			{
				name,
				paths,
				...
			}:
			shell { inherit name paths; } ''
				$bb mkdir -p $out
				for path in $paths; do
					for dir in $($bb ls $path); do
						if [ ! -e $out/$dir ]; then
							$bb ln -s $path/$dir $out/$dir
							continue
						fi
						if [ -L $out/$dir ]; then
							first=$($bb readlink $out/$dir)
							$bb rm $out/$dir
							$bb mkdir $out/$dir
							for entry in $($bb ls $first); do $bb ln -s $first/$entry $out/$dir/$entry; done
						fi
						for entry in $($bb ls $path/$dir); do $bb ln -s $path/$dir/$entry $out/$dir/$entry; done
					done
				done
			'';
	};
in
packages // (if config.allowAliases or true then aliases else { })
