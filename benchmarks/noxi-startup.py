"""Compare paired noxi launches and retain output-checked raw timings."""

from argparse import ArgumentParser
import json
import math
import os
from pathlib import Path
import random
import statistics
import subprocess
import time

from process import absolute_program, digest
from run import paired_ratio


def launch(binary, args, env):
	start = time.perf_counter_ns()
	result = subprocess.run([binary, *args], env=env, capture_output=True, check=True, timeout=10)
	elapsed = time.perf_counter_ns() - start
	return (result.stdout, result.stderr), elapsed


def summarize(samples):
	values = sorted(samples)
	return {
		"median_ms": statistics.median(values) / 1e6,
		"p95_ms": values[math.ceil(len(values) * 0.95) - 1] / 1e6,
	}


def main():
	parser = ArgumentParser(description=__doc__)
	parser.add_argument("regular", type=Path)
	parser.add_argument("candidate", type=Path)
	parser.add_argument("--pairs", type=int, default=300)
	parser.add_argument("--warmups", type=int, default=20)
	parser.add_argument("--seed", type=int, default=0)
	options = parser.parse_args()
	if options.pairs < 2 or options.warmups < 0:
		parser.error("require at least two pairs and a nonnegative warmup count")

	binaries = [absolute_program(options.regular), absolute_program(options.candidate)]
	env = {key: value for key, value in os.environ.items() if not key.startswith("LD_")}
	version, _ = launch(binaries[0], ["--version"], env)
	if not version[0].startswith(b"noxi ") or version[1]:
		raise ValueError("regular binary did not report a noxi version")
	cases = [
		("version", ["--version"], version[0]),
		("small-eval", ["eval", "--expr", "6 * 7"], b"42\n"),
		("list-eval", ["eval", "--expr", "builtins.foldl' (a: b: a + b) 0 (builtins.genList (x: x) 10000)"], b"49995000\n"),
	]
	rng = random.Random(options.seed)
	report = {
		"kernel": list(os.uname()),
		"affinity": sorted(os.sched_getaffinity(0)),
		"binaries": [{"path": str(binary), "sha256": digest(binary)} for binary in binaries],
		"pairs": options.pairs,
		"warmups": options.warmups,
		"seed": options.seed,
		"cases": {},
	}
	for name, args, expected in cases:
		samples = []
		for index in range(options.warmups + options.pairs):
			order = rng.sample((0, 1), k=2)
			times = [0, 0]
			for role in order:
				output, times[role] = launch(binaries[role], args, env)
				if output != (expected, b""):
					raise ValueError(f"{name}: unexpected output from {binaries[role]}: {output!r}")
			if index >= options.warmups:
				samples.append({"regular_ns": times[0], "candidate_ns": times[1], "regular_first": order[0] == 0})

		regular = [sample["regular_ns"] for sample in samples]
		candidate = [sample["candidate_ns"] for sample in samples]
		ratio, interval = paired_ratio([math.log(a / b) for a, b in zip(regular, candidate)], options.seed, 2000)
		report["cases"][name] = {
			"args": args,
			"regular": summarize(regular),
			"candidate": summarize(candidate),
			"speedup": ratio,
			"speedup_ci95": interval,
			"samples": samples,
		}
	print(json.dumps(report, indent=2))


if __name__ == "__main__":
	main()
