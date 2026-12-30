"""Validity and process-lifecycle checks for the differential timing runner."""

import http.client
import json
import os
import sqlite3
from pathlib import Path
import sys
import tempfile
import time
import unittest

from unittest.mock import patch

from fixtures import Fixtures, CacheServer, PACKAGE_PATHS, QUALIFICATION_DRVS, Operation, environment, make_tree, remove_tree, tree_digest
from process import Cgroup, build_launcher, run_process
from run import ROOT, evaluator_verdict, paired_summary, source_identity, verify


class SourceIdentityTests(unittest.TestCase):
	def test_tracks_devenv_inputs(self):
		with tempfile.TemporaryDirectory() as tmp:
			root = Path(tmp)
			(root / ".cargo").mkdir()
			for name in ["Cargo.toml", "Cargo.lock", ".cargo/config.toml", "flake.nix", "flake.lock", "devenv.nix", "devenv.lock"]:
				(root / name).touch()
			before = source_identity(root)
			self.assertIn("rustc ", before["rust_toolchain"])
			(root / "devenv.lock").write_text("{}")
			after = source_identity(root)
			self.assertNotEqual(before["source_tree_sha256"], after["source_tree_sha256"])
			self.assertNotEqual(before["devenv_lock_sha256"], after["devenv_lock_sha256"])


class EvaluatorGateTests(unittest.TestCase):
	def setUp(self):
		self.host = {"status": "passed"}
		self.results = {case: {"reference": {"successful_pairs": 30, "speedup_ci95": [1.1, 1.3],
			"peak_rss_ratio_ci95": [1.02, 1.08]}} for case in ["EVAL-07/default", "EVAL-08/default"]}

	def test_requires_every_lower_bound_above_parity(self):
		self.assertEqual(evaluator_verdict(self.results, self.host, 30)["status"], "passed")
		for case, result in self.results.items():
			for metric in ["speedup_ci95", "peak_rss_ratio_ci95"]:
				with self.subTest(case=case, metric=metric), patch.dict(result["reference"], {metric: [1, 2]}):
					self.assertEqual(evaluator_verdict(self.results, self.host, 30)["status"], "unmet")

	def test_invalid_host_incomplete_pairs_and_missing_memory_cannot_pass(self):
		host = {"status": "invalid", "reasons": ["throttling"]}
		self.assertEqual(evaluator_verdict(self.results, host, 30)["status"], "invalid")
		for invalid in [{"successful_pairs": 29}, {"peak_rss_ratio_ci95": None}, {"speedup_ci95": [1.5, 1.1]}]:
			with patch.dict(self.results["EVAL-07/default"]["reference"], invalid):
				self.assertEqual(evaluator_verdict(self.results, self.host, 30)["status"], "invalid")
		del self.results["EVAL-08/default"]
		self.assertEqual(evaluator_verdict(self.results, self.host, 30)["status"], "invalid")

	def test_small_valid_run_cannot_qualify(self):
		for result in self.results.values():
			result["reference"]["successful_pairs"] = 5
		self.assertEqual(evaluator_verdict(self.results, self.host, 5)["status"], "exploratory")


class OracleTests(unittest.TestCase):
	def test_package_fixture_matches_six_independent_qualification_paths(self):
		qualification = (ROOT / "crates/noxi-commands/tests/instantiate.rs").read_text()
		cases = qualification.split("fn matches_reference_nixpkgs_paths()", 1)[1].split("];", 1)[0]
		self.assertEqual(len(PACKAGE_PATHS), 6)
		for attr, path in PACKAGE_PATHS.items():
			self.assertIn(f'"{attr}", "{path}"', " ".join(cases.split()))
		with tempfile.TemporaryDirectory() as temp, patch("fixtures.locked_nixpkgs", return_value="/nixpkgs"):
			root = Path(temp)
			fixture = Fixtures(root / "fixture", root, None, 32, 1729, 60, "EVAL-07")
			op = fixture.prepare("EVAL-07", root / "state", root, root / "launcher")
			self.assertEqual(op.args[:4], ["--eval", "--strict", "--json", "--expr"])
			self.assertEqual(op.args[-1].split("[ ")[1].split(" ]")[0].split(), ["pkgs." + name for name in PACKAGE_PATHS])
			self.assertEqual(op.expected, list(PACKAGE_PATHS.values()))

	def test_module_fixture_matches_path_qualification(self):
		qualification = (ROOT / "crates/noxi-commands/tests/instantiate.rs").read_text()
		expression = qualification.split('const QUALIFICATION_SYSTEM: &str = r#"', 1)[1].split('"#;', 1)[0]
		fixture = (ROOT / "benchmarks/eval-08.nix").read_text()
		# Ignore indentation and the benchmark's introductory comment only.
		fixture = "\n".join(line for line in fixture.splitlines() if not line.startswith("#"))
		self.assertEqual(expression.split(), fixture.split())
		for path in QUALIFICATION_DRVS:
			self.assertIn(path, qualification)

	def test_individual_module_outputs_keep_independent_oracles(self):
		with tempfile.TemporaryDirectory() as temp, patch("fixtures.qualification_inputs", return_value=("/nixpkgs", "/home-manager")):
			root = Path(temp)
			fixture = Fixtures(root / "fixture", root, None, 32, 1729, 60, "EVAL-08")
			for index, name in enumerate(["system", "vm", "module", "standalone"]):
				op = fixture.prepare("EVAL-08", root / name, root, root / "launcher", name)
				self.assertEqual(op.expected, QUALIFICATION_DRVS[index])
				self.assertEqual(op.args[:4], ["--eval", "--strict", "--json", "--expr"])
				self.assertNotIn("--apply", op.args)
				self.assertTrue(op.args[-1].startswith("builtins.elemAt (import "))
				self.assertTrue(op.args[-1].endswith(f") {index}"))

	def result(self, root, stdout=b"42", stderr=b"", exit_code=0):
		(root / "stdout").write_bytes(stdout)
		(root / "stderr").write_bytes(stderr)
		return {"stdout_path": str(root / "stdout"), "stderr_path": str(root / "stderr"),
			"exit_code": exit_code, "timed_out": False, "launcher_ready": True, "unexpected_survivors": False}

	def test_fast_failure_and_wrong_forcing_are_never_success(self):
		with tempfile.TemporaryDirectory() as temp:
			root = Path(temp)
			fixture = type("Fixture", (), {"root": root})()
			op = Operation("nix-instantiate", [], {}, root, "json", {"nested": [1, 2, 3]})
			failed = verify(self.result(root, b"", b"parse error", 1), op, fixture, root / "state", "")
			self.assertEqual(failed["status"], "failed")
			unforced = verify(self.result(root, b'{"nested":null}'), op, fixture, root / "state", "")
			self.assertEqual(unforced["status"], "mismatch")
			valid = verify(self.result(root, b'{"nested":[1,2,3]}'), op, fixture, root / "state", "")
			self.assertEqual(valid["status"], "passed")

	def test_signal_and_surviving_processes_are_not_success(self):
		with tempfile.TemporaryDirectory() as temp:
			root = Path(temp)
			fixture = type("Fixture", (), {"root": root})()
			op = Operation("program", [], {}, root, "json", 42)
			result = self.result(root, exit_code=-9)
			self.assertEqual(verify(result, op, fixture, root, "")["status"], "failed")
			result = self.result(root)
			result["unexpected_survivors"] = True
			self.assertEqual(verify(result, op, fixture, root, "")["status"], "invalid_sample")

	def test_exact_output_retains_json_bytes_and_diagnostics(self):
		with tempfile.TemporaryDirectory() as temp:
			root = Path(temp)
			fixture = type("Fixture", (), {"root": root})()
			op = Operation("nix-instantiate", [], {}, root, "json", {"value": 42})
			def check(stdout):
				return verify(self.result(root, stdout), op, fixture, root, "", exact_output=True)["actual"]
			self.assertNotEqual(check(b'{"value":42}'), check(b'{ "value": 42 }\n'))
			# The failure oracle used to discard diagnostics entirely.
			op = Operation("nix-store", [], {}, root, "failure", expected_exit=1, root=root, paths=[])
			first = verify(self.result(root, b"", b"signature rejected", 1), op, fixture, root, "", exact_output=True)
			second = verify(self.result(root, b"", b"signature rejected differently", 1), op, fixture, root, "", exact_output=True)
			self.assertEqual(first["status"], "passed")
			self.assertEqual(second["status"], "passed")
			self.assertNotEqual(first["actual"], second["actual"])

	def test_cache_server_protocol_controls_connection_lifetime(self):
		with tempfile.TemporaryDirectory() as temp:
			root = Path(temp)
			(root / "body").write_bytes(b"archive bytes")
			for protocol, version, closes in [("HTTP/1.0", 10, True), ("HTTP/1.1", 11, False)]:
				with self.subTest(protocol=protocol):
					server = CacheServer(root, protocol)
					connection = http.client.HTTPConnection("127.0.0.1", server.server.server_port, timeout=2)
					try:
						for _ in range(2):
							connection.request("GET", "/body")
							response = connection.getresponse()
							self.assertEqual(response.version, version)
							self.assertEqual(response.will_close, closes)
							self.assertIsNone(response.getheader("Connection"))
							self.assertEqual(response.read(), b"archive bytes")
						self.assertEqual(server.counters()["request_paths"], ["/body", "/body"])
					finally:
						connection.close()
						server.close()

	def test_summary_requires_both_successful_sides(self):
		rows = [{"pair_id": "a", "role": "reference", "elapsed_s": 2, "correctness": {"status": "passed"}},
			{"pair_id": "a", "role": "candidate", "elapsed_s": 1, "correctness": {"status": "passed"}},
			{"pair_id": "b", "role": "reference", "elapsed_s": 2, "correctness": {"status": "failed"}},
			{"pair_id": "b", "role": "candidate", "elapsed_s": 0.001, "correctness": {"status": "passed"}}]
		rows += [{"pair_id": "preflight", "stage": "preflight", "role": role, "elapsed_s": 100, "correctness": {"status": "passed"}} for role in ["reference", "candidate"]]
		summary = paired_summary(rows, 1, bootstrap=100)
		self.assertEqual(summary["reference"]["successful_pairs"], 1)
		self.assertEqual(summary["reference"]["paired_geometric_speedup"], 2)
		self.assertTrue(summary["reference"]["exploratory"])

	def test_named_baselines_are_summarized_independently(self):
		rows = [{"pair_id": "a", "role": role, "elapsed_s": seconds,
			"correctness": {"status": "passed"}} for role, seconds in
			[("reference", 1), ("original", 6), ("baseline", 4), ("candidate", 2)]]
		summary = paired_summary(rows, 1, bootstrap=100)
		self.assertEqual(set(summary), {"reference", "original", "baseline"})
		self.assertAlmostEqual(summary["original"]["paired_geometric_speedup"], 3)
		self.assertEqual(summary["baseline"]["paired_geometric_speedup"], 2)

	def test_peak_rss_ratio_uses_same_complete_pairs_as_elapsed_time(self):
		rss = "target_wait4_max_process_rss_bytes"
		rows = [{"pair_id": pair, "role": role, "elapsed_s": 1,
			"resources": {rss: size}, "correctness": {"status": "passed"}}
			for pair, role, size in [("a", "reference", 64), ("a", "candidate", 32),
				("b", "reference", 32), ("b", "candidate", 16)]]
		result = paired_summary(rows, 1, bootstrap=100)["reference"]
		self.assertEqual(result["paired_peak_rss_ratio"], 2)
		self.assertEqual(result["peak_rss_ratio_ci95"], [2, 2])
		rows[-1]["resources"].clear()
		result = paired_summary(rows, 1, bootstrap=100)["reference"]
		self.assertEqual(result["successful_pairs"], 2)
		self.assertNotIn("paired_peak_rss_ratio", result)

	def test_failure_cannot_leave_an_absent_output_registered(self):
		with tempfile.TemporaryDirectory() as temp:
			root = Path(temp)
			fixture = type("Fixture", (), {"root": root})()
			path = "/nix/store/00000000000000000000000000000000-output"
			database = root / "nix/var/nix/db/db.sqlite"
			database.parent.mkdir(parents=True)
			with sqlite3.connect(database) as db:
				db.execute("CREATE TABLE ValidPaths (path TEXT)")
				db.execute("INSERT INTO ValidPaths VALUES (?)", (path,))
			op = Operation("nix-store", [], {}, root, "failure", expected_exit=1, root=root, paths=[path])
			result = self.result(root, b"", b"signature rejected", 1)
			self.assertEqual(verify(result, op, fixture, root, "")["status"], "mismatch")
			with sqlite3.connect(database) as db:
				db.execute("DELETE FROM ValidPaths")
			self.assertEqual(verify(result, op, fixture, root, "")["status"], "passed")

	def test_fixture_identity_includes_content_modes_and_links(self):
		with tempfile.TemporaryDirectory() as temp:
			root = Path(temp)
			a = make_tree(root / "a", 20, 1024, 17)
			b = make_tree(root / "b", 20, 1024, 17)
			self.assertEqual(a, b)
			file = root / "b/d00/f000000"
			file.chmod(0o644)
			self.assertNotEqual(tree_digest(root / "b"), a["tree_sha256"])

	def test_cleanup_handles_canonical_readonly_directories(self):
		with tempfile.TemporaryDirectory() as temp:
			root = Path(temp) / "owned"
			(root / "nested").mkdir(parents=True)
			(root / "nested/data").write_text("data")
			(root / "nested").chmod(0o555)
			root.chmod(0o555)
			remove_tree(root)
			self.assertFalse(root.exists())


class ProcessTests(unittest.TestCase):
	@classmethod
	def setUpClass(cls):
		try:
			with Cgroup():
				pass
		except (RuntimeError, OSError) as error:
			raise unittest.SkipTest(str(error))
		cls.launcher = build_launcher(ROOT)

	def test_child_cpu_memory_and_streams_are_accounted(self):
		with tempfile.TemporaryDirectory() as temp:
			root = Path(temp)
			child_code = 'data = bytearray(32 * 1024 * 1024); print(sum(range(1000000)))'
			code = f'import subprocess, sys; subprocess.run([sys.executable, "-c", {child_code!r}], check=True)'
			result = run_process(self.launcher, [sys.executable, "-c", code], environment(root / "home"), root, root / "output", 10)
			self.assertEqual(result["exit_code"], 0)
			self.assertGreater(result["resources"]["process_tree_peak_bytes"], 32 * 1024 * 1024)
			self.assertGreater(result["resources"]["cpu_total_s"], 0)
			self.assertGreater(result["resources"]["target_wait4_max_process_rss_bytes"], 32 * 1024 * 1024)
			finished_ns = json.loads((root / "output/target-resources.json").read_text())["finished_ns"]
			self.assertLessEqual(finished_ns, time.monotonic_ns())
			self.assertGreater(result["elapsed_s"], 0)
			self.assertEqual(Path(result["stdout_path"]).read_text().strip(), "499999500000")
			self.assertFalse(result["unexpected_survivors"])

	def test_timeout_kills_child_that_escapes_process_group(self):
		with tempfile.TemporaryDirectory() as temp:
			root = Path(temp)
			marker = root / "escaped-pid"
			code = f'import subprocess,sys,time; p=subprocess.Popen([sys.executable,"-c","import time; time.sleep(60)"],start_new_session=True); open({str(marker)!r},"w").write(str(p.pid)); time.sleep(60)'
			result = run_process(self.launcher, [sys.executable, "-c", code], environment(root / "home"), root, root / "output", 0.3)
			self.assertTrue(result["timed_out"])
			self.assertLess(result["elapsed_s"], 2)
			pid = int(marker.read_text())
			stat = Path(f"/proc/{pid}/stat")
			if stat.exists():
				self.assertEqual(stat.read_text().split(") ")[1].split()[0], "Z")

	def test_stdin_file_is_not_buffered_into_command(self):
		with tempfile.TemporaryDirectory() as temp:
			root = Path(temp)
			input_ = root / "input"
			input_.write_bytes(b"payload" * 1000)
			result = run_process(self.launcher, [sys.executable, "-c", "import sys; print(len(sys.stdin.buffer.read()))"], environment(root / "home"), root, root / "output", 10, stdin=input_)
			self.assertEqual(Path(result["stdout_path"]).read_text().strip(), "7000")

	def test_target_rss_does_not_inherit_large_fixture_generator(self):
		with tempfile.TemporaryDirectory() as temp:
			root = Path(temp)
			# Keep the parent resident allocation alive across launcher creation.
			payload = bytearray(96 * 1024 * 1024)
			result = run_process(self.launcher, [sys.executable, "-c", "print(42)"], environment(root / "home"), root, root / "output", 10)
			self.assertEqual(len(payload), 96 * 1024 * 1024)
			self.assertLess(result["resources"]["target_wait4_max_process_rss_bytes"], 48 * 1024 * 1024)


if __name__ == "__main__":
	unittest.main()
