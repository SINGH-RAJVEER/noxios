"""Raise the versions a merge into main releases, or check that they are raised.

A release takes every crate that changed since the base, every crate that
requires one of them, and always `noxi`, whose version names the release.
"""

import argparse
import json
import pathlib
import re
import subprocess
import sys
import tomllib


ROOT = pathlib.Path(__file__).resolve().parents[1]
RELEASE_CRATE = "noxi"


def git(*args):
	return subprocess.check_output(["git", *args], cwd=ROOT, text=True)


def next_patch(version):
	if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
		raise ValueError(f"Only stable major.minor.patch releases are supported: {version}")
	major, minor, patch = version.split(".")
	return f"{major}.{minor}.{int(patch) + 1}"


def workspace(metadata, root=ROOT):
	"""The workspace crates by name. Requirements name only crates of the
	workspace that are required by version; a path-only one is not published."""
	members = set(metadata["workspace_members"])
	crates = {}
	for package in metadata["packages"]:
		if package["id"] not in members:
			continue
		crates[package["name"]] = {
			"version": package["version"],
			"directory": pathlib.Path(package["manifest_path"]).parent.relative_to(root).as_posix(),
			"published": package["publish"] is None or "crates-io" in package["publish"],
			"requires": {item["name"] for item in package["dependencies"] if item.get("path") and item["req"] != "*"},
		}
	return crates


def base_versions(crates, read):
	"""The version of each crate at the base. New crates are left out."""
	versions = {}
	for name, crate in crates.items():
		manifest = read(f"{crate['directory']}/Cargo.toml")
		package = tomllib.loads(manifest)["package"] if manifest is not None else {}
		if package.get("name") == name and isinstance(package["version"], str):
			versions[name] = package["version"]
	return versions


def owners(crates, files):
	"""The crates that contain `files`. Crates can lie inside each other."""
	directories = {crate["directory"]: name for name, crate in crates.items()}
	found = set()
	for file in files:
		owner = next((directories[parent.as_posix()] for parent in pathlib.PurePosixPath(file).parents if parent.as_posix() in directories), None)
		if owner:
			found.add(owner)
	return found


def released(crates, base, files):
	"""The new version of every crate the release has to raise."""
	pending = [RELEASE_CRATE, *owners(crates, files)]
	names = set()
	while pending:
		name = pending.pop()
		if name in names or not crates[name]["published"]:
			continue
		names.add(name)
		pending.extend(other for other, crate in crates.items() if name in crate["requires"])
	return {name: next_patch(base[name]) for name in sorted(names) if name in base}


def problems(crates, base, raised):
	found = []
	for name, crate in sorted(crates.items()):
		if not crate["published"] or name not in base:
			continue
		allowed = [raised[name]] if name in raised else [base[name], next_patch(base[name])]
		if crate["version"] not in allowed:
			found.append(f"{name} is {crate['version']}, expected {' or '.join(allowed)}")
	return found


def raise_manifest(text, directory, own, directories):
	"""`text` with the package version `own` and the versions of required
	crates, given by directory, replaced."""
	units = re.split(r"(?m)^(?=\[)", text)
	for index, unit in enumerate(units):
		if own and unit.startswith("[package]"):
			units[index] = re.sub(r'(?m)^version = "[^"]*"', f'version = "{own}"', unit, count=1)
			continue
		table = re.match(r"\[[^\]]*dependencies\.[^\]]+\]", unit)
		parts = [unit] if table else unit.splitlines(keepends=True)
		for at, part in enumerate(parts):
			path = re.search(r'\bpath = "([^"]*)"', part)
			target = path and (directory / path[1]).resolve()
			if target in directories:
				parts[at] = re.sub(r'\bversion = "[^"]*"', f'version = "{directories[target]}"', part, count=1)
		units[index] = "".join(parts)
	return "".join(units)


def apply(crates, raised):
	directories = {(ROOT / crates[name]["directory"]).resolve(): version for name, version in raised.items()}
	for name, crate in crates.items():
		manifest = ROOT / crate["directory"] / "Cargo.toml"
		text = manifest.read_text()
		changed = raise_manifest(text, manifest.parent, raised.get(name), directories)
		if changed != text:
			manifest.write_text(changed)
	table = ROOT / "docs/distribution.md"
	text = table.read_text()
	for name, version in raised.items():
		text = re.sub(rf"(\(https://crates\.io/crates/{re.escape(name)}\) \| )[0-9.]+( \|)", rf"\g<1>{version}\g<2>", text)
	table.write_text(text)
	subprocess.run(["cargo", "update", "--workspace", "--offline"], cwd=ROOT, check=True)


def main():
	parser = argparse.ArgumentParser(description=__doc__)
	parser.add_argument("--base", default="origin/main", help="The commit of the last release (default: origin/main)")
	parser.add_argument("--check", action="store_true", help="Change nothing and fail if a version is missing")
	args = parser.parse_args()
	base = git("rev-parse", "--verify", f"{args.base}^{{commit}}").strip()
	metadata = json.loads(subprocess.check_output(["cargo", "metadata", "--no-deps", "--format-version", "1"], cwd=ROOT, text=True))
	crates = workspace(metadata)
	known = set(git("ls-tree", "-r", "--name-only", base).splitlines())
	versions = base_versions(crates, lambda path: git("show", f"{base}:{path}") if path in known else None)
	files = git("diff", "--name-only", "--no-renames", base).splitlines() + git("ls-files", "--others", "--exclude-standard").splitlines()
	raised = released(crates, versions, files)
	if args.check:
		found = problems(crates, versions, raised)
		if found:
			sys.exit("This merge would not make a complete release. Run `just release-bump`.\n" + "\n".join(found))
	else:
		apply(crates, raised)
	print(json.dumps({"release": raised[RELEASE_CRATE], "versions": raised}, indent="\t"))


if __name__ == "__main__":
	main()
