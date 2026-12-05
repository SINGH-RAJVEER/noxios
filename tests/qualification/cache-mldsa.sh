#!/usr/bin/env bash
set -euo pipefail
candidate=$1
reference=$2
openssl=$3
work=$(mktemp -d)
trap 'chmod -R u+w "$work"; rm -rf "$work"' EXIT
export NIX_CONFIG=$'experimental-features = nix-command\nbuild-users-group =\nsandbox = false\nsubstituters ='
umask 077

"$openssl" genpkey -algorithm ML-DSA-65 -provparam ml-dsa.output_formats=seed-only -outform DER -out "$work/ml-secret"
"$openssl" pkey -inform DER -in "$work/ml-secret" -pubout -outform DER -out "$work/ml-public"
"$openssl" genpkey -algorithm ML-DSA-65 -provparam ml-dsa.output_formats=seed-only -outform DER -out "$work/other-secret"
"$openssl" pkey -inform DER -in "$work/other-secret" -pubout -outform DER -out "$work/other-public"
"$reference" key generate-secret --key-name pilot-1 > "$work/ed-secret"
"$reference" key convert-secret-to-public < "$work/ed-secret" > "$work/ed-public"
ed_key=$(cat "$work/ed-public")

store="local?root=$work/source"
path=$("$reference" build --store "$store" --impure --no-link --print-out-paths --expr '
	derivation {
		name = "noxi-mldsa-pilot";
		system = builtins.currentSystem;
		builder = "/bin/sh";
		args = [ "-c" "printf pilot > \"$out\"" ];
	}')
cache="file://$work/cache"
read_uri="$cache?mldsa-public-key=$work/ml-public"
write_uri="$read_uri&mldsa-secret-key=$work/ml-secret&secret-key=$work/ed-secret&compression=none"
"$candidate" copy --store "$store" --to "$write_uri" "$path"
metadata=("$work/cache/"*.narinfo)
cp "${metadata[0]}" "$work/original"
grep -q '^Sig: pilot-1:' "$work/original"
grep -q '^Noxi-ML-DSA: v1:' "$work/original"
"$candidate" store verify --sigs-needed 1 --store "$read_uri" --option trusted-public-keys "$ed_key" "$path"
"$reference" store verify --sigs-needed 1 --store "$cache" --option trusted-public-keys "$ed_key" "$path"
"$candidate" copy --from "$read_uri" --to "local?root=$work/import" --option trusted-public-keys "$ed_key" "$path"
test "$(cat "$work/import$path")" = pilot

# Confirm an independent implementation verifies the exact signed message.
{ printf 'noxi:narinfo:ml-dsa-65:v1\0'; sed '$d' "$work/original"; } > "$work/message"
sed -n 's/^Noxi-ML-DSA: v1://p' "$work/original" | base64 -d > "$work/signature"
"$openssl" pkeyutl -verify -pubin -keyform DER -inkey "$work/ml-public" -rawin -in "$work/message" -sigfile "$work/signature"

reject_signature() {
	local tag=$1
	shift
	if "$@" > "$work/output" 2> "$work/error"; then
		echo "accepted $tag" >&2
		exit 1
	fi
	grep -F 'missing or invalid ML-DSA v1 signature' "$work/error"
	printf 'Rejected %s\n' "$tag"
}

reject_signature 'wrong public key' "$candidate" path-info --store "$cache?mldsa-public-key=$work/other-public" "$path"
sed 's/^URL: /URL: changed-/' "$work/original" > "${metadata[0]}"
reject_signature 'modified metadata' "$candidate" path-info --store "$read_uri" "$path"
sed '/^Noxi-ML-DSA: /s/$/!/' "$work/original" > "${metadata[0]}"
reject_signature 'malformed signature' "$candidate" path-info --store "$read_uri" "$path"
sed 's/^Noxi-ML-DSA: v1:/Noxi-ML-DSA: v2:/' "$work/original" > "${metadata[0]}"
reject_signature 'unknown format version' "$candidate" path-info --store "$read_uri" "$path"
sed '/^Noxi-ML-DSA: /d' "$work/original" > "${metadata[0]}"
"$reference" store verify --sigs-needed 1 --store "$cache" --option trusted-public-keys "$ed_key" "$path"
"$candidate" store verify --sigs-needed 1 --store "$cache" --option trusted-public-keys "$ed_key" "$path"
reject_signature 'Ed25519-only downgrade with trusted=1 and --no-check-sigs' \
	"$candidate" copy --from "$read_uri&trusted=1" --to "local?root=$work/downgrade" --no-check-sigs "$path"
cp "$work/original" "${metadata[0]}"
nar="$work/cache/$(sed -n 's/^URL: //p' "$work/original")"
printf X | dd of="$nar" bs=1 seek=0 conv=notrunc status=none
if "$candidate" store dump-path --store "$read_uri" "$path" > "$work/output" 2> "$work/error"; then
	echo 'accepted modified NAR' >&2
	exit 1
fi
grep -F 'ML-DSA cache NAR hash or size mismatch' "$work/error"
test ! -s "$work/output"
printf 'Rejected modified NAR before emitting bytes\n'
