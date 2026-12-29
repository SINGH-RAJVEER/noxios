use std::process::ExitCode;

use anyhow::Result;
use clap::Subcommand;
use noxios_settings_core::telemetry::{self, Category};

use crate::cli::GlobalArgs;

const CATEGORIES: &str = "basic, commands, activations, diagnostics, diagnostics-names";

#[derive(Subcommand, Debug)]
pub enum Action {
	/// Print every switch, its effective status, and where data goes. No network request.
	Status,
	/// Print exactly what the next send would carry. Nothing is sent.
	#[command(alias = "preview")]
	Show,
	/// Turn a category on: basic, commands, activations, diagnostics, diagnostics-names.
	Enable {
		#[arg(value_parser = category)]
		category: Category,
	},
	/// Turn a category off.
	Disable {
		#[arg(value_parser = category)]
		category: Category,
	},
	/// Set where your own diagnostics go: an OTLP URL, or `default`.
	Endpoint { url: String },
}

fn category(key: &str) -> std::result::Result<Category, String> {
	Category::from_key(key).ok_or_else(|| format!("expected one of {CATEGORIES}"))
}

pub fn run(action: &Action, global: &GlobalArgs) -> Result<ExitCode> {
	match action {
		Action::Show => println!("{}", telemetry::preview()),
		Action::Status => status(global.json)?,
		Action::Enable { category } => {
			println!("{}", category.disclosure());
			if !matches!(category, Category::Diagnostics | Category::Names) {
				println!(
					"Receiver: {}",
					telemetry::RECIPIENT.unwrap_or("none; nothing is sent")
				);
			}
			telemetry::set(*category, true)?;
		}
		Action::Disable { category } => {
			telemetry::set(*category, false)?;
		}
		Action::Endpoint { url } => {
			anyhow::ensure!(
				url == "default" || url.starts_with("http://") || url.starts_with("https://"),
				"the endpoint has to be an http:// or https:// URL, or `default`"
			);
			telemetry::set_endpoint((url != "default").then(|| url.clone()))?;
		}
	}
	Ok(ExitCode::SUCCESS)
}

fn status(json: bool) -> Result<()> {
	let consent = telemetry::consent();
	if json {
		let categories: serde_json::Map<_, _> = Category::ALL
			.into_iter()
			.map(|category| {
				(
					category.key().to_owned(),
					serde_json::json!({
						"saved": consent.get(category),
						"status": telemetry::status_label(category),
						"disclosure": category.disclosure(),
					}),
				)
			})
			.collect();
		println!(
			"{}",
			serde_json::to_string_pretty(&serde_json::json!({
				"categories": categories,
				"recipient": telemetry::RECIPIENT,
				"endpoint": consent.endpoint,
				"diagnostics": telemetry::diagnostics_status(),
			}))?
		);
		return Ok(());
	}
	for category in Category::ALL {
		println!(
			"{} ({}): {}\n  {}",
			category.label(),
			category.key(),
			telemetry::status_label(category),
			category.disclosure()
		);
	}
	println!(
		"\nReceiver: {}\nLocal diagnostics: {}",
		telemetry::RECIPIENT.unwrap_or("none; nothing is sent"),
		telemetry::diagnostics_status()
	);
	Ok(())
}
