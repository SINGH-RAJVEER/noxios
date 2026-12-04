#!/usr/bin/env python3
"""Regenerate the embedded modern help pages using the pinned CppNix binary."""

import argparse
import json
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent.parent
OUTPUT = ROOT / "crates/noxi-commands/src/nix/help-pages.json.zst"


def command_paths(node, path=()):
	yield path
	for name, subcommand in sorted(node.get("commands", {}).items()):
		yield from command_paths(subcommand, (*path, name))


def main():
	parser = argparse.ArgumentParser(description=__doc__)
	parser.add_argument("nix", type=Path, help="the pinned CppNix 2.35.2 executable")
	nix = parser.parse_args().nix.absolute()

	with tempfile.TemporaryDirectory() as home:
		env = {
			"HOME": home,
			"NIX_CONF_DIR": home,
			"LC_ALL": "C.UTF-8",
			"NIX_CONFIG": "experimental-features = nix-command",
		}

		def call(*args, raw=False):
			return subprocess.check_output(
				[nix, *args],
				env={**env, "_NIX_TEST_RAW_MARKDOWN": "1" if raw else "0"},
			)

		if call("--version").strip() != b"nix (Nix) 2.35.2":
			parser.error("the help pages require CppNix 2.35.2")

		pages = {
			"nix": [call("--offline", "--help", raw=raw).decode() for raw in (False, True)],
		}
		for path in command_paths(json.loads(call("__dump-cli"))["args"]):
			page = "nix3-" + "-".join(path) if path else "nix-help-root"
			pages[page] = [
				call("--offline", "help", *path, raw=raw).decode()
				for raw in (False, True)
			]

	data = json.dumps(pages, ensure_ascii=False, separators=(",", ":")).encode()
	subprocess.run(["zstd", "-q", "-f", "-19", "-o", OUTPUT], input=data, check=True)


if __name__ == "__main__":
	main()
