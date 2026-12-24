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

/// How a [`download_to`] ended.
pub enum Download {
	/// All of it came, this many bytes.
	Whole(u64),
	/// It is longer than the limit.
	TooLong,
	/// It was given up, for a reason that says nothing about what is there.
	GivenUp(String),
	/// The address did not give it: the server did not answer, or with an error.
	Failed(String),
}

/// Write the body of a GET of `url` to `writer` as it arrives, up to `limit`
/// bytes. Once nothing came for `stall`, it is given up.
pub fn download_to(
	url: &str,
	writer: &mut dyn std::io::Write,
	limit: u64,
	stall: Option<std::time::Duration>,
) -> Download {
	use noxi_store::quick_ack::{STALLED, stalling_agent};
	use std::io::Read;
	let stalled = |error: &str| {
		(error.contains(STALLED)).then(|| {
			Download::GivenUp(format!(
				"nothing came for {} seconds",
				stall.unwrap_or_default().as_secs()
			))
		})
	};
	let agent = stalling_agent(
		ureq::Agent::config_builder()
			.http_status_as_error(false)
			.timeout_connect(Some(std::time::Duration::from_secs(30)))
			.build(),
		stall,
	);
	let response = match agent.get(url).header("User-Agent", "Nix/2.35.2").call() {
		Ok(response) => response,
		Err(error @ ureq::Error::Timeout(_)) => return Download::GivenUp(error.to_string()),
		Err(error) => {
			let error = error.to_string();
			return stalled(&error).unwrap_or(Download::Failed(error));
		}
	};
	let status = response.status().as_u16();
	if !(200..300).contains(&status) {
		return Download::Failed(format!("the server answered with status {status}"));
	}
	let mut body = response.into_body().into_reader().take(limit + 1);
	let mut buffer = vec![0; 1 << 16];
	let mut length = 0;
	loop {
		let read = match body.read(&mut buffer) {
			Ok(0) => break,
			Ok(read) => read,
			Err(error) => {
				let error = error.to_string();
				return stalled(&error).unwrap_or(Download::GivenUp(format!(
					"the transfer broke off: {error}"
				)));
			}
		};
		if let Err(error) = writer.write_all(&buffer[..read]) {
			return Download::GivenUp(format!("writing it down: {error}"));
		}
		length += read as u64;
	}
	if length > limit {
		Download::TooLong
	} else {
		Download::Whole(length)
	}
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
