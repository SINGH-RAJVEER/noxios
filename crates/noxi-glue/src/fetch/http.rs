//! Injectable HTTP boundary used by files, tarballs, forges and LFS.

use noxi_flakeref::error::{Error, Result};
use std::collections::BTreeMap;
use ureq::ResponseExt;

#[derive(Clone, Debug)]
pub struct Request {
	pub method: String,
	pub url: String,
	pub headers: Vec<(String, String)>,
	pub body: Vec<u8>,
}

impl Request {
	pub fn get(url: &str) -> Self {
		Self {
			method: "GET".into(),
			url: url.into(),
			headers: Vec::new(),
			body: Vec::new(),
		}
	}
}

#[derive(Clone, Debug, Default)]
pub struct Response {
	pub status: u16,
	pub headers: BTreeMap<String, String>,
	pub effective_url: String,
	pub body: Vec<u8>,
}

pub trait Client: std::fmt::Debug {
	fn request(&self, request: &Request) -> Result<Response>;
}

#[derive(Debug, Default)]
pub struct Native;

impl Client for Native {
	fn request(&self, request: &Request) -> Result<Response> {
		let config = ureq::Agent::config_builder()
			.http_status_as_error(false)
			.build();
		let agent: ureq::Agent = config.into();
		let response = if request.method == "POST" {
			let mut call = agent.post(&request.url).header("User-Agent", "Nix/2.35.2");
			for (name, value) in &request.headers {
				call = call.header(name, value);
			}
			call.send(request.body.as_slice())
		} else {
			let mut call = agent.get(&request.url).header("User-Agent", "Nix/2.35.2");
			for (name, value) in &request.headers {
				call = call.header(name, value);
			}
			call.call()
		}
		.map_err(|e| Error::new(e.to_string()))?;
		let status = response.status().as_u16();
		let headers = response
			.headers()
			.iter()
			.filter_map(|(name, value)| {
				value
					.to_str()
					.ok()
					.map(|value| (name.as_str().to_owned(), value.to_owned()))
			})
			.collect();
		let effective_url = response.get_uri().to_string();
		// 1xx, 204 and 304 responses never carry a body. ureq still wraps them in a
		// content decoder when `Content-Encoding` is set, which fails on the empty stream.
		let body = if matches!(status, 100..=199 | 204 | 304) {
			Vec::new()
		} else {
			response
				.into_body()
				.with_config()
				.limit(1024 * 1024 * 1024)
				.read_to_vec()
				.map_err(|e| Error::new(e.to_string()))?
		};
		Ok(Response {
			status,
			headers,
			effective_url,
			body,
		})
	}
}

/// Write the body of a GET of `url` to `writer` as it arrives: its length, or
/// nothing once more than `limit` bytes came.
pub fn download_to(url: &str, writer: &mut dyn std::io::Write, limit: u64) -> Result<Option<u64>> {
	use std::io::Read;
	let config = ureq::Agent::config_builder()
		.http_status_as_error(false)
		.timeout_connect(Some(std::time::Duration::from_secs(30)))
		.build();
	let agent: ureq::Agent = config.into();
	let response = agent
		.get(url)
		.header("User-Agent", "Nix/2.35.2")
		.call()
		.map_err(|e| Error::new(e.to_string()))?;
	let status = response.status().as_u16();
	if !(200..300).contains(&status) {
		return Err(Error::new(format!("'{url}' answered with status {status}")));
	}
	let mut body = response.into_body().into_reader().take(limit + 1);
	let copied = std::io::copy(&mut body, writer).map_err(|e| Error::new(e.to_string()))?;
	Ok((copied <= limit).then_some(copied))
}

/// CppNix's FileTransferError includes small bodies and HTML error responses.
pub fn download_error(url: &str, response: &Response) -> Error {
	let mut message = format!("unable to download '{url}': HTTP error {}", response.status);
	if response.body.len() < 1024 || response.body.windows(6).any(|part| part == b"<html>") {
		message.push_str("\n\nresponse body:\n\n");
		message.push_str(String::from_utf8_lossy(&response.body).trim_end());
	}
	Error::new(message)
}
