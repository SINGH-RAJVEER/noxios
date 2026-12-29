//! Small HTTP reads for package questions. Requests carry a generic client
//! name and nothing about the user or their configuration.

use std::time::Duration;

use anyhow::{Context, Result};

/// Listings of large packages reach a few megabytes; anything past this is
/// not an answer worth holding in memory.
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

/// The TLS setup every HTTP client of this crate uses.
fn tls_config() -> rustls::ClientConfig {
	let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
	rustls::ClientConfig::builder_with_provider(
		rustls::crypto::aws_lc_rs::default_provider().into(),
	)
	.with_safe_default_protocol_versions()
	.expect("AWS-LC supports the default TLS versions")
	.with_root_certificates(roots)
	.with_no_client_auth()
}

pub(crate) fn client() -> Result<reqwest::Client> {
	reqwest::Client::builder()
		.use_preconfigured_tls(tls_config())
		.user_agent("noxios-settings")
		.referer(false)
		.connect_timeout(Duration::from_secs(10))
		.timeout(Duration::from_secs(60))
		.build()
		.context("setting up the HTTP client")
}

/// Fetches `url`. `None` when the server has no such file.
pub(crate) async fn get(client: &reqwest::Client, url: &str) -> Result<Option<Vec<u8>>> {
	let mut response = client
		.get(url)
		.send()
		.await
		.with_context(|| format!("requesting {url}"))?;
	let status = response.status();
	// Binary caches on object storage answer 403 for a missing file.
	if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::FORBIDDEN {
		return Ok(None);
	}
	anyhow::ensure!(status.is_success(), "{url} answered {status}");
	let mut body = Vec::new();
	while let Some(chunk) = response
		.chunk()
		.await
		.with_context(|| format!("reading {url}"))?
	{
		anyhow::ensure!(
			body.len() + chunk.len() <= MAX_BODY_BYTES,
			"{url} is larger than {} MiB",
			MAX_BODY_BYTES / 1024 / 1024
		);
		body.extend_from_slice(&chunk);
	}
	Ok(Some(body))
}
