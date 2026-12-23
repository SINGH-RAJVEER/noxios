//! `noxi outputs show` and `noxi outputs check`: the outputs of a flake as
//! the flake's own `schemas` output describes them. The format is that of
//! flake-schemas (<https://github.com/DeterminateSystems/flake-schemas>).
//!
//! A schema is code of the project, so it can throw, return anything, or
//! fail in ways that Nix code cannot catch. Each output is evaluated in a
//! process of its own, and one that fails is taken apart until the part that
//! fails is found.
use std::collections::BTreeSet;
use std::fmt::Write;
use std::process::ExitCode;
use std::time::Duration;

use noxi_build::settings::BuildSettings;
use serde_json::{Value, json};

use super::super::command_store::print_json;
use super::duplicates::system;
use super::trial::{self, Noxi};
use super::{Arguments, flake_edit, plural, seal};
use crate::cli::Failure;
use crate::instantiate::nix_string_literal;

pub(super) const SHOW_USAGE: &str =
	"Usage: noxi outputs show [--json] [--all-systems] [--legacy] [--time-limit SECONDS] [FLAKE]

Show the outputs of a flake as the flake's own `schemas` output describes
them. A schema is an attribute set with `version = 1`, `doc` and `inventory`,
a function from the output to a tree of nodes, in the format of
flake-schemas. Outputs without a schema are listed as such; for the
conventional ones there is `noxi flake show`.

  --all-systems  include nodes for other systems
  --legacy       include nodes that a schema marks as legacy
  --time-limit N end each evaluation after N seconds (default: 120; 0 for no
                 limit) and name the part that took longer
  --json         print JSON

The exit status is 1 if a schema could not be used.";

pub(super) const CHECK_USAGE: &str =
	"Usage: noxi outputs check [--json] [--no-build] [--all-systems] [--legacy] [--time-limit SECONDS] [FLAKE]

Check the outputs of a flake with the flake's own `schemas` output: each
schema has to be well formed, each of its `evalChecks` has to be true, and
each `derivationAttrPath` has to lead to a derivation that evaluates. The
derivations of nodes with `isFlakeCheck` are built if they are for this
system: `forSystems` of the node, or of the nearest node above it that has
one, and the `system` of the derivation have to allow it. The others are
listed with the reason. Outputs without a schema are listed as not checked;
for the conventional ones there is `noxi flake check`.

  --no-build     do not build, and list what was not built
  --all-systems  include nodes for other systems, whose derivations are only
                 evaluated
  --legacy       include nodes that a schema marks as legacy
  --time-limit N end each evaluation after N seconds (default: 120; 0 for no
                 limit), which fails the check that took longer; builds have
                 the setting `timeout`
  --json         print JSON

The exit status is 0 if every check passed, and 1 if one failed, if a schema
could not be used, or if there was no schema and so nothing was checked.";

const DRIVER: &str = include_str!("outputs.nix");

/// Outputs that `noxi flake show` and `noxi flake check` know.
const CONVENTIONAL: &[&str] = &[
	"apps",
	"bundlers",
	"checks",
	"defaultApp",
	"defaultBundler",
	"defaultPackage",
	"defaultTemplate",
	"devShell",
	"devShells",
	"formatter",
	"hydraJobs",
	"legacyPackages",
	"nixosConfigurations",
	"nixosModule",
	"nixosModules",
	"overlay",
	"overlays",
	"packages",
	"templates",
];

/// The parts of a node, in the order in which they are taken apart. The
/// first two decide whether the others are looked at.
const PARTS: &[&str] = &[
	"forSystems",
	"isLegacy",
	"what",
	"shortDescription",
	"isFlakeCheck",
	"derivationAttrPath",
	"children",
	"evalChecks",
];

/// How many evaluations may be spent on finding the failing parts of one
/// output.
const MOST_RUNS: usize = 200;

/// How many of them may take longer than the time limit. One check that does
/// not end takes one more for each level that it is below the output.
const MOST_TIMEOUTS: usize = 8;

/// How many seconds an evaluation can take if nothing else was asked for.
const TIME_LIMIT: u64 = 120;

#[derive(Default)]
struct Node {
	what: Option<String>,
	description: Option<String>,
	omitted: Option<String>,
	children: Vec<(String, Node)>,
	/// Names of checks and why they fail, if they do.
	checks: Vec<(String, Option<String>)>,
	derivation: Option<Derivation>,
	is_check: bool,
	/// Whether the node is for the current system, as far as it or a node
	/// above it says.
	here: bool,
	/// Whether it has the `derivation` of an earlier draft of the format.
	earlier: bool,
	/// Whether `derivationAttrPath` could be read.
	unread: bool,
	problems: Vec<String>,
}

struct Derivation {
	attribute: Vec<String>,
	path: Option<String>,
	system: Option<String>,
}

struct Inspector<'a> {
	noxi: &'a Noxi,
	reference: String,
	system: String,
	all_systems: bool,
	legacy: bool,
	evaluate: bool,
	runs: std::cell::Cell<usize>,
	/// Whether the output was already said to be too much to inspect.
	stopped: std::cell::Cell<bool>,
}

fn nix_list(items: &[impl AsRef<str>]) -> String {
	let items: Vec<String> = items
		.iter()
		.map(|item| nix_string_literal(item.as_ref()))
		.collect();
	format!("[ {} ]", items.join(" "))
}

/// The first line of an error, which may quote a long value.
fn brief(error: &str) -> String {
	let line = error.lines().next().unwrap_or("");
	if line.chars().count() > 300 {
		format!("{}...", line.chars().take(300).collect::<String>())
	} else {
		line.to_owned()
	}
}

/// The name of a type in a sentence.
fn article(kind: &str) -> String {
	let article = if kind.starts_with(['a', 'e', 'i', 'o', 'u']) {
		"an"
	} else {
		"a"
	};
	format!("{article} {kind}")
}

struct Query<'a> {
	output: &'a str,
	path: &'a [String],
	parts: &'a [&'a str],
	deep: bool,
	check: Option<&'a str>,
	catch: bool,
	/// Whether the schema allows import from derivation.
	ifd: bool,
}

impl Inspector<'_> {
	fn query(&self, query: &Query) -> Result<Value, String> {
		let function = format!(
			"({DRIVER}) {{ output = {}; path = {}; parts = {}; deep = {}; check = {}; evaluate = {}; catch = {}; system = {}; allSystems = {}; legacy = {}; }}",
			nix_string_literal(query.output),
			nix_list(query.path),
			nix_list(query.parts),
			query.deep,
			query.check.map_or("null".into(), nix_string_literal),
			self.evaluate,
			query.catch,
			nix_string_literal(&self.system),
			self.all_systems,
			self.legacy,
		);
		self.apply(&function, query.ifd)
	}

	fn apply(&self, function: &str, ifd: bool) -> Result<Value, String> {
		let more: Vec<String> = if ifd {
			Vec::new()
		} else {
			["--option", "allow-import-from-derivation", "false"]
				.map(str::to_owned)
				.to_vec()
		};
		self.noxi
			.apply(&format!("{}#.", self.reference), function, &more)
			.map_err(|error| seal::Secrets::plain_lines(&brief(&error)))
	}

	/// Whether another evaluation may be spent on a failure.
	fn spend(&self) -> bool {
		let runs = self.runs.get();
		self.runs.set(runs + 1);
		runs < MOST_RUNS && self.noxi.timeouts.get() < MOST_TIMEOUTS
	}

	/// Why something that threw did, found by not catching it.
	fn reason(
		&self,
		output: &str,
		path: &[String],
		parts: &[&str],
		check: Option<&str>,
		ifd: bool,
	) -> String {
		if !self.spend() {
			return "it throws".into();
		}
		match self.query(&Query {
			output,
			path,
			parts,
			deep: false,
			check,
			catch: false,
			ifd,
		}) {
			Err(error) => format!("it fails: {error}"),
			Ok(_) => "it throws".into(),
		}
	}

	/// The node at `path` and what is below it.
	fn node(&self, output: &str, path: &[String], ifd: bool, here: bool) -> Node {
		match self.query(&Query {
			output,
			path,
			parts: PARTS,
			deep: true,
			check: None,
			catch: true,
			ifd,
		}) {
			Ok(value) => self.read(output, path, &value, ifd, here),
			Err(error) => self.take_apart(output, path, &error, ifd, here),
		}
	}

	/// A node of an evaluation that succeeded, below one that is `here`.
	fn read(&self, output: &str, path: &[String], value: &Value, ifd: bool, here: bool) -> Node {
		let mut node = Node {
			here,
			..Default::default()
		};
		self.merge(&mut node, output, path, value, ifd);
		node.finish();
		for child in value["children"].as_array().into_iter().flatten() {
			let name = child["name"].as_str().unwrap_or("").to_owned();
			if child["tooDeep"] == true {
				node.problems.push(
					"the inventory is nested more than 32 deep; the rest was not inspected".into(),
				);
				continue;
			}
			let mut below = path.to_vec();
			below.push(name.clone());
			let child = self.read(output, &below, &child["node"], ifd, node.here);
			node.children.push((name, child));
		}
		node
	}

	/// Add what an evaluation found out about the node itself.
	fn merge(&self, node: &mut Node, output: &str, path: &[String], value: &Value, ifd: bool) {
		if value["threw"] == true {
			node.problems.push(format!(
				"the inventory cannot be evaluated: {}",
				self.reason(output, path, &[], None, ifd)
			));
			return;
		}
		if let Some(kind) = value["wrong"].as_str() {
			node.problems.push(format!(
				"an inventory node has to be an attribute set, but this is {}",
				article(kind)
			));
			return;
		}
		if let Some(omitted) = value["omitted"].as_str() {
			node.omitted = Some(omitted.to_owned());
		}
		node.earlier |= value["earlier"] == true;
		for (name, field) in value["fields"].as_object().into_iter().flatten() {
			node.unread |= name == "derivationAttrPath"
				&& (field["threw"] == true || field["wrong"].is_string());
			if field["threw"] == true {
				node.problems.push(format!(
					"`{name}` cannot be evaluated: {}",
					self.reason(output, path, &[name], None, ifd)
				));
			} else if let Some(kind) = field["wrong"].as_str() {
				let expected = match name.as_str() {
					"what" | "shortDescription" => "a string",
					"forSystems" => "a list of strings",
					"derivationAttrPath" => "a list of strings or null",
					"isLegacy" | "isFlakeCheck" => "a Boolean",
					_ => "an attribute set",
				};
				let kind = if kind == "list" {
					"list of something else"
				} else {
					kind
				};
				node.problems.push(format!(
					"`{name}` has to be {expected}, but it is {}",
					article(kind)
				));
			} else {
				let value = &field["value"];
				match name.as_str() {
					"what" => node.what = value.as_str().map(str::to_owned),
					"shortDescription" => {
						node.description = value
							.as_str()
							.filter(|text| !text.is_empty())
							.map(str::to_owned);
					}
					"isFlakeCheck" => node.is_check = value == true,
					"forSystems" => {
						if let Some(systems) = value.as_array() {
							node.here =
								systems.iter().any(|system| *system == self.system.as_str());
						}
					}
					"derivationAttrPath" => {
						node.derivation = value.as_array().map(|names| {
							let mut attribute = vec![output.to_owned()];
							attribute.extend_from_slice(path);
							attribute
								.extend(names.iter().filter_map(|n| n.as_str().map(str::to_owned)));
							Derivation {
								attribute,
								path: None,
								system: None,
							}
						});
					}
					_ => {}
				}
			}
		}
		for check in value["checks"].as_array().into_iter().flatten() {
			let Some(name) = check["name"].as_str() else {
				continue;
			};
			let failure = match check["result"].as_str() {
				None if !self.evaluate => continue,
				Some("passed") => None,
				Some("failed") => Some("it is false".to_owned()),
				Some("threw") => Some(self.reason(output, path, &["evalChecks"], Some(name), ifd)),
				Some(other) => Some(format!(
					"it has to be a Boolean, but it is {}",
					article(other.strip_prefix("wrong ").unwrap_or(other))
				)),
				None => continue,
			};
			node.checks.push((name.to_owned(), failure));
		}
		let derivation = &value["derivation"];
		if derivation.is_object()
			&& let Some(found) = &mut node.derivation
		{
			let shown = flake_edit::attribute_path(&found.attribute);
			if let Some(path) = derivation["drvPath"].as_str() {
				found.path = Some(path.to_owned());
				found.system = derivation["system"].as_str().map(str::to_owned);
			} else if let Some(missing) = derivation["missing"].as_str() {
				node.problems.push(format!(
					"`derivationAttrPath` leads to {shown}, but there is no attribute '{missing}' on the way"
				));
			} else if let Some(kind) = derivation["wrong"].as_str() {
				node.problems.push(format!(
					"`derivationAttrPath` leads to {shown}, which is {} and not a derivation",
					article(kind)
				));
			} else {
				node.problems.push(format!(
					"the derivation {shown} does not evaluate: {}",
					self.reason(output, path, &["derivationAttrPath"], None, ifd)
				));
			}
		}
	}

	/// Find out what is wrong with a node whose evaluation failed as a whole.
	fn take_apart(
		&self,
		output: &str,
		path: &[String],
		error: &str,
		ifd: bool,
		here: bool,
	) -> Node {
		let mut node = Node {
			here,
			..Default::default()
		};
		let budget = |node: &mut Node| {
			let left = self.spend();
			if !left && !self.stopped.replace(true) {
				let after = if self.noxi.timeouts.get() < MOST_TIMEOUTS {
					format!("{MOST_RUNS} evaluations of failing parts")
				} else {
					format!("{MOST_TIMEOUTS} evaluations that took longer than the time limit")
				};
				node.problems.push(format!(
					"the rest of `{output}` was not inspected, after {after}; the error here was: {error}"
				));
			}
			left
		};
		let ask = |parts: &[&str], check: Option<&str>| {
			self.query(&Query {
				output,
				path,
				parts,
				deep: false,
				check,
				catch: true,
				ifd,
			})
		};
		if !budget(&mut node) {
			return node;
		}
		if let Err(error) = ask(&[], None) {
			node.problems
				.push(format!("the inventory cannot be evaluated: {error}"));
			return node;
		}
		for part in PARTS {
			if node.omitted.is_some() {
				break;
			}
			if !budget(&mut node) {
				return node;
			}
			let result = if *part == "evalChecks" {
				// Name the checks first; each is evaluated on its own below.
				let quiet = Inspector {
					noxi: self.noxi,
					reference: self.reference.clone(),
					system: self.system.clone(),
					runs: std::cell::Cell::new(0),
					stopped: std::cell::Cell::new(false),
					evaluate: false,
					..*self
				};
				quiet.query(&Query {
					output,
					path,
					parts: &["evalChecks"],
					deep: false,
					check: None,
					catch: true,
					ifd,
				})
			} else {
				ask(&[*part], None)
			};
			let value = match result {
				Ok(value) => value,
				Err(error) => {
					node.unread |= *part == "derivationAttrPath";
					node.problems.push(if *part == "derivationAttrPath" {
						format!("the derivation cannot be evaluated: {error}")
					} else {
						format!("`{part}` cannot be evaluated: {error}")
					});
					continue;
				}
			};
			let names = |list: &Value| -> Vec<String> {
				list.as_array()
					.into_iter()
					.flatten()
					.filter_map(|item| item["name"].as_str().map(str::to_owned))
					.collect()
			};
			match *part {
				"evalChecks" => {
					let mut own = value.clone();
					own["checks"] = json!([]);
					self.merge(&mut node, output, path, &own, ifd);
					for name in names(&value["checks"]).iter().filter(|_| self.evaluate) {
						if !budget(&mut node) {
							return node;
						}
						match ask(&["evalChecks"], Some(name)) {
							Ok(value) => self.merge(&mut node, output, path, &value, ifd),
							Err(error) => node
								.checks
								.push((name.clone(), Some(format!("it fails: {error}")))),
						}
					}
				}
				"children" => {
					self.merge(&mut node, output, path, &value, ifd);
					for name in names(&value["children"]) {
						if !budget(&mut node) {
							return node;
						}
						let mut below = path.to_vec();
						below.push(name.clone());
						let child = self.node(output, &below, ifd, node.here);
						node.children.push((name, child));
					}
				}
				_ => self.merge(&mut node, output, path, &value, ifd),
			}
		}
		node.finish();
		node.problems.dedup();
		node
	}
}

impl Node {
	/// Say what only the whole node tells.
	fn finish(&mut self) {
		if self.derivation.is_some() || self.omitted.is_some() || self.unread {
			return;
		}
		if self.earlier {
			self.problems.push(
				"`derivation` is from an earlier draft of the format and was not looked at; use `derivationAttrPath`"
					.into(),
			);
		} else if self.is_check {
			self.problems.push(
				"`isFlakeCheck` is true, but no `derivationAttrPath` says what to build".into(),
			);
		}
	}
}

/// What a schema says about itself, checked.
struct Schema {
	name: String,
	doc: Option<String>,
	ifd: bool,
	/// Whether the flake has the output.
	present: bool,
	usable: bool,
	problems: Vec<String>,
	root: Option<Node>,
}

struct Report {
	/// The outputs of the flake.
	outputs: Vec<String>,
	schemas: Vec<Schema>,
	/// Why the `schemas` output as a whole cannot be used.
	error: Option<String>,
	declared: bool,
}

fn inspect(args: &Arguments, evaluate: bool) -> Result<(Report, String), Failure> {
	let reference = match args.parsed.operands.as_slice() {
		[] => ".".to_owned(),
		[reference] if !reference.contains('#') => reference.clone(),
		_ => return Err(Failure::Usage("give one flake, without an output".into())),
	};
	let mut noxi = Noxi::new(args);
	noxi.limit = match args.value("time-limit") {
		None => Some(TIME_LIMIT),
		Some(text) => {
			let seconds: u64 = text
				.parse()
				.map_err(|_| Failure::Usage(format!("--time-limit takes seconds, not '{text}'")))?;
			(seconds > 0).then_some(seconds)
		}
	}
	.map(Duration::from_secs);
	let inspector = Inspector {
		noxi: &noxi,
		reference,
		system: system(args),
		all_systems: args.has("all-systems"),
		legacy: args.has("legacy"),
		evaluate,
		runs: std::cell::Cell::new(0),
		stopped: std::cell::Cell::new(false),
	};
	let outputs = inspector
		.apply("flake: builtins.attrNames flake.outputs", true)
		.map_err(|error| Failure::Error(format!("the outputs cannot be evaluated: {error}")))?;
	let outputs: Vec<String> =
		serde_json::from_value(outputs).map_err(|e| Failure::Error(e.to_string()))?;
	let mut report = Report {
		declared: outputs.iter().any(|name| name == "schemas"),
		outputs,
		schemas: Vec::new(),
		error: None,
	};
	if !report.declared {
		return Ok((report, inspector.system));
	}
	let names = inspector.apply(
		"flake: let s = flake.outputs.schemas; in if builtins.isAttrs s then builtins.attrNames s else builtins.typeOf s",
		true,
	);
	let names: Vec<String> = match names {
		Err(error) => {
			report.error = Some(format!("`schemas` cannot be evaluated: {error}"));
			return Ok((report, inspector.system));
		}
		Ok(Value::String(kind)) => {
			report.error = Some(format!(
				"`schemas` has to be an attribute set, but it is {}",
				article(&kind)
			));
			return Ok((report, inspector.system));
		}
		Ok(names) => serde_json::from_value(names).map_err(|e| Failure::Error(e.to_string()))?,
	};
	for name in names {
		report
			.schemas
			.push(schema(&inspector, &report.outputs, name));
	}
	Ok((report, inspector.system))
}

fn schema(inspector: &Inspector, outputs: &[String], name: String) -> Schema {
	let mut result = Schema {
		present: outputs.contains(&name),
		name,
		doc: None,
		ifd: true,
		usable: true,
		problems: Vec::new(),
		root: None,
	};
	let schema = format!(
		"flake.outputs.schemas.${{{}}}",
		nix_string_literal(&result.name)
	);
	// Each attribute on its own, so that a bad one does not hide the others.
	let ask = |expression: &str| {
		inspector.apply(&format!("flake: let s = {schema}; in {expression}"), true)
	};
	let all = ask(
		"if !(builtins.isAttrs s) then builtins.typeOf s else {
	version = s.version or null;
	inventory = if s ? inventory then builtins.typeOf s.inventory else null;
	doc = let d = s.doc or null; in if d == null || builtins.isString d then { value = d; } else { wrong = builtins.typeOf d; };
	allowIFD = let a = s.allowIFD or true; in if builtins.isBool a then { value = a; } else { wrong = builtins.typeOf a; };
}",
	);
	let value = match all {
		Err(error) => {
			result.usable = false;
			result
				.problems
				.push(format!("the schema cannot be evaluated: {error}"));
			return result;
		}
		Ok(Value::String(kind)) => {
			result.usable = false;
			result.problems.push(format!(
				"a schema has to be an attribute set, but this is {}",
				article(&kind)
			));
			return result;
		}
		Ok(value) => value,
	};
	if value["version"] != 1 {
		result.usable = false;
		result.problems.push(if value["version"].is_null() {
			"the schema has no `version`; this command knows version 1".into()
		} else {
			format!(
				"the schema has version {}; this command knows version 1",
				value["version"]
			)
		});
	}
	match value["inventory"].as_str() {
		Some("lambda") => {}
		None => {
			result.usable = false;
			result
				.problems
				.push("the schema has no `inventory` function".into());
		}
		Some(kind) => {
			result.usable = false;
			result.problems.push(format!(
				"`inventory` has to be a function, but it is {}",
				article(kind)
			));
		}
	}
	if let Some(kind) = value["doc"]["wrong"].as_str() {
		result.problems.push(format!(
			"`doc` has to be a string, but it is {}",
			article(kind)
		));
	}
	if let Some(kind) = value["allowIFD"]["wrong"].as_str() {
		result.problems.push(format!(
			"`allowIFD` has to be a Boolean, but it is {}",
			article(kind)
		));
	}
	result.doc = value["doc"]["value"].as_str().map(str::to_owned);
	result.ifd = value["allowIFD"]["value"] != false;
	if result.usable && result.present {
		inspector.runs.set(0);
		inspector.stopped.set(false);
		inspector.noxi.timeouts.set(0);
		result.root = Some(inspector.node(&result.name, &[], result.ifd, true));
	}
	result
}

fn node_json(node: &Node, checked: bool) -> Value {
	let mut value = serde_json::Map::new();
	let mut add = |name: &str, item: Value| {
		value.insert(name.to_owned(), item);
	};
	if let Some(what) = &node.what {
		add("what", json!(what));
	}
	if let Some(description) = &node.description {
		add("shortDescription", json!(description));
	}
	if let Some(omitted) = &node.omitted {
		add("omitted", json!(omitted));
	}
	if !node.children.is_empty() {
		add(
			"children",
			node.children
				.iter()
				.map(|(name, child)| (name.clone(), node_json(child, checked)))
				.collect::<serde_json::Map<_, _>>()
				.into(),
		);
	}
	if let Some(derivation) = &node.derivation {
		add("attrPath", json!(derivation.attribute));
		if checked {
			add("drvPath", json!(derivation.path));
			add("system", json!(derivation.system));
		}
		add("isFlakeCheck", json!(node.is_check));
	}
	if checked && !node.checks.is_empty() {
		add(
			"evalChecks",
			node.checks
				.iter()
				.map(|(name, failure)| {
					(
						name.clone(),
						json!({"passed": failure.is_none(), "error": failure}),
					)
				})
				.collect::<serde_json::Map<_, _>>()
				.into(),
		);
	}
	if !node.problems.is_empty() {
		add("problems", json!(node.problems));
	}
	value.into()
}

fn report_json(report: &Report, reference: &str, system: &str, checked: bool) -> Value {
	json!({
		"flake": reference,
		"system": system,
		"declaresSchemas": report.declared,
		"error": report.error,
		"schemas": report.schemas.iter().map(|schema| (schema.name.clone(), json!({
			"doc": schema.doc,
			"present": schema.present,
			"usable": schema.usable,
			"problems": schema.problems,
			"inventory": schema.root.as_ref().map(|root| node_json(root, checked)),
		}))).collect::<serde_json::Map<_, _>>(),
		"withoutSchema": without_schema(report).map(|name| json!({
			"output": name,
			"conventional": CONVENTIONAL.contains(&name),
		})).collect::<Vec<_>>(),
	})
}

fn without_schema(report: &Report) -> impl Iterator<Item = &str> {
	let covered: BTreeSet<&str> = report.schemas.iter().map(|s| s.name.as_str()).collect();
	report
		.outputs
		.iter()
		.map(String::as_str)
		.filter(move |name| *name != "schemas" && !covered.contains(name))
}

/// Walk a node and those below it.
fn each<'a>(path: &mut Vec<String>, node: &'a Node, visit: &mut dyn FnMut(&[String], &'a Node)) {
	visit(path, node);
	for (name, child) in &node.children {
		path.push(name.clone());
		each(path, child, visit);
		path.pop();
	}
}

fn has_problems(report: &Report) -> bool {
	let mut found = report.error.is_some();
	for schema in &report.schemas {
		found |= !schema.problems.is_empty();
		if let Some(root) = &schema.root {
			each(&mut Vec::new(), root, &mut |_, node| {
				found |= !node.problems.is_empty();
			});
		}
	}
	found
}

pub(super) fn show(args: Arguments) -> Result<ExitCode, Failure> {
	let (report, system) = inspect(&args, false)?;
	let reference = seal::reference(args.parsed.operands.first().map_or(".", String::as_str));
	let reference = reference.text();
	if args.has("json") {
		print_json(
			&args.parsed,
			&report_json(&report, reference, &system, false),
		)?;
	} else {
		let mut out = format!("{reference}\n");
		if !report.declared {
			let _ = writeln!(
				out,
				"the flake declares no `schemas` output, so it does not say how its outputs are to be shown"
			);
		}
		if let Some(error) = &report.error {
			let _ = writeln!(out, "error: {error}");
		}
		let mut rows: Vec<(String, Option<&Node>, Vec<String>)> = Vec::new();
		for schema in &report.schemas {
			let title = if !schema.present {
				format!(
					"{}: has a schema, but the flake has no such output",
					schema.name
				)
			} else {
				schema.name.clone()
			};
			rows.push((title, schema.root.as_ref(), schema.problems.clone()));
		}
		for name in without_schema(&report) {
			rows.push((
				if CONVENTIONAL.contains(&name) {
					format!("{name}: no schema (see `noxi flake show`)")
				} else {
					format!("{name}: no schema, not inspected")
				},
				None,
				Vec::new(),
			));
		}
		rows.sort_by(|a, b| a.0.cmp(&b.0));
		let count = rows.len();
		for (index, (title, node, problems)) in rows.iter().enumerate() {
			show_row(&mut out, "", index + 1 == count, title, *node, problems);
		}
		trial::print(&out)?;
	}
	Ok(if has_problems(&report) {
		ExitCode::FAILURE
	} else {
		ExitCode::SUCCESS
	})
}

fn show_row(
	out: &mut String,
	indent: &str,
	last: bool,
	title: &str,
	node: Option<&Node>,
	problems: &[String],
) {
	let mut line = title.to_owned();
	if let Some(node) = node {
		match node.omitted.as_deref() {
			Some("system") => line.push_str(": omitted (use '--all-systems' to show)"),
			Some(_) => line.push_str(": omitted (use '--legacy' to show)"),
			None => {}
		}
		if let Some(what) = &node.what {
			line.push_str(": ");
			line.push_str(&what.replace('\n', " "));
		}
		if let Some(description) = &node.description {
			line.push_str(&format!(
				" - {:?}",
				description.lines().next().unwrap_or("")
			));
		}
	}
	let _ = writeln!(out, "{indent}{}{line}", if last { "└───" } else { "├───" });
	let below = format!("{indent}{}", if last { "    " } else { "│   " });
	let own = node
		.map(|node| node.problems.as_slice())
		.unwrap_or_default();
	for problem in problems.iter().chain(own) {
		let _ = writeln!(out, "{below}error: {}", problem.replace('\n', " "));
	}
	let children = node
		.map(|node| node.children.as_slice())
		.unwrap_or_default();
	for (index, (name, child)) in children.iter().enumerate() {
		show_row(
			out,
			&below,
			index + 1 == children.len(),
			&name.replace('\n', " "),
			Some(child),
			&[],
		);
	}
}

pub(super) fn check(args: Arguments) -> Result<ExitCode, Failure> {
	let (report, system) = inspect(&args, true)?;
	let reference = args.parsed.operands.first().map_or(".", String::as_str);
	// Builds have limits of their own.
	let noxi = Noxi::new(&args);
	let settings = BuildSettings::from_settings(&args.parsed.settings);
	let mut passed: Vec<String> = Vec::new();
	let mut failed: Vec<(String, String)> = Vec::new();
	let mut omitted = 0;
	let mut builds: Vec<(String, Option<String>)> = Vec::new();
	if let Some(error) = &report.error {
		failed.push(("schemas".into(), error.clone()));
	}
	for schema in &report.schemas {
		let name = flake_edit::attribute(&schema.name);
		for problem in &schema.problems {
			failed.push((format!("schemas.{name}"), problem.clone()));
		}
		let Some(root) = &schema.root else {
			continue;
		};
		each(&mut vec![schema.name.clone()], root, &mut |path, node| {
			let shown = flake_edit::attribute_path(path);
			omitted += usize::from(node.omitted.is_some());
			for problem in &node.problems {
				failed.push((shown.clone(), problem.clone()));
			}
			for (check, failure) in &node.checks {
				match failure {
					None => passed.push(format!("{shown}: `{check}` is true")),
					Some(failure) => {
						failed.push((shown.clone(), format!("check `{check}`: {failure}")));
					}
				}
			}
			if let Some(derivation) = &node.derivation
				&& derivation.path.is_some()
			{
				passed.push(format!("{shown}: the derivation evaluates"));
				if node.is_check {
					// Why it is not built.
					let other = |system: &str| {
						format!("it is for {system}, which this machine does not build")
					};
					let reason = match derivation.system.as_deref() {
						_ if args.has("no-build") => Some("--no-build".to_owned()),
						_ if !node.here => {
							Some(format!("the schema says that it is not for {system}"))
						}
						None => Some("its `system` is not known".into()),
						Some("builtin") => None,
						Some(system) if settings.can_build_platform(system) => None,
						Some(system) => Some(other(system)),
					};
					builds.push((flake_edit::attribute_path(&derivation.attribute), reason));
				}
			}
		});
	}
	let mut unbuilt: Vec<(String, String)> = Vec::new();
	for (attribute, reason) in builds {
		if let Some(reason) = reason {
			unbuilt.push((attribute, reason));
			continue;
		}
		let ran = noxi.run(
			&["build"],
			&[
				"--no-link",
				"--no-write-lock-file",
				&format!("{reference}#.{attribute}"),
			],
		)?;
		if ran.ok {
			passed.push(format!("{attribute}: built"));
		} else {
			failed.push((
				attribute,
				format!(
					"it does not build: {}",
					seal::Secrets::plain_lines(&ran.errors())
				),
			));
		}
	}
	let checked = !passed.is_empty() || !failed.is_empty();
	let absent: Vec<&str> = report
		.schemas
		.iter()
		.filter(|schema| !schema.present)
		.map(|schema| schema.name.as_str())
		.collect();
	if args.has("json") {
		let mut value = report_json(&report, seal::reference(reference).text(), &system, true);
		value["passed"] = json!(passed);
		value["failed"] = failed
			.iter()
			.map(|(at, error)| json!({"at": at, "error": error}))
			.collect();
		value["notBuilt"] = unbuilt
			.iter()
			.map(|(attribute, reason)| json!({"attribute": attribute, "reason": reason}))
			.collect();
		print_json(&args.parsed, &value)?;
	} else {
		let mut out = String::new();
		for line in &passed {
			let _ = writeln!(out, "ok      {line}");
		}
		for (at, error) in &failed {
			let _ = writeln!(out, "FAILED  {at}: {}", error.replace('\n', "\n        "));
		}
		for (attribute, reason) in &unbuilt {
			let _ = writeln!(out, "not built: {attribute}: {reason}");
		}
		if !report.declared {
			let _ = writeln!(
				out,
				"the flake declares no `schemas` output, so nothing was checked"
			);
		} else if !checked {
			let _ = writeln!(
				out,
				"the schemas have no checks for {system}, so nothing was checked"
			);
		} else {
			let _ = writeln!(
				out,
				"{} passed, {} failed",
				plural(passed.len(), "check", "checks"),
				failed.len()
			);
		}
		if omitted > 0 {
			let _ = writeln!(
				out,
				"{} left out for another system or as legacy (--all-systems, --legacy)",
				plural(omitted, "node was", "nodes were")
			);
		}
		if !absent.is_empty() {
			let _ = writeln!(
				out,
				"schemas for outputs the flake does not have: {}",
				absent.join(", ")
			);
		}
		let (conventional, unknown): (Vec<&str>, Vec<&str>) =
			without_schema(&report).partition(|name| CONVENTIONAL.contains(name));
		if !conventional.is_empty() {
			let _ = writeln!(
				out,
				"not checked, no schema: {} (see `noxi flake check`)",
				conventional.join(", ")
			);
		}
		if !unknown.is_empty() {
			let _ = writeln!(out, "not checked, no schema: {}", unknown.join(", "));
		}
		trial::print(&out)?;
	}
	Ok(if failed.is_empty() && checked {
		ExitCode::SUCCESS
	} else {
		ExitCode::FAILURE
	})
}
