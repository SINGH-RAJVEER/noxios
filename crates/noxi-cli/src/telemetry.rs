//! `noxi telemetry`: see and change what is counted and exported. The
//! noxios Settings apps edit the same file.

use std::process::ExitCode;

use noxi_telemetry::consent::{self, Category};
use noxi_telemetry::{diag, usage};

const USAGE: &str = "Usage: noxi telemetry status
       noxi telemetry show
       noxi telemetry enable CATEGORY
       noxi telemetry disable CATEGORY
       noxi telemetry endpoint URL|default
Categories: basic, commands, activations, diagnostics, diagnostics-names";

pub fn main(args: Vec<String>) -> ExitCode {
	let args: Vec<&str> = args.iter().map(String::as_str).collect();
	match args.as_slice() {
		["status"] | [] => status(),
		["show"] => {
			match usage::pending() {
				Some(payload) => println!("{payload}"),
				None => println!("Nothing is waiting to be sent."),
			}
			ExitCode::SUCCESS
		}
		[action @ ("enable" | "disable"), key] => match Category::from_key(key) {
			Some(category) => change(category, *action == "enable"),
			None => fail(USAGE),
		},
		["endpoint", url]
			if *url != "default" && !url.starts_with("http://") && !url.starts_with("https://") =>
		{
			fail("error: the endpoint has to be an http:// or https:// URL, or `default`")
		}
		["endpoint", url] => {
			let endpoint = (*url != "default").then(|| (*url).to_owned());
			saved(consent::update(|consent| consent.endpoint = endpoint))
		}
		["--help" | "-h"] => {
			println!("{USAGE}");
			ExitCode::SUCCESS
		}
		_ => fail(USAGE),
	}
}

fn fail(message: &str) -> ExitCode {
	eprintln!("{message}");
	ExitCode::FAILURE
}

fn saved(result: std::io::Result<consent::Consent>) -> ExitCode {
	match result {
		Ok(_) => ExitCode::SUCCESS,
		Err(error) => fail(&format!("error: saving the telemetry settings: {error}")),
	}
}

fn change(category: Category, enabled: bool) -> ExitCode {
	if enabled {
		println!("{}", category.disclosure());
		if matches!(
			category,
			Category::Basic | Category::Commands | Category::Activations
		) {
			println!("Receiver: {}", receiver());
		}
	}
	saved(consent::set(category, enabled))
}

fn receiver() -> &'static str {
	usage::RECIPIENT.unwrap_or("none; nothing is sent")
}

fn status() -> ExitCode {
	for category in [Category::Basic, Category::Commands, Category::Activations] {
		println!("{}: {}", category.label(), usage::status(category));
	}
	println!("Receiver: {}", receiver());
	println!("Local diagnostics: {}", diag::status());
	ExitCode::SUCCESS
}
