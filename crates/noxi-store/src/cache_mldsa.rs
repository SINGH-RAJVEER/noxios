//! Version 1 of the local binary-cache ML-DSA signature format.

use std::path::Path;
use std::sync::Arc;
use std::{fmt, fs};

use data_encoding::BASE64;
use ml_dsa::pkcs8::{DecodePrivateKey, DecodePublicKey};
use ml_dsa::{MlDsa65, Signature, Signer, SigningKey, Verifier, VerifyingKey};
use zeroize::Zeroizing;

use crate::error::{Error, Result};

const FIELD: &str = "Noxi-ML-DSA: ";
const VERSION: &str = "v1:";
const DOMAIN: &[u8] = b"noxi:narinfo:ml-dsa-65:v1\0";

#[derive(Clone)]
pub(crate) struct Policy {
	public: VerifyingKey<MlDsa65>,
	secret: Option<Arc<SigningKey<MlDsa65>>>,
}

impl fmt::Debug for Policy {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Policy").finish_non_exhaustive()
	}
}

impl Policy {
	pub(crate) fn load(public: &Path, secret: Option<&Path>) -> Result<Self> {
		let public = VerifyingKey::from_public_key_der(&fs::read(public)?)
			.map_err(|e| Error::Other(format!("invalid ML-DSA-65 public key: {e}")))?;
		let secret = secret
			.map(|path| {
				let bytes = Zeroizing::new(fs::read(path)?);
				let key = SigningKey::<MlDsa65>::from_pkcs8_der(&bytes)
					.map_err(|e| Error::Other(format!("invalid ML-DSA-65 secret key: {e}")))?;
				if key.as_ref().encode() != public.encode() {
					return Err(Error::Other(
						"ML-DSA public and secret keys do not match".into(),
					));
				}
				Ok(Arc::new(key))
			})
			.transpose()?;
		Ok(Self { public, secret })
	}

	pub(crate) fn require_signer(&self) -> Result<()> {
		if self.secret.is_none() {
			return Err(Error::Other(
				"ML-DSA cache writes require mldsa-secret-key".into(),
			));
		}
		Ok(())
	}

	pub(crate) fn sign(&self, text: &mut String) -> Result<()> {
		let key = self
			.secret
			.as_ref()
			.ok_or_else(|| Error::Other("ML-DSA cache writes require mldsa-secret-key".into()))?;
		let signature: Signature<MlDsa65> = key
			.try_sign(&message(text.as_bytes()))
			.map_err(|_| Error::Other("ML-DSA cache signing failed".into()))?;
		text.push_str(FIELD);
		text.push_str(VERSION);
		text.push_str(&BASE64.encode(&signature.encode()));
		text.push('\n');
		Ok(())
	}

	pub(crate) fn verify(&self, bytes: &[u8], name: &str) -> Result<()> {
		let invalid = || {
			Error::Other(format!(
				"missing or invalid ML-DSA v1 signature in '{name}'"
			))
		};
		let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
		let (body, field) = text
			.strip_suffix('\n')
			.and_then(|text| text.rsplit_once('\n'))
			.ok_or_else(invalid)?;
		if has_signature(body) {
			return Err(invalid());
		}
		let encoded = field
			.strip_prefix(FIELD)
			.and_then(|v| v.strip_prefix(VERSION))
			.ok_or_else(invalid)?;
		let bytes = BASE64.decode(encoded.as_bytes()).map_err(|_| invalid())?;
		let signature = Signature::try_from(bytes.as_slice()).map_err(|_| invalid())?;
		// Include the final newline of the original narinfo body.
		self.public
			.verify(&message(&text.as_bytes()[..body.len() + 1]), &signature)
			.map_err(|_| invalid())
	}
}

pub(crate) fn has_signature(text: &str) -> bool {
	text.lines().any(|line| line.starts_with(FIELD))
}

fn message(body: &[u8]) -> Vec<u8> {
	[DOMAIN, body].concat()
}
