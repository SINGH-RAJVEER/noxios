# The receiver of noxi's usage counts, and its tests.
{ pkgs }:
let
	inherit (pkgs) lib;
	version = (lib.importJSON ../telemetry-server/package.json).version;
	source = lib.fileset.toSource {
		root = ../.;
		fileset = lib.fileset.unions [
			../telemetry-server
			../crates/noxi-telemetry/fixtures
		];
	};
	command = name: script: pkgs.writeShellScriptBin name ''
		exec ${lib.getExe pkgs.bun} ${source}/telemetry-server/src/${script} "$@"
	'';
in
{
	package = pkgs.symlinkJoin {
		name = "noxi-telemetry-server-${version}";
		paths = [
			(command "noxi-telemetry-server" "main.ts")
			(command "noxi-telemetry-report" "report.ts")
		];
		meta.mainProgram = "noxi-telemetry-server";
	};
	check = pkgs.runCommand "noxi-telemetry-server-tests" { nativeBuildInputs = [ pkgs.bun ]; } ''
		cd ${source}/telemetry-server
		HOME="$TMPDIR" bun test
		touch "$out"
	'';
}
