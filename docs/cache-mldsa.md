# Local ML-DSA binary cache pilot

Noxi's replacement `nix` CLI can sign a dedicated `file://` binary cache with ML-DSA-65. Adding `mldsa-public-key` to the cache URI pins the verification key and requires a valid signature on every narinfo read from that cache. Existing Ed25519 trust checks still apply. `trusted=1`, content addressing, and `--no-check-sigs` do not waive ML-DSA verification.

Publish with both the ML-DSA key and the existing `secret-key` option if CppNix clients use the cache. CppNix ignores the added field and reads the standard Ed25519 signature. Existing Nix and Cachix cache URLs and keys, including NixBox's, continue to use the standard policy without any new settings.

## Sign and verify

Use a fresh cache directory managed by Noxi. Keep the secret keys outside it. The ML-DSA options take absolute paths to DER keys. This example uses OpenSSL 3.6 to generate a seed-only PKCS#8 secret key and a SubjectPublicKeyInfo public key. Use the `nix` binary from the Noxi replacement package or from `devenv shell -- cargo build --locked -p noxi-commands --bin nix`.

```sh
umask 077
keys=$(mktemp -d)
openssl genpkey -algorithm ML-DSA-65 -provparam ml-dsa.output_formats=seed-only \
	-outform DER -out "$keys/ml-secret.der"
openssl pkey -inform DER -in "$keys/ml-secret.der" -pubout -outform DER \
	-out "$keys/ml-public.der"

# Generate the optional Ed25519 key with CppNix.
nix key generate-secret --key-name pilot-1 > "$keys/ed-secret"
nix key convert-secret-to-public < "$keys/ed-secret" > "$keys/ed-public"

cache="file:///absolute/path/to/pilot-cache"
reader="$cache?mldsa-public-key=$keys/ml-public.der"
writer="$reader&mldsa-secret-key=$keys/ml-secret.der&secret-key=$keys/ed-secret"
candidate=target/debug/nix

"$candidate" copy --to "$writer" /nix/store/REPLACE-WITH-EXISTING-STORE-PATH
"$candidate" store verify --store "$reader" --sigs-needed 1 \
	--option trusted-public-keys "$(cat "$keys/ed-public")" \
	/nix/store/REPLACE-WITH-EXISTING-STORE-PATH
```

Distribute the public key through a trusted channel and keep the reader URI in trusted configuration. The pilot checks signatures on the caches opened with that URI. A different source or a path already present in the destination store is governed by its own policy. Use a fresh cache when rotating keys or importing pre-existing unsigned entries. Keep metadata writers on the pilot URI so changes to signed fields can be signed again.

## Signature format and scope

The last narinfo line is `Noxi-ML-DSA: v1:<base64>`, with a terminating LF. The payload is the raw FIPS 204 ML-DSA-65 signature in padded standard Base64. The signed message is the ASCII string `noxi:narinfo:ml-dsa-65:v1`, one NUL byte, then the exact bytes preceding the signature line, including the preceding LF. This covers URL, compression, both hashes and sizes, store path, references, and any Ed25519 signatures. Version 1 uses the empty ML-DSA context and RustCrypto's deterministic signing mode. [RustCrypto ML-DSA 0.1.2](https://docs.rs/crate/ml-dsa/0.1.2)

Noxi checks the decompressed NAR's signed SHA-256 and size before handing bytes to the caller. This uses a temporary file and bypasses `local-nar-cache` for pilot reads. The pilot covers narinfos and NARs in filesystem caches. Build traces are unsupported under the pilot policy. Cache configuration and build logs are outside the signature format. A valid signature can be replayed while its key remains trusted.

## Local verification

Run the test against the replacement CLI, CppNix, and OpenSSL 3.6:

```sh
devenv shell -- cargo build --locked -p noxi-commands --bin nix
bash tests/qualification/cache-mldsa.sh "$PWD/target/debug/nix" /path/to/cppnix/bin/nix /path/to/openssl
```

The test passed with CppNix 2.35.2 and OpenSSL 3.6.4. Noxi exported, verified, and imported a dual-signed path into a separate local store. CppNix verified its Ed25519 signature, and OpenSSL independently verified its ML-DSA signature. Noxi rejected altered metadata, a wrong key, malformed signature bytes, an unknown version, and removal of the ML-DSA field even with `trusted=1` and `--no-check-sigs`. It rejected a modified NAR before returning any bytes.

The 13 existing cache-store differential tests passed against CppNix 2.35.2, and the five binary-cache unit tests passed.

The NixBox 0.5.1 artifact `/nix/store/4yiz9w9kh7vp1hkbjvayfl2bsx7dxkwc-nixbox-0.5.1` passed content and signature verification using the existing `nixbox.cachix.org-1` key. Noxi verified the downloaded narinfo and NAR in a temporary filesystem cache. CppNix 2.35.6 verified the same path directly from `https://nixbox.cachix.org`. These checks cover one published path. No cache upload or deployment was part of the pilot.
