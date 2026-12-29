use std::time::Duration;

/// One `POST`, with no redirects and no retries, bounded by `timeout`.
pub(crate) fn post(
	url: &str,
	content_type: &str,
	headers: &[(String, String)],
	body: &[u8],
	timeout: Duration,
) -> Result<u16, String> {
	let agent: ureq::Agent = ureq::Agent::config_builder()
		.timeout_global(Some(timeout))
		.max_redirects(0)
		.http_status_as_error(false)
		.build()
		.into();
	let mut request = agent.post(url).header("content-type", content_type).header(
		"user-agent",
		concat!("noxi-telemetry/", env!("CARGO_PKG_VERSION")),
	);
	for (name, value) in headers {
		request = request.header(name, value);
	}
	request
		.send(body)
		.map(|response| response.status().as_u16())
		.map_err(|error| error.to_string())
}
