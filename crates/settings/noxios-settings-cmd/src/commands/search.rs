//! `noxios-settings search`: query the locked nixpkgs, or a named channel.

use std::process::ExitCode;
use std::time::Instant;

use anyhow::Result;
use clap::Args;
use noxios_settings_engine::source::Origin;
use serde::Serialize;

use crate::cli::GlobalArgs;
use crate::commands::{catalog, package_status};
use crate::render;

#[derive(Args, Debug)]
pub struct SearchArgs {
	/// Words to match. Several words are joined with a space.
	#[arg(required = true, num_args = 1.., value_name = "QUERY")]
	pub query: Vec<String>,

	/// Show at most this many results.
	#[arg(long, short = 'n', default_value_t = 30, value_name = "COUNT")]
	pub limit: usize,

	/// Report how long loading the catalog and the query took.
	#[arg(long)]
	pub timings: bool,
}

#[derive(Serialize)]
struct Row {
	attr: String,
	pname: String,
	version: String,
	description: String,
	/// `managed`, `external`, or `-`, relative to the active target.
	status: &'static str,
	/// The nixpkgs revision this package comes from, or null when the lock
	/// records none.
	revision: Option<String>,
	/// The platform it was evaluated for.
	system: String,
	/// Where that nixpkgs was chosen: the lock, or a named channel.
	source: Origin,
}

pub async fn run(args: &SearchArgs, global: &GlobalArgs) -> Result<ExitCode> {
	let engine = global.engine()?;
	let query = args.query.join(" ");
	let catalog = catalog(&engine, global).await?;
	let source = catalog.source().clone();
	let started = Instant::now();
	let hits = catalog.search(&query);
	let elapsed = started.elapsed();
	eprintln!("Searching {source}.");
	if args.timings {
		let load = catalog.load();
		eprintln!(
			"{} {} packages in {:.3} s; searched them in {:.3} ms.",
			if load.cached { "Loaded" } else { "Evaluated" },
			catalog.len(),
			load.elapsed.as_secs_f64(),
			elapsed.as_secs_f64() * 1000.0
		);
	}

	let rows: Vec<Row> = hits
		.into_iter()
		.take(args.limit)
		.map(|hit| Row {
			status: package_status(&engine, &hit.attr),
			attr: hit.attr,
			pname: hit.pname,
			version: hit.version,
			description: hit.description,
			revision: source.revision.clone(),
			system: source.system.clone(),
			source: source.origin.clone(),
		})
		.collect();

	if global.json {
		println!("{}", serde_json::to_string_pretty(&rows)?);
		return Ok(ExitCode::SUCCESS);
	}

	if rows.is_empty() {
		eprintln!("No package in {source} matched {query}.");
		return Ok(ExitCode::SUCCESS);
	}

	let table: Vec<Vec<String>> = rows
		.iter()
		.map(|row| {
			vec![
				row.attr.clone(),
				row.version.clone(),
				row.status.to_string(),
				render::truncate(&row.description, 60),
			]
		})
		.collect();
	print!(
		"{}",
		render::table(&["NAME", "VERSION", "STATUS", "DESCRIPTION"], &table)
	);
	Ok(ExitCode::SUCCESS)
}
