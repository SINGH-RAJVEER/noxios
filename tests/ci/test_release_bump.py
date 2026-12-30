import importlib.util
import pathlib
import unittest


spec = importlib.util.spec_from_file_location("release_bump", pathlib.Path(__file__).resolve().parents[2] / "scripts/release-bump.py")
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)


def crate(directory, *requires, version="0.0.2", published=True):
	return {"version": version, "directory": directory, "published": published, "requires": set(requires)}


CRATES = {
	"noxi": crate("crates/cli", "commands"),
	"commands": crate("crates/commands", "eval"),
	"eval": crate("crates/eval", "macros"),
	"macros": crate("crates/eval/macros"),
	"hash": crate("crates/hash"),
	"tests": crate("crates/tests", "hash", published=False),
}
BASE = {name: "0.0.2" for name in CRATES}


class ReleaseBumpTests(unittest.TestCase):
	def test_every_merge_releases_noxi(self):
		self.assertEqual(release.released(CRATES, BASE, ["README.md"]), {"noxi": "0.0.3"})

	def test_dependents_are_released_with_a_changed_crate(self):
		self.assertEqual(set(release.released(CRATES, BASE, ["crates/eval/src/lib.rs"])), {"commands", "eval", "noxi"})
		self.assertEqual(set(release.released(CRATES, BASE, ["crates/eval/macros/src/lib.rs"])), {"commands", "eval", "macros", "noxi"})

	def test_unpublished_crates_are_not_released(self):
		self.assertEqual(set(release.released(CRATES, BASE, ["crates/tests/a.rs", "crates/hash/a.rs"])), {"hash", "noxi"})

	def test_new_crates_keep_their_first_version(self):
		base = {name: version for name, version in BASE.items() if name != "hash"}
		self.assertEqual(release.released(CRATES, base, ["crates/hash/a.rs"]), {"noxi": "0.0.3"})
		self.assertNotIn("hash", " ".join(release.problems(CRATES, base, {})))

	def test_check_wants_exactly_one_patch(self):
		raised = {"noxi": "0.0.3"}
		self.assertEqual(release.problems(CRATES, BASE, raised), ["noxi is 0.0.2, expected 0.0.3"])
		for version, count in [("0.0.3", 0), ("0.0.4", 1), ("0.1.0", 1)]:
			with self.subTest(version=version):
				crates = CRATES | {"noxi": crate("crates/cli", version=version)}
				self.assertEqual(len(release.problems(crates, BASE, raised)), count)

	def test_base_version_needs_the_same_crate(self):
		manifests = {"crates/hash/Cargo.toml": '[package]\nname = "hash"\nversion = "0.0.7"\n', "crates/eval/Cargo.toml": '[package]\nname = "old"\nversion = "0.0.1"\n'}
		self.assertEqual(release.base_versions(CRATES, manifests.get), {"hash": "0.0.7"})

	def test_manifest_edits_touch_only_released_versions(self):
		text = "\n".join([
			"[package]",
			'name = "commands"',
			'version = "0.0.2"',
			"",
			"[dependencies]",
			'eval = { path = "../eval", version = "0.0.2" }',
			'macros = { package = "eval-macros", version = "0.0.2", path = "../eval/macros" }',
			'other = { version = "0.0.2" }',
			"",
			"[dev-dependencies]",
			'support = { path = "../eval" }',
			"",
			"[dev-dependencies.derive]",
			'package = "eval"',
			'version = "0.0.2"',
			'path = "../eval"',
			"",
		])
		directory = pathlib.Path("/work/crates/commands")
		changed = release.raise_manifest(text, directory, "0.0.3", {pathlib.Path("/work/crates/eval"): "0.0.5"})
		differing = [new for old, new in zip(text.splitlines(), changed.splitlines(), strict=True) if old != new]
		self.assertEqual(differing, ['version = "0.0.3"', 'eval = { path = "../eval", version = "0.0.5" }', 'version = "0.0.5"'])


if __name__ == "__main__":
	unittest.main()
