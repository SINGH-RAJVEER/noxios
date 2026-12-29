//! `noxi why`: explain a failed evaluation, or the store dependencies of a
//! string or derivation.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::OnceLock;

use noxi_eval::Value;
use noxi_eval::explain::{
	ContextReport, Cycle, Dependency, Failure as Explanation, Hop, Link, Location, Operand, Origin,
	Others, Recording, Source, Step, StepKind,
};
use serde_json::json;

use super::{Parsed, expression};
use crate::cli::Failure;
use crate::instantiate;

const USAGE: &str = "\
Usage: noxi why [OPTION]... [INSTALLABLE]
       noxi why [OPTION]... --expr EXPR [ATTRPATH]
       noxi why [OPTION]... --file FILE [ATTRPATH]

Explain an evaluation. If it fails, show the expression in your files behind the failure, where the values it used were written, and the chain of values and calls that led to it. An infinite recursion is shown as the cycle of values that need each other. If it succeeds with a string or derivation, show which store dependencies it carries and how it got each of them.

Options:
  --json   print the explanation as JSON
  --full   list every step instead of collapsing those in Nixpkgs and other dependencies

The options of `noxi eval` that select and configure an evaluation work here as well, such as --impure, --arg, -I and --override-input.

If the evaluation failed, the exit status is that of `noxi eval`, such as 1, or 100 when a build it imports from failed. Otherwise it is 0.";

/// The options of the command itself.
pub(super) struct Request {
	json: bool,
	full: bool,
}

/// Turn the arguments into those of `eval`. `None` if they asked for help,
/// which has then been printed.
pub(super) fn arguments(args: &mut Vec<String>) -> Result<Option<Request>, Failure> {
	let mut request = Request {
		json: false,
		full: false,
	};
	let mut rest = vec!["eval".to_owned()];
	let mut given = args.drain(..).skip(1);
	while let Some(arg) = given.next() {
		match arg.as_str() {
			"--help" | "-h" => {
				println!("{USAGE}");
				return Ok(None);
			}
			"--json" => request.json = true,
			"--full" => request.full = true,
			"--raw" | "--write-to" | "--pretty" | "--no-pretty" => {
				return Err(Failure::Usage(format!("'{arg}' has no meaning for `why`")));
			}
			// Their values can look like the options above.
			"--expr" | "--file" | "-f" | "--apply" => {
				rest.push(arg);
				rest.extend(given.next());
			}
			"--" => {
				rest.push(arg);
				rest.extend(given.by_ref());
			}
			_ => rest.push(arg),
		}
	}
	drop(given);
	*args = rest;
	Ok(Some(request))
}

#[noxi_eval::builtin_macros::builtins]
mod force {
	use noxi_eval::generators::{self, Gen, GenCo};
	use noxi_eval::{ErrorKind, Value};

	/// Compute all of `value`, except that a derivation is computed as far as
	/// building it needs. Its other attributes can lead anywhere in a package
	/// set, and `nix eval` does not compute them either.
	#[builtin("why_force")]
	async fn builtin_why_force(co: GenCo, #[lazy] value: Value) -> Result<Value, ErrorKind> {
		let budget = generators::request_recursion_budget(&co).await;
		let mut seen = std::collections::BTreeSet::new();
		let mut pending = vec![(0, value.clone())];
		let mut result = None;
		while let Some((depth, value)) = pending.pop() {
			if let Value::Thunk(thunk) = &value
				&& !seen.insert(thunk.as_ptr())
			{
				continue;
			}
			if depth > budget {
				// Where the value too deep to compute was written, as
				// `noxi eval` names it.
				let message = "stack overflow; max-call-depth exceeded".to_owned();
				return Err(match &value {
					Value::Thunk(thunk) => match thunk.determining_span() {
						Some(span) => ErrorKind::At { message, span },
						None => ErrorKind::EvalError(message),
					},
					_ => ErrorKind::EvalError(message),
				});
			}
			let value = generators::request_force(&co, value).await;
			if value.is_catchable() {
				return Ok(value);
			}
			result.get_or_insert_with(|| value.clone());
			match value {
				Value::List(list) => {
					pending.extend(list.iter().rev().map(|item| (depth + 1, item.clone())));
				}
				Value::Attrs(attrs) => {
					let kind = match attrs.select("type") {
						Some(kind) => generators::request_force(&co, kind.clone()).await,
						None => Value::Null,
					};
					if kind.is_catchable() {
						return Ok(kind);
					}
					let derivation =
						matches!(&kind, Value::String(kind) if kind.as_bytes() == b"derivation");
					if derivation && let Some(path) = attrs.select("drvPath") {
						pending.push((depth + 1, path.clone()));
						continue;
					}
					let mut items: Vec<_> = attrs
						.iter_sorted()
						.map(|(_, item)| (depth + 1, item.clone()))
						.collect();
					items.reverse();
					pending.extend(items);
				}
				_ => {}
			}
		}
		Ok(result.unwrap_or(value))
	}
}

/// The directory of the flake being evaluated, if it is a local one.
static FLAKE_DIRECTORY: OnceLock<PathBuf> = OnceLock::new();

/// The local directory a flake reference names.
fn local_flake(reference: &str) -> Option<PathBuf> {
	let path = reference.split(['#', '?']).next()?;
	let path = ["path:", "git+file://", "git+file:"]
		.iter()
		.find_map(|scheme| path.strip_prefix(scheme))
		.unwrap_or(path);
	let path = Path::new(if path.is_empty() { "." } else { path });
	path.canonicalize().ok().filter(|path| path.is_dir())
}

/// Where the user finds `file`: in the working tree of their flake rather
/// than its copy in the store, if both are the same, or else at the physical
/// path in a diverted store.
fn found_at(file: &str) -> Option<String> {
	let physical = instantiate::physical_path(file);
	let read = || std::fs::read(physical.as_deref().unwrap_or(file)).ok();
	let inside = file
		.strip_prefix(nix_compat::store_path::store_dir_with_slash())
		.and_then(|path| path.split_once('/'));
	if let (Some(directory), Some((_, inside))) = (FLAKE_DIRECTORY.get(), inside) {
		// The copy in the store is of the whole repository around the flake.
		let local = directory
			.ancestors()
			.map(|directory| directory.join(inside))
			.find(|local| local.is_file())
			.filter(|local| {
				std::fs::read(local)
					.ok()
					.is_some_and(|text| Some(text) == read())
			});
		if let Some(local) = local {
			return local.to_str().map(str::to_owned);
		}
	}
	physical
}

pub(super) fn run(parsed: Parsed, request: Request) -> Result<ExitCode, Failure> {
	if !parsed.has("expr")
		&& !parsed.has("file")
		&& let Some(directory) = local_flake(parsed.operands.first().map_or("", String::as_str))
	{
		let _ = FLAKE_DIRECTORY.set(directory);
	}
	let mut options = expression::options(&parsed, true)?;
	// The wrapper decides how much is computed.
	options.strict = false;
	options.json = false;
	options.json_display_paths = false;
	options.apply = Some("__noxi_why_force");
	let errors = Rc::<std::cell::RefCell<Vec<noxi_eval::Error>>>::default();
	options.errors = Some(errors.clone());
	let directory = parsed.eval_dir()?;
	let evaluate = |options: &instantiate::Options| {
		instantiate::evaluate_with_builtins(options, &directory, |_| {
			force::builtins().into_iter().collect()
		})
	};

	let recording = Recording::start();
	let evaluated = evaluate(&options);
	let value = match evaluated {
		Ok(evaluated) => evaluated.results.into_iter().next().unwrap_or(Value::Null),
		Err(code) => {
			let errors = std::mem::take(&mut *errors.borrow_mut());
			// Anything but an evaluation error has been printed.
			let Some(error) = errors.last() else {
				return Ok(code);
			};
			let failure = recording.explain(error);
			nix_compat::log::logger::stop();
			if request.json {
				print(&failure_json(&failure)?)?;
			} else {
				print_text(&failure_text(&failure, request.full))?;
			}
			return Ok(code);
		}
	};
	drop(recording);
	let value = match value {
		Value::Thunk(thunk) if thunk.is_evaluated() => thunk.value().clone(),
		value => value,
	};

	// Following dependencies slows the evaluation down several times, so it
	// is a second one, made only for a value that can have any.
	let first = identity(&value);
	if first.is_none() {
		nix_compat::log::logger::stop();
		if request.json {
			print(&format!("{:#}\n", json!({ "version": 1, "status": "ok" })))?;
		} else {
			print_text(&format!("{}\n", no_dependencies(value.type_of())))?;
		}
		return Ok(ExitCode::SUCCESS);
	}
	options.quiet = true;
	let derivation = !matches!(value, Value::String(_));
	let kind = value.type_of();
	drop(value);
	let target = derivation
		.then(|| String::from_utf8_lossy(first.as_deref().unwrap_or_default()).into_owned());
	let recording = Recording::with_contexts(target);
	let repeated = evaluate(&options);
	nix_compat::log::logger::stop();
	let report = match repeated {
		Ok(evaluated) => {
			let value = evaluated.results.into_iter().next().unwrap_or(Value::Null);
			let second = identity(&value);
			let report = recording.dependencies(&value);
			report.map(|mut report| {
				if second != first {
					report.unknown.insert(
						0,
						"the evaluation gave another value when it was repeated to follow store dependencies, and this report is about the repeated one"
							.into(),
					);
				}
				report
			})
		}
		Err(code) => {
			let errors = std::mem::take(&mut *errors.borrow_mut());
			let reason = match errors.last() {
				Some(error) => {
					let failure = recording.explain(error);
					let at = failure
						.raised_at
						.as_ref()
						.map(|location| format!(" at {}", self::at(location)))
						.unwrap_or_default();
					let message = failure
						.message
						.lines()
						.next()
						.unwrap_or_default()
						.to_owned();
					format!("`{message}`{at}")
				}
				None => format!("exit status {code:?}"),
			};
			Some(ContextReport {
				kind: if derivation {
					"derivation".into()
				} else {
					"string".into()
				},
				value: String::from_utf8_lossy(first.as_deref().unwrap_or_default()).into_owned(),
				dependencies: None,
				dropped: vec![],
				unknown: vec![format!(
					"the evaluation succeeded, but failed with {reason} when it was repeated to follow store dependencies, so they are not known"
				)],
			})
		}
	};
	match (report, request.json) {
		(Some(report), true) => print(&report_json(&report)?)?,
		(Some(report), false) => print_text(&report_text(&report))?,
		(None, true) => print(&format!("{:#}\n", json!({ "version": 1, "status": "ok" })))?,
		(None, false) => print_text(&format!("{}\n", no_dependencies(kind)))?,
	}
	Ok(ExitCode::SUCCESS)
}

/// What identifies a value that can have store dependencies: a string's
/// text, or a derivation's `drvPath`.
fn identity(value: &Value) -> Option<Vec<u8>> {
	let value = match value {
		Value::Thunk(thunk) if thunk.is_evaluated() => thunk.value().clone(),
		Value::Thunk(_) => return None,
		value => value.clone(),
	};
	match value {
		Value::String(text) => Some(text.as_bytes().to_vec()),
		Value::Attrs(attrs) if attrs.is_derivation() => {
			identity(&attrs.select("drvPath")?.clone()).or_else(|| Some(vec![]))
		}
		_ => None,
	}
}

fn print(text: &str) -> Result<(), Failure> {
	std::io::stdout().lock().write_all(text.as_bytes())?;
	Ok(())
}

/// Print text that quotes values and source code, which may hold terminal
/// escapes, without them, as the messages of `noxi eval` are.
fn print_text(text: &str) -> Result<(), Failure> {
	let text = nix_compat::log::filter_ansi_escapes(text.as_bytes(), true);
	std::io::stdout().lock().write_all(&text)?;
	Ok(())
}

fn no_dependencies(kind: &str) -> String {
	format!(
		"The evaluation succeeded with a value of type {kind}. Only strings and derivations have store dependencies to explain."
	)
}

/// `value` as the content of the report, with files where the user finds them.
fn versioned(
	status: &str,
	value: serde_json::Result<serde_json::Value>,
) -> Result<String, Failure> {
	fn physical(value: &mut serde_json::Value) {
		match value {
			serde_json::Value::Object(fields) => {
				for (name, value) in fields {
					match value {
						serde_json::Value::String(file) if name == "file" => {
							if let Some(path) = found_at(file) {
								*file = path;
							}
						}
						value => physical(value),
					}
				}
			}
			serde_json::Value::Array(items) => items.iter_mut().for_each(physical),
			_ => {}
		}
	}
	let mut value = value.map_err(|error| error.to_string())?;
	physical(&mut value);
	let mut report = json!({ "version": 1, "status": status });
	if let (Some(report), serde_json::Value::Object(fields)) = (report.as_object_mut(), value) {
		report.extend(fields);
	}
	Ok(format!("{report:#}\n"))
}

fn failure_json(failure: &Explanation) -> Result<String, Failure> {
	versioned("failed", serde_json::to_value(failure))
}

fn report_json(report: &ContextReport) -> Result<String, Failure> {
	versioned("ok", serde_json::to_value(report))
}

/// The path of `file`, relative to the working directory if it is below it.
fn shown_path(file: &str) -> String {
	let found = found_at(file);
	let file = found.as_deref().unwrap_or(file);
	let relative = std::env::current_dir()
		.ok()
		.and_then(|directory| Path::new(file).strip_prefix(directory).ok()?.to_str());
	match relative {
		Some(relative) if !relative.is_empty() => relative.to_owned(),
		_ => file.to_owned(),
	}
}

/// The path of a file in someone else's code, without the store directory.
fn short_path(file: &str) -> String {
	file.strip_prefix(nix_compat::store_path::store_dir_with_slash())
		.and_then(|path| path.split_once('-'))
		.map_or_else(|| shown_path(file), |(_, path)| path.to_owned())
}

fn at(location: &Location) -> String {
	format!(
		"{}:{}:{}",
		shown_path(&location.file),
		location.line,
		location.column
	)
}

/// The source line of a location with the expression underlined.
fn excerpt(out: &mut String, location: &Location, indent: &str) {
	// The line is shown without terminal control sequences, and the marks
	// are placed under what is left.
	let filter = |text: &str| {
		String::from_utf8_lossy(&nix_compat::log::filter_ansi_escapes(text.as_bytes(), true))
			.into_owned()
	};
	let raw = location.source_line.trim_end();
	let before = filter(
		&raw.chars()
			.take(location.column.saturating_sub(1))
			.collect::<String>(),
	);
	let line = filter(raw);
	let start = before.chars().count();
	let number = location.line.to_string();
	// Tabs keep the marks aligned however wide the terminal shows them.
	let padding: String = before
		.chars()
		.map(|c| if c == '\t' { '\t' } else { ' ' })
		.collect();
	let rest = line.chars().count().saturating_sub(start).max(1);
	let _ = writeln!(out, "{indent}{number} | {line}");
	let _ = writeln!(
		out,
		"{indent}{} | {padding}{}",
		" ".repeat(number.len()),
		"^".repeat(location.width.min(rest))
	);
}

fn count(number: usize, name: &str) -> String {
	format!("{number} {name}{}", if number == 1 { "" } else { "s" })
}

/// The expression at `location`, with the attribute of it that is meant.
fn selected(location: &Location) -> String {
	let expression = &location.expression;
	match &location.attribute {
		None => expression.clone(),
		Some(attribute) if expression.contains(char::is_whitespace) => {
			format!("({expression}).{attribute}")
		}
		Some(attribute) => format!("{expression}.{attribute}"),
	}
}

/// Write `step`, leaving out where it was needed if that is `waiting`, the
/// expression just shown, or in code that is not shown.
fn write_step(out: &mut String, label: &str, step: &Step, waiting: Option<&Location>, full: bool) {
	let indent = " ".repeat(label.len());
	let written = match &step.written {
		Some(written) if step.kind == StepKind::Value => {
			let quoted = format!("`{}`", selected(written));
			if step.name.contains(&quoted) {
				format!("  {}", at(written))
			} else if step.name.starts_with('`') {
				format!(" = {quoted}  {}", at(written))
			} else {
				format!(": {quoted}  {}", at(written))
			}
		}
		Some(written) => format!("  {}", at(written)),
		None => String::new(),
	};
	let _ = match step.kind {
		StepKind::Value => writeln!(out, "{label}{}{written}", step.name),
		StepKind::Call => writeln!(out, "{label}call of {}{written}", step.name),
		StepKind::Builtin => writeln!(out, "{label}call of {}", step.name),
		StepKind::Context => writeln!(out, "{label}{}", step.name),
	};
	if let Some(needed) = &step.needed_at
		&& waiting != Some(needed)
		&& step.written.as_ref() != Some(needed)
		&& (full
			|| needed.origin == Origin::User
			|| step.origin().is_none_or(|origin| origin != Origin::User))
	{
		let word = if step.kind == StepKind::Value {
			"needed"
		} else {
			"called"
		};
		let _ = writeln!(
			out,
			"{indent}{word} by `{}`  {}",
			selected(needed),
			at(needed)
		);
	}
	if let Some(waiting) = &step.waiting_for
		&& step.written.as_ref() != Some(waiting)
	{
		let _ = writeln!(
			out,
			"{indent}needs `{}`  {}",
			selected(waiting),
			at(waiting)
		);
	}
}

/// The most files named for a collapsed run.
const SHOWN_FILES: usize = 3;
/// The most entries shown at each end of a long chain.
const SHOWN_LINKS: usize = 30;

fn write_links(out: &mut String, links: &[Link]) {
	let mut waiting: Option<&Location> = None;
	for (index, link) in links.iter().enumerate() {
		if links.len() > 2 * SHOWN_LINKS
			&& (SHOWN_LINKS..links.len() - SHOWN_LINKS).contains(&index)
		{
			if index == SHOWN_LINKS {
				let _ = writeln!(
					out,
					"       ({} more entries; --json lists them)",
					links.len() - 2 * SHOWN_LINKS
				);
			}
			waiting = None;
			continue;
		}
		let label = format!("  {:>2}. ", index + 1);
		let indent = " ".repeat(label.len());
		match link {
			Link::Step(step) => {
				write_step(out, &label, step, waiting, false);
				waiting = step.waiting_for.as_ref();
			}
			Link::Collapsed {
				steps,
				files,
				contexts,
			} => {
				waiting = None;
				if *steps > 0 {
					let mut names: Vec<String> = files
						.iter()
						.take(SHOWN_FILES)
						.map(|entry| format!("{} ({})", short_path(&entry.file), entry.steps))
						.collect();
					if files.len() > SHOWN_FILES {
						names.push(format!("{} more", files.len() - SHOWN_FILES));
					}
					let _ = writeln!(
						out,
						"{label}{} outside your files: {}",
						count(*steps, "step"),
						names.join(", ")
					);
				}
				for (index, context) in contexts.iter().enumerate() {
					let lead = if *steps == 0 && index == 0 {
						&label
					} else {
						&indent
					};
					let _ = writeln!(out, "{lead}{context}");
				}
			}
			Link::Repeated { links, times } => {
				waiting = None;
				let _ = writeln!(
					out,
					"{label}the last {} repeated {}",
					if *links == 1 {
						"entry".to_owned()
					} else {
						format!("{links} entries")
					},
					if *times == 1 {
						"once more".to_owned()
					} else {
						format!("{times} more times")
					}
				);
			}
		}
	}
}

fn write_unknown(out: &mut String, unknown: &[String]) {
	if unknown.is_empty() {
		return;
	}
	let _ = writeln!(out, "\nNot determined:");
	for reason in unknown {
		let _ = writeln!(out, "  - {reason}");
	}
}

fn write_cycle(out: &mut String, cycle: &Cycle) {
	let _ = writeln!(
		out,
		"\nCycle ({}{}):",
		if cycle.complete { "" } else { "at least " },
		if cycle.steps == 1 && cycle.complete {
			"1 step, which needs its own value".to_owned()
		} else if cycle.steps == 1 {
			"1 step".to_owned()
		} else {
			format!(
				"{} steps, each needing the next, and the last needing the first",
				cycle.steps
			)
		}
	);
	write_links(out, &cycle.links);
	let _ = writeln!(out, "       back to 1.");
	if !cycle.in_user_files {
		let _ = writeln!(out, "  None of these are in your files.");
	}
}

fn write_operands(out: &mut String, operands: &[Operand], direct: bool) {
	if operands.is_empty() {
		return;
	}
	let _ = writeln!(
		out,
		"\n{}",
		if direct {
			"Values it used:"
		} else {
			"Values of yours that the failing code used:"
		}
	);
	for operand in operands {
		let _ = write!(out, "  `{}`", operand.expression);
		if let Some(call) = &operand.passed_to {
			let end = if operand.through.is_empty() { "" } else { "," };
			let _ = write!(out, ", passed to `{call}`{end}");
		}
		for (index, location) in operand.through.iter().enumerate() {
			let attribute = location
				.attribute
				.as_ref()
				.map(|attribute| format!(" the attribute `{attribute}` of"))
				.unwrap_or_default();
			let _ = write!(
				out,
				"{}{attribute} `{}`  {}",
				if index == 0 { " is" } else { "\n    from" },
				location.expression,
				at(location)
			);
		}
		let _ = writeln!(out);
		if !operand.definitions.is_empty() {
			let _ = writeln!(out, "    is an option, by its name defined or declared at:");
			for definition in &operand.definitions {
				let _ = writeln!(out, "      `{}`  {}", definition.expression, at(definition));
			}
		}
		if let Some(set) = &operand.set_at {
			let verb = if operand.set_at_attribute {
				"is the set with"
			} else {
				"was set by"
			};
			let _ = writeln!(out, "    {verb} `{}`  {}", set.expression, at(set));
		}
		if let Some(reason) = &operand.unknown {
			let _ = writeln!(out, "    origin not determined: {reason}");
		}
	}
}

/// The values the failing expression used, and what it computed of others.
fn write_used(out: &mut String, failure: &Explanation, direct: bool) {
	write_operands(out, &failure.operands, direct);
	if let Some(last) = &failure.computed_last {
		let _ = writeln!(
			out,
			"\nThe value the failing operation computed last, which need not be the one at fault:\n  `{}`  {}",
			last.expression,
			at(last)
		);
	}
}

fn failure_text(failure: &Explanation, full: bool) -> String {
	let mut out = String::new();
	let _ = writeln!(out, "error: {}", failure.message);
	if !failure.suggestions.is_empty() {
		let _ = writeln!(out, "Did you mean {}?", failure.suggestions.join(" or "));
	}
	// A definition the message names is closer to the cause than the last
	// expression before the module system took over.
	let definitions = |out: &mut String| {
		if !failure.definitions.is_empty() {
			let _ = writeln!(
				out,
				"\nDefinitions in your files that the message is about:"
			);
			for definition in &failure.definitions {
				let _ = writeln!(out, "  {}", at(definition));
				excerpt(out, definition, "  ");
			}
		}
		for known in &failure.candidates {
			let other = match &known.alias_of {
				Some(option) => format!(", another name of `{option}`,"),
				None => String::new(),
			};
			let _ = writeln!(
				out,
				"\nDefinitions of `{}`{other} in your files (it is not known if the message is about any of these):",
				known.option
			);
			for definition in &known.definitions {
				let _ = writeln!(out, "  {}", at(definition));
				excerpt(out, definition, "  ");
			}
			if let Some(call) = &known.renamed_at {
				let _ = writeln!(out, "  It is made another name at {}.", at(call));
			}
		}
		if let Some(option) = &failure.without_value {
			if !option.definitions.is_empty() {
				let _ = writeln!(
					out,
					"\nDefinitions of `{}` in your files, which gave it no value:",
					option.option
				);
				for definition in &option.definitions {
					let _ = writeln!(out, "  {}", at(definition));
					excerpt(out, definition, "  ");
				}
			}
			if !option.declarations.is_empty() {
				let _ = writeln!(out, "\n`{}` is declared at:", option.option);
				for declaration in &option.declarations {
					let _ = writeln!(out, "  {}", at(declaration));
					excerpt(out, declaration, "  ");
				}
			}
		}
	};
	let direct = failure.cause.as_ref().is_some_and(|cause| cause.direct);
	if !direct {
		definitions(&mut out);
		write_used(&mut out, failure, direct);
	}
	if let Some(cause) = &failure.cause {
		let binding = match &cause.binding {
			Some(binding) => format!(", in `{binding}`"),
			None => String::new(),
		};
		let _ = writeln!(
			out,
			"\n{} {}{binding}",
			if cause.direct {
				"Raised at"
			} else if cause.location.origin == Origin::User {
				"Last expression in your files:"
			} else {
				"Last expression shown:"
			},
			at(&cause.location)
		);
		excerpt(&mut out, &cause.location, "  ");
		if !cause.direct {
			let _ = match &failure.raised_at {
				Some(raised) => writeln!(
					out,
					"  The error was raised on its behalf at {}.",
					at(raised)
				),
				None => writeln!(out, "  The error itself has no position in a source file."),
			};
		}
	}
	if direct {
		definitions(&mut out);
		write_used(&mut out, failure, direct);
	}
	if failure.cause.is_none()
		&& let Some(raised) = &failure.raised_at
	{
		let _ = writeln!(out, "\nThe error was raised at {}.", at(raised));
	}
	if let Some(cycle) = &failure.cycle {
		write_cycle(&mut out, cycle);
	}
	if full && !failure.frames.is_empty() {
		let _ = writeln!(out, "\nEvery step, from the first consumer to the failure:");
		let mut waiting = None;
		for (index, step) in failure.frames.iter().enumerate() {
			write_step(
				&mut out,
				&format!("  {:>3}. ", index + 1),
				step,
				waiting,
				true,
			);
			waiting = step.waiting_for.as_ref();
		}
	} else {
		let (heading, chain) = match &failure.cycle {
			Some(cycle) => (
				"How the cycle was reached, from the first consumer:",
				&cycle.reached_through,
			),
			None => (
				"How it was reached, from the first consumer to the failure:",
				&failure.chain,
			),
		};
		if !chain.is_empty() {
			let _ = writeln!(out, "\n{heading}");
			write_links(&mut out, chain);
		}
		if failure
			.chain
			.iter()
			.any(|link| matches!(link, Link::Collapsed { .. }))
		{
			let _ = writeln!(out, "\n--full lists the steps outside your files.");
		}
	}
	write_unknown(&mut out, &failure.unknown);
	out
}

fn location(location: Option<&Location>) -> String {
	location.map_or_else(
		|| "at an unknown position".to_owned(),
		|location| format!("at {}", at(location)),
	)
}

/// Say how many other operations can be meant, all of which `did` the same.
fn write_others(out: &mut String, others: Others, what: &str, did: &str, indent: &str) {
	if others.other_places > 0 || others.more_places {
		let _ = writeln!(
			out,
			"{indent}{}{} {did}, and this is one of them",
			if others.more_places { "at least " } else { "" },
			count(others.other_places, what)
		);
	}
}

fn write_source(out: &mut String, source: &Source, indent: &str) {
	let same = ("other operation", "produced the same text");
	let (others, (what, did)) = match source {
		Source::Derivation {
			name,
			location: written,
			others,
		} => {
			let _ = writeln!(
				out,
				"{indent}from the derivation `{name}`, named {}",
				location(written.as_ref())
			);
			(*others, ("other place", "named the same derivation"))
		}
		Source::Path {
			location: written,
			others,
		} => {
			let _ = writeln!(
				out,
				"{indent}from a path copied to the store {}",
				location(written.as_ref())
			);
			(*others, same)
		}
		Source::Builtin {
			name,
			location: written,
			others,
		} => {
			let _ = writeln!(
				out,
				"{indent}added by `builtins.{name}` {}",
				location(written.as_ref())
			);
			(*others, same)
		}
		Source::Unknown { reason } => {
			let _ = writeln!(out, "{indent}origin not determined: {reason}");
			return;
		}
	};
	write_others(out, others, what, did, &format!("{indent}  "));
}

fn write_hop(out: &mut String, hop: &Hop) {
	let shown = hop.part.as_ref().or(hop.location.as_ref());
	let expression = shown.map_or(String::new(), |shown| format!(" `{}`", shown.expression));
	let _ = match hop.operation.as_str() {
		"attribute" => writeln!(
			out,
			"    in the attribute {}",
			location(hop.location.as_ref())
		),
		"interpolation" | "concatenation" => writeln!(
			out,
			"    through the {}{} {}",
			hop.operation,
			expression,
			location(shown)
		),
		name => writeln!(out, "    through `{name}` {}", location(shown)),
	};
	if let Some(caller) = &hop.called_from {
		let _ = writeln!(
			out,
			"      called for `{}` at {}",
			caller.expression,
			at(caller)
		);
	}
	if hop.other_parts > 0 {
		let _ = writeln!(
			out,
			"      {} of the same expression carried it as well",
			count(hop.other_parts, "other part")
		);
	}
	if hop.unchanged {
		let _ = writeln!(
			out,
			"      the text is the same without this, so it need not have passed through it"
		);
	}
	write_others(
		out,
		Others {
			other_places: hop.other_places,
			more_places: hop.more_places,
		},
		"other operation",
		"produced the same text",
		"      ",
	);
}

fn dependency_name(kind: &str, path: &str, output: Option<&String>) -> String {
	match (kind, output) {
		(_, Some(output)) => format!("output `{output}` of {path}"),
		("derivation", None) => format!("{path} and everything needed to build it"),
		_ => path.to_owned(),
	}
}

fn write_dependency(out: &mut String, dependency: &Dependency) {
	let attribute = match &dependency.attribute {
		Some(attribute) => format!("`{attribute}`: "),
		None => String::new(),
	};
	let _ = writeln!(
		out,
		"\n  {attribute}{}",
		dependency_name(
			dependency.kind,
			&dependency.path,
			dependency.output.as_ref()
		)
	);
	for hop in &dependency.through {
		write_hop(out, hop);
	}
	if dependency.omitted > 0 {
		let _ = writeln!(
			out,
			"    through {}, not listed here",
			count(dependency.omitted, "more operation")
		);
	}
	if dependency.incomplete {
		let _ = writeln!(out, "    through operations that are not recorded");
	}
	write_source(out, &dependency.source, "    ");
}

fn report_text(report: &ContextReport) -> String {
	let mut out = String::new();
	let object = match report.kind.as_str() {
		"string" => format!("the string `{}`", report.value),
		"derivation" => format!("the derivation `{}`", report.value),
		kind => {
			let _ = writeln!(out, "{}", no_dependencies(kind));
			write_unknown(&mut out, &report.unknown);
			return out;
		}
	};
	let subject = format!("T{}", &object[1..]);
	match report.dependencies.as_deref() {
		None => {
			let _ = writeln!(
				out,
				"The store dependencies of {object} could not be followed."
			);
		}
		Some([]) => {
			let _ = writeln!(out, "{subject} has no store dependencies.");
		}
		Some(dependencies) => {
			let _ = writeln!(
				out,
				"{subject} has {}:",
				match dependencies.len() {
					1 => "1 store dependency".to_owned(),
					number => format!("{number} store dependencies"),
				}
			);
			for dependency in dependencies {
				write_dependency(&mut out, dependency);
			}
		}
	}
	if !report.dropped.is_empty() {
		let _ = writeln!(out, "\nDropped on the way, so it does not depend on them:");
		for dropped in &report.dropped {
			let _ = writeln!(
				out,
				"\n  {}",
				dependency_name(dropped.kind, &dropped.path, dropped.output.as_ref())
			);
			let _ = writeln!(
				out,
				"    dropped by `builtins.{}` {}",
				dropped.builtin,
				location(dropped.location.as_ref())
			);
			if let Some(caller) = &dropped.called_from {
				let _ = writeln!(
					out,
					"      called for `{}` at {}",
					caller.expression,
					at(caller)
				);
			}
			write_source(&mut out, &dropped.source, "    ");
		}
	}
	write_unknown(&mut out, &report.unknown);
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	fn rewritten(args: &[&str]) -> (Vec<String>, bool, bool) {
		let mut args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
		let request = arguments(&mut args)
			.ok()
			.flatten()
			.expect("arguments of an evaluation");
		(args, request.json, request.full)
	}

	#[test]
	fn takes_its_own_options_and_leaves_the_rest_to_eval() {
		assert_eq!(
			rewritten(&["why", "--json", "--expr", "--full", "a.b"]),
			(
				vec![
					"eval".into(),
					"--expr".into(),
					"--full".into(),
					"a.b".into()
				],
				true,
				false
			)
		);
		assert_eq!(
			rewritten(&["why", "--full", ".#x", "--", "--json"]),
			(
				vec!["eval".into(), ".#x".into(), "--".into(), "--json".into()],
				false,
				true
			)
		);
		let mut raw = vec!["why".to_owned(), "--raw".to_owned()];
		assert!(matches!(arguments(&mut raw), Err(Failure::Usage(_))));
	}
}
