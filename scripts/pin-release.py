"""Pin the package builds of a release in the binary cache, so that it keeps them.

Every pin adds a revision, even for the same path, and the cache keeps only the
newest ones. A build that is already pinned is therefore left alone, and so is a
pin that a later release has moved on.
"""

import argparse
import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request


CACHE = "noxios"
PUBLIC_KEY = "noxios.cachix.org-1:sDINeeBObCrgzbHv5/VcgY/hkoNHRli9j44F+fbU9LE="
PINS = f"https://app.cachix.org/api/v1/cache/{CACHE}/pin"
# The releases each channel keeps. Only stable releases exist.
KEEP_REVISIONS = {"stable": 10}


def pin_name(channel, package, system):
	return f"{channel}-{package}-{system}"


def release_version(path):
	"""The version at the end of a store path, or None. The cache leaves the
	name out of a path that it no longer has."""
	version = re.search(r"-([0-9]+)\.([0-9]+)\.([0-9]+)$", path)
	return tuple(map(int, version.groups())) if version else None


def build(argument):
	package, _, path = argument.partition("=")
	if not package or not re.fullmatch(r"/nix/store/[0-9a-z]{32}-[^/\s]+", path) or not release_version(path):
		raise argparse.ArgumentTypeError(f"expected PACKAGE=STORE-PATH of a release, got {argument!r}")
	return package, path


def current_pins():
	"""The newest revision of every pin. A failed request is an error: taking
	it for an empty list would pin a build again."""
	# The API refuses the default user agent of urllib.
	request = urllib.request.Request(PINS, headers={"User-Agent": "noxi-release-ci (https://github.com/SINGH-RAJVEER/noxios)"})
	for attempt in range(4):
		try:
			with urllib.request.urlopen(request, timeout=30) as response:
				return {pin["name"]: pin["lastRevision"] for pin in json.load(response)}
		except urllib.error.HTTPError as error:
			if attempt == 3 or (error.code != 429 and error.code < 500):
				raise
		except (urllib.error.URLError, TimeoutError):
			if attempt == 3:
				raise
		time.sleep(2 ** attempt)


def plan(channel, system, builds, pins):
	"""The pins to set, and the reasons to leave the others alone."""
	wanted, skipped = [], []
	for package, path in builds:
		name = pin_name(channel, package, system)
		current = pins.get(name)
		if current and not current["orphaned"]:
			if current["storePath"] == path:
				skipped.append(f"{name} already has {path}")
				continue
			version = release_version(current["storePath"])
			if version and version > release_version(path):
				skipped.append(f"{name} already has the later {current['storePath']}")
				continue
		wanted.append((name, path))
	return wanted, skipped


def fetch_command(path):
	# `cachix pin` wants the path in the local store. A path without its
	# derivation cannot be built, so this also proves that the upload is there.
	return [
		"nix-store", "--realise", path,
		"--option", "extra-substituters", f"https://{CACHE}.cachix.org",
		"--option", "extra-trusted-public-keys", PUBLIC_KEY,
	]


def pin_command(name, path, channel):
	return ["cachix", "pin", CACHE, name, path, "--keep-revisions", str(KEEP_REVISIONS[channel])]


def main():
	parser = argparse.ArgumentParser(description=__doc__)
	parser.add_argument("--channel", required=True, choices=KEEP_REVISIONS)
	parser.add_argument("--system", required=True)
	parser.add_argument("builds", nargs="+", type=build, metavar="PACKAGE=STORE-PATH")
	args = parser.parse_args()
	if not os.environ.get("CACHIX_AUTH_TOKEN"):
		sys.exit(f"::error::Set CACHIX_AUTH_TOKEN with write access to {CACHE}")
	wanted, skipped = plan(args.channel, args.system, args.builds, current_pins())
	for reason in skipped:
		print(reason, flush=True)
	# Fetch everything first, so that a missing upload changes no pin.
	for _, path in wanted:
		subprocess.run(fetch_command(path), check=True)
	for name, path in wanted:
		subprocess.run(pin_command(name, path, args.channel), check=True)
		print(f"{name} now has {path}", flush=True)


if __name__ == "__main__":
	main()
