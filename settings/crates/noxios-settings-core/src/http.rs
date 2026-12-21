//! Small HTTP reads for package questions. Requests carry a generic client
//! name and nothing about the user or their configuration.

use std::time::Duration;

use anyhow::{Context, Result};

/// Listings of large packages reach a few megabytes; anything past this is
/// not an answer worth holding in memory.
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

pub(crate) fn client() -> Result<reqwest::Client> {
	reqwest::Client::builder()
		.use_preconfigured_tls(crate::telemetry::tls_config())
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
