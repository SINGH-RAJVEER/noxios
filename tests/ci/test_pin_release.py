import argparse
import importlib.util
import io
import pathlib
import unittest
import urllib.error
from unittest import mock


spec = importlib.util.spec_from_file_location("pin_release", pathlib.Path(__file__).resolve().parents[2] / "scripts/pin-release.py")
pin = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pin)


def path(package, version, digest="a"):
	return f"/nix/store/{digest * 32}-{package}-{version}"


def revision(store_path, orphaned=False):
	return {"storePath": store_path, "orphaned": orphaned}


NOXI = "stable-noxi-x86_64-linux"
REPLACEMENT = "stable-noxi-replacement-x86_64-linux"
BUILDS = [("noxi", path("noxi-preview", "0.0.10")), ("noxi-replacement", path("noxi-replacement-provisional", "0.0.10"))]


class PinReleaseTests(unittest.TestCase):
	def names(self, pins):
		return [name for name, _ in pin.plan("stable", "x86_64-linux", BUILDS, pins)[0]]

	def test_each_package_has_its_own_pin(self):
		wanted, skipped = pin.plan("stable", "x86_64-linux", BUILDS, {})
		self.assertEqual(wanted, [(NOXI, BUILDS[0][1]), (REPLACEMENT, BUILDS[1][1])])
		self.assertEqual(skipped, [])

	def test_a_retry_pins_only_what_is_missing(self):
		self.assertEqual(self.names({NOXI: revision(BUILDS[0][1])}), [REPLACEMENT])

	def test_a_later_release_keeps_its_pin(self):
		for version, expected in [("0.0.9", [NOXI, REPLACEMENT]), ("0.0.11", [REPLACEMENT]), ("0.1.0", [REPLACEMENT])]:
			with self.subTest(version=version):
				self.assertEqual(self.names({NOXI: revision(path("noxi-preview", version, "b"))}), expected)

	def test_a_pin_whose_path_is_gone_is_set_again(self):
		self.assertEqual(self.names({NOXI: revision("/nix/store/" + "b" * 32, orphaned=True)}), [NOXI, REPLACEMENT])

	def test_missing_paths_are_refused(self):
		self.assertEqual(pin.build(f"noxi={BUILDS[0][1]}"), BUILDS[0])
		for argument in ["noxi=", BUILDS[0][1], "noxi=/nix/store/short-noxi-0.0.1", f"noxi={path('noxi', 'preview')}"]:
			with self.subTest(argument=argument), self.assertRaises(argparse.ArgumentTypeError):
				pin.build(argument)

	def test_unreadable_pins_are_not_an_empty_list(self):
		for code, requests in [(403, 1), (503, 4)]:
			error = urllib.error.HTTPError(pin.PINS, code, "", {}, io.BytesIO())
			self.addCleanup(error.close)
			with self.subTest(code=code), mock.patch.object(pin.urllib.request, "urlopen", side_effect=error) as urlopen, mock.patch.object(pin.time, "sleep"):
				self.assertRaises(urllib.error.HTTPError, pin.current_pins)
				self.assertEqual(urlopen.call_count, requests)

	def test_pins_are_read_with_an_accepted_user_agent(self):
		body = io.BytesIO(b'[{"name": "a", "lastRevision": {"revision": 1}}]')
		with mock.patch.object(pin.urllib.request, "urlopen", return_value=body) as urlopen:
			self.assertEqual(pin.current_pins(), {"a": {"revision": 1}})
		self.assertIn("noxi", urlopen.call_args.args[0].get_header("User-agent"))

	def test_history_is_bounded(self):
		self.assertEqual(pin.pin_command(NOXI, BUILDS[0][1], "stable")[-2:], ["--keep-revisions", "10"])

	def test_everything_is_fetched_before_the_first_pin(self):
		arguments = ["pin-release.py", "--channel", "stable", "--system", "x86_64-linux", *(f"{package}={store_path}" for package, store_path in BUILDS)]
		with (
			mock.patch.object(pin.sys, "argv", arguments),
			mock.patch.dict(pin.os.environ, {"CACHIX_AUTH_TOKEN": "token"}),
			mock.patch.object(pin, "current_pins", return_value={}),
			mock.patch.object(pin.subprocess, "run") as run,
			mock.patch("builtins.print"),
		):
			pin.main()
		self.assertEqual([call.args[0][0] for call in run.call_args_list], ["nix-store", "nix-store", "cachix", "cachix"])
		self.assertTrue(all(call.kwargs == {"check": True} for call in run.call_args_list))


if __name__ == "__main__":
	unittest.main()
