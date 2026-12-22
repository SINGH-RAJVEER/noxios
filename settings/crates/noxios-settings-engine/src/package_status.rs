//! What a nixpkgs revision says about one package: whether it exists, whether
//! it would be refused, and who maintains it.
//!
//! Every fact comes from evaluating that revision. Nothing is inferred from a
//! package's age or its upstream, and a missing record is reported as missing.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::failure::replacement;
use crate::nix_cli::{self, nix_string, nix_strings, split_attr};
use crate::source::PackageSource;

/// A `meta.problems` entry nixpkgs records by hand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
	/// `removal`, `deprecated`, `broken`, or `maintainerless`.
	pub kind: String,
	pub message: String,
}

/// One output of a package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output {
	pub name: String,
	/// `None` when nixpkgs cannot evaluate it.
	pub path: Option<String>,
	/// Whether installing the package installs this output.
	pub installed: bool,
}

/// The evaluated facts about one attribute.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PackageStatus {
	pub attr: String,
	/// The attribute is in the package set.
	pub exists: bool,
	/// The attribute is there only as an alias nixpkgs keeps for old names.
	pub alias: bool,
	/// Reading the attribute is an error, as for removed packages.
	pub throws: bool,
	/// nixpkgs' own words, when it refuses the attribute or warns about it.
	pub message: Option<String>,
	/// Warnings printed while evaluating the package that do not name it,
	/// such as one from a dependency.
	pub other_warnings: Vec<String>,
	pub name: Option<String>,
	pub pname: Option<String>,
	pub version: Option<String>,
	pub description: Option<String>,
	pub homepage: Option<String>,
	pub main_program: Option<String>,
	/// The nixpkgs file and line that define the package.
	pub position: Option<String>,
	pub broken: bool,
	pub vulnerabilities: Vec<String>,
	pub unfree: bool,
	pub licenses: Vec<String>,
	/// Whether the package supports the source's platform.
	pub available: bool,
	pub maintainers: Vec<String>,
	pub teams: Vec<String>,
	pub problems: Vec<Problem>,
	pub outputs: Vec<Output>,
	/// Why the derivation does not evaluate even with every refusal off.
	pub evaluation_error: Option<String>,
}

impl PackageStatus {
	/// Installable without changing any nixpkgs setting.
	#[must_use]
	pub fn usable(&self) -> bool {
		self.can_evaluate()
			&& self.available
			&& !self.broken
			&& !self.unfree
			&& self.vulnerabilities.is_empty()
			&& !self
				.problems
				.iter()
				.any(|problem| problem.kind == "removal")
	}

	/// The attribute is a package with an output to build.
	#[must_use]
	pub fn can_evaluate(&self) -> bool {
		self.exists && !self.throws && self.evaluation_error.is_none() && !self.outputs.is_empty()
	}

	/// The attribute nixpkgs names as the replacement, in its message or in a
	/// recorded problem.
	#[must_use]
	pub fn named_replacement(&self) -> Option<String> {
		self.message
			.iter()
			.chain(self.problems.iter().map(|problem| &problem.message))
			.find_map(|message| replacement(message))
			.filter(|name| *name != self.attr)
	}

	/// One line per reason the package needs attention.
	#[must_use]
	pub fn concerns(&self) -> Vec<String> {
		let mut out = Vec::new();
		if !self.exists {
			out.push("missing: this nixpkgs has no such attribute".into());
			return out;
		}
		if self.throws {
			out.push(match &self.message {
				Some(message) => format!("removed: {message}"),
				None => "reading this attribute is an error".into(),
			});
			return out;
		}
		if self.alias {
			out.push("deprecated name: nixpkgs keeps this attribute only as an alias".into());
		}
		if let Some(message) = &self.message {
			out.push(format!("nixpkgs warns: {message}"));
		}
		if self.broken {
			out.push("broken: marked as not building".into());
		}
		if !self.vulnerabilities.is_empty() {
			out.push(format!("insecure: {}", self.vulnerabilities.join("; ")));
		}
		if self.unfree {
			out.push(if self.licenses.is_empty() || self.licenses == ["unfree"] {
				"unfree license".into()
			} else {
				format!("unfree: {}", self.licenses.join(", "))
			});
		}
		if !self.available {
			out.push("unsupported: not available for this platform".into());
		}
		for problem in &self.problems {
			// nixpkgs derives these two from the fields reported on their own.
			if !matches!(problem.kind.as_str(), "maintainerless" | "broken") {
				out.push(format!("{}: {}", problem.kind, problem.message));
			}
		}
		if self.maintainers.is_empty() && self.teams.is_empty() && self.can_evaluate() {
			out.push("no declared maintainer or team in nixpkgs".into());
		}
		if let Some(error) = &self.evaluation_error {
			out.push(format!("does not evaluate: {error}"));
		}
		out
	}
}

/// Reads one attribute's status at `source`.
///
/// # Errors
///
/// Fails when the package set itself cannot be evaluated. A removed or refused
/// package is a result, not an error.
pub async fn package_status(source: &PackageSource, attr: &str) -> Result<PackageStatus> {
	let output = nix_cli::eval_output(&status_expr(source, attr)).await?;
	if !output.success {
		anyhow::bail!(
			"reading {attr} from {source} failed: {}",
			nix_cli::error_line(&output.stderr)
		);
	}
	let mut status: PackageStatus =
		serde_json::from_slice(&output.stdout).context("reading the package status")?;
	attr.clone_into(&mut status.attr);
	if status.throws {
		// `tryEval` hides the message, so the attribute is read once more.
		let expr = format!(
			"let pkgs = {}; in builtins.seq ({}) null",
			source.permissive_expr(),
			select_expr("pkgs", attr)
		);
		let output = nix_cli::eval_output(&expr).await?;
		if !output.success {
			status.message = Some(nix_cli::error_line(&output.stderr));
		}
	} else {
		let (own, others) = warnings(&output.stderr, attr, status.pname.as_deref());
		status.message = own;
		status.other_warnings = others;
		if status.exists && status.outputs.iter().any(|output| output.path.is_none()) {
			let expr = format!(
				"let pkgs = {}; in ({}).drvPath",
				source.permissive_expr(),
				select_expr("pkgs", attr)
			);
			let output = nix_cli::eval_output(&expr).await?;
			if !output.success {
				status.evaluation_error = Some(nix_cli::error_line(&output.stderr));
			}
		}
	}
	Ok(status)
}

/// The names under `scope` that have `attrs`, for checking several at once.
pub async fn existing(source: &PackageSource, attrs: &[String]) -> Result<Vec<String>> {
	if attrs.is_empty() {
		return Ok(Vec::new());
	}
	let paths: Vec<String> = attrs
		.iter()
		.map(|attr| nix_strings(split_attr(attr)))
		.collect();
	let expr = format!(
		r#"let
	pkgs = {pkgs};
	has = set: path: if path == [ ] then true else
		builtins.isAttrs set && set ? ${{builtins.head path}} && has set.${{builtins.head path}} (builtins.tail path);
	try = value: let result = builtins.tryEval value; in result.success && result.value;
in map (path: try (has pkgs path)) [ {paths} ]"#,
		pkgs = source.permissive_expr(),
		paths = paths.join(" "),
	);
	let found: Vec<bool> = serde_json::from_value(nix_cli::eval_json(&expr).await?)
		.context("reading which packages exist")?;
	Ok(attrs
		.iter()
		.zip(found)
		.filter(|(_, found)| *found)
		.map(|(attr, _)| attr.clone())
		.collect())
}

/// `set."a"."b"` for the attribute path `a.b`.
#[must_use]
pub fn select_expr(set: &str, attr: &str) -> String {
	split_attr(attr).iter().fold(set.to_owned(), |path, name| {
		format!("{path}.{}", nix_string(name))
	})
}

/// The first warning nix printed that names the package, and the others.
///
/// A dependency can warn while the package is evaluated, so a warning
/// belongs to the package only when it names the attribute or the `pname`.
fn warnings(stderr: &str, attr: &str, pname: Option<&str>) -> (Option<String>, Vec<String>) {
	let last = attr.rsplit('.').next().unwrap_or(attr);
	let names: Vec<&str> = [Some(attr), Some(last), pname]
		.into_iter()
		.flatten()
		.collect();
	let mut own = None;
	let mut others = Vec::new();
	for line in stderr
		.lines()
		.filter_map(|line| line.trim().strip_prefix("evaluation warning:"))
		.map(str::trim)
	{
		if own.is_none() && names.iter().any(|name| names_word(line, name)) {
			own = Some(line.to_owned());
		} else if !others.iter().any(|other| other == line) {
			others.push(line.to_owned());
		}
	}
	(own, others)
}

/// Whether `text` has `word` with no name character on either side.
fn names_word(text: &str, word: &str) -> bool {
	let part_of_name = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.');
	!word.is_empty()
		&& text.match_indices(word).any(|(at, _)| {
			let before = text[..at].chars().next_back();
			let after = text[at + word.len()..].chars().next();
			// A name may end a sentence.
			let after = after.filter(|c| {
				!(*c == '.'
					&& text[at + word.len() + 1..]
						.chars()
						.next()
						.is_none_or(char::is_whitespace))
			});
			!before.is_some_and(part_of_name) && !after.is_some_and(part_of_name)
		})
}

/// Only builtins, so a package set that is not nixpkgs can be read too.
fn status_expr(source: &PackageSource, attr: &str) -> String {
	format!(
		r#"let
	args = {{ system = {system}; overlays = [ ]; }};
	tree = import {tree};
	pkgs = {permissive};
	canonical = tree (args // {{ config = {{ allowAliases = false; }}; }});
	path = {path};
	has = set: rest: if rest == [ ] then true else
		builtins.isAttrs set && set ? ${{builtins.head rest}} && has set.${{builtins.head rest}} (builtins.tail rest);
	get = set: rest: if rest == [ ] then set else get set.${{builtins.head rest}} (builtins.tail rest);
	try = fallback: value: let result = builtins.tryEval (builtins.deepSeq value value); in if result.success then result.value else fallback;
	exists = try false (has pkgs path);
	read = builtins.tryEval (get pkgs path);
	package = if exists && read.success && builtins.isAttrs read.value then read.value else {{ }};
	meta = let result = builtins.tryEval (package.meta or {{ }}); in if result.success && builtins.isAttrs result.value then result.value else {{ }};
	text = value: if builtins.isString value then value else null;
	list = value: if builtins.isList value then value else if value == null then [ ] else [ value ];
	person = value: if builtins.isAttrs value then value.name or value.github or value.shortName or "unnamed" else toString value;
	license = value: if builtins.isAttrs value then value.shortName or value.spdxId or value.fullName or "unnamed" else toString value;
	platforms = try null (meta.platforms or null);
	declared = platforms == null || builtins.all builtins.isString platforms;
	excluded = builtins.elem {system} (builtins.filter builtins.isString (try [ ] (meta.badPlatforms or [ ])));
	available = try true (
		if pkgs ? lib && pkgs.lib ? meta && pkgs.lib.meta ? availableOn && pkgs ? stdenv
		then pkgs.lib.meta.availableOn pkgs.stdenv.hostPlatform package
		else !excluded && (platforms == null || !declared || builtins.elem {system} platforms));
	problems = try {{ }} (meta.problems or {{ }});
	installed = try [ ] (meta.outputsToInstall or [ (package.outputName or "out") ]);
in {{
	inherit exists available;
	throws = exists && !read.success;
	alias = exists && read.success && !(try true (has canonical path));
	name = try null (text (package.name or null));
	pname = try null (text (package.pname or null));
	version = try null (text (package.version or null));
	description = try null (text (meta.description or null));
	homepage = try null (text (let page = meta.homepage or null; in if builtins.isList page then builtins.head page else page));
	mainProgram = try null (text (meta.mainProgram or null));
	position = try null (text (meta.position or null));
	broken = try false (meta.broken or false) == true;
	vulnerabilities = map toString (try [ ] (meta.knownVulnerabilities or [ ]));
	unfree = try false (meta.unfree or (builtins.any (value: builtins.isAttrs value && !(value.free or true)) (list (meta.license or null)))) == true;
	licenses = try [ ] (map license (list (meta.license or null)));
	maintainers = try [ ] (map person (meta.maintainers or [ ]));
	teams = try [ ] (map person (meta.teams or [ ]));
	problems = map (kind: {{ kind = problems.${{kind}}.kind or kind; message = toString (problems.${{kind}}.message or ""); }}) (builtins.attrNames problems);
	outputs = map (name: {{
		inherit name;
		path = try null (let output = package.${{name}} or package; in builtins.seq output.drvPath (builtins.unsafeDiscardStringContext output.outPath));
		installed = builtins.elem name installed;
	}}) (try [ ] (if (package.type or null) == "derivation" then package.outputs or [ "out" ] else [ ]));
}}"#,
		system = nix_string(&source.system),
		tree = source.tree_expr(),
		permissive = source.permissive_expr(),
		path = nix_strings(split_attr(attr)),
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn package() -> PackageStatus {
		PackageStatus {
			attr: "tool".into(),
			exists: true,
			available: true,
			maintainers: vec!["someone".into()],
			outputs: vec![Output {
				name: "out".into(),
				path: Some("/nix/store/x-tool".into()),
				installed: true,
			}],
			..PackageStatus::default()
		}
	}

	#[test]
	fn a_clean_package_has_no_concerns() {
		assert!(package().usable());
		assert!(package().concerns().is_empty());
	}

	#[test]
	fn an_empty_maintainer_record_is_stated_as_nixpkgs_states_it() {
		let status = PackageStatus {
			maintainers: Vec::new(),
			..package()
		};
		assert!(status.usable(), "it still installs");
		assert_eq!(
			status.concerns(),
			["no declared maintainer or team in nixpkgs"]
		);
	}

	#[test]
	fn removal_reasons_name_their_replacement() {
		let status = PackageStatus {
			throws: true,
			message: Some("'tool' has been renamed to/replaced by 'better-tool'".into()),
			..package()
		};
		assert!(!status.usable());
		assert_eq!(status.named_replacement().as_deref(), Some("better-tool"));
	}

	#[test]
	fn warnings_belong_to_the_package_only_when_they_name_it() {
		assert_eq!(
			warnings(
				"evaluation warning: 'tool' was renamed to 'x'\nother",
				"tool",
				None
			),
			(Some("'tool' was renamed to 'x'".into()), Vec::new())
		);
		// A lone warning from a dependency is not the package's.
		assert_eq!(
			warnings(
				"evaluation warning: 'oldviewer' has been renamed to 'viewer'",
				"consumer",
				Some("consumer")
			),
			(
				None,
				vec!["'oldviewer' has been renamed to 'viewer'".into()]
			)
		);
		// Part of a longer name is not the name, but the end of a sentence is.
		assert_eq!(
			warnings("evaluation warning: toolkit is old", "tool", None).0,
			None
		);
		assert!(
			warnings(
				"evaluation warning: use python3Packages.tool.",
				"python3Packages.tool",
				None
			)
			.0
			.is_some()
		);
		assert!(
			warnings("evaluation warning: the-tool is old", "x", Some("the-tool"))
				.0
				.is_some()
		);
	}

	#[test]
	fn attribute_paths_are_quoted() {
		assert_eq!(
			select_expr("pkgs", "python3Packages.rich"),
			r#"pkgs."python3Packages"."rich""#
		);
	}
}
