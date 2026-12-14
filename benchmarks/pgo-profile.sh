#!/usr/bin/env bash
# Train instrumented evaluators on benchmarks/pgo-train.nix and merge their
# counters into one LLVM profile for `-Cprofile-use`. The justfile and the
# Nix package both call this, so benchmarks measure the shipped build.
#
# Build the instrumented and the optimized executables with the same Cargo
# packages. Feature unification otherwise changes crate hashes, and with them
# the symbol names the profile is keyed by; rustc then ignores the profile for
# those crates without a warning. Each executable also instantiates the
# generic evaluator code under its own names, so every evaluating executable
# found in BIN_DIR is trained: `noxi`, `nix` and `nix-instantiate`.
#
# Usage: pgo-profile.sh BIN_DIR RAW_DIR NIXPKGS OUTPUT
# Raw counters are written to RAW_DIR, which is emptied first.
set -euo pipefail

bin_dir=$1
raw=$2
nixpkgs=$3
output=$4
script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
sysroot=$(rustc --print sysroot)
profdata="$sysroot/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin/llvm-profdata"

rm -rf "$raw"
mkdir -p "$raw"
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
train() {
	# A dummy store computes derivation paths without writing them.
	env -i PATH="$PATH" HOME="$home" LLVM_PROFILE_FILE="$raw/%m_%p.profraw" NIX_REMOTE=dummy:// NIX_PATH= \
		NIX_CONFIG="experimental-features = nix-command" LC_ALL=C "$@" >/dev/null
}
trained=0
for command in noxi nix; do
	if [ -x "$bin_dir/$command" ]; then
		train "$bin_dir/$command" eval --json --file "$script_dir/pgo-train.nix" --argstr nixpkgs "$nixpkgs"
		trained=$((trained + 1))
	fi
done
if [ -x "$bin_dir/nix-instantiate" ]; then
	train "$bin_dir/nix-instantiate" --eval --strict --json "$script_dir/pgo-train.nix" --argstr nixpkgs "$nixpkgs"
	trained=$((trained + 1))
fi
if [ "$trained" -eq 0 ]; then
	echo "pgo-profile.sh: no evaluating executable in $bin_dir" >&2
	exit 1
fi
"$profdata" merge -o "$output" "$raw"
