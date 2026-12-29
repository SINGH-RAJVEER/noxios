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
	/// nixpkgs' own words, when it refuses the attribute.
	pub message: Option<String>,
	/// Warnings from reading the attribute itself.
	pub warnings: Vec<String>,
	/// Warnings that only building the package's inputs prints. They can be
	/// about a dependency or about the package.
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

	/// The attribute nixpkgs names as the replacement, in its message, a
	/// warning, or a recorded problem.
	#[must_use]
	pub fn named_replacement(&self) -> Option<String> {
		let last = self.attr.rsplit('.').next().unwrap_or(&self.attr);
		self.message
			.iter()
			.chain(&self.warnings)
			.chain(self.problems.iter().map(|problem| &problem.message))
			// `'other' has been renamed to 'x'` replaces the other one.
			.filter(|message| {
				quoted_subject(message).is_none_or(|subject| {
					subject == self.attr
						|| subject == last
						|| self.pname.as_deref() == Some(subject)
				})
			})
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
				Some(message) if says_removed(message) => format!("removed: {message}"),
				Some(message) => format!("refused by nixpkgs: {message}"),
				None => "reading this attribute is an error".into(),
			});
			return out;
		}
		if self.alias {
			out.push("deprecated name: nixpkgs keeps this attribute only as an alias".into());
		}
		out.extend(
			self.warnings
				.iter()
				.map(|warning| format!("nixpkgs warns: {warning}")),
		);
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
		status.other_warnings = printed_warnings(&output.stderr);
		if !status.other_warnings.is_empty() {
			let own = nix_cli::eval_output(&own_warnings_expr(source, attr)).await?;
			if let Some((_, after)) = own.stderr.split_once(OWN_WARNINGS) {
				status.warnings = printed_warnings(after);
				let own = &status.warnings;
				status
					.other_warnings
					.retain(|warning| !own.contains(warning));
			}
		}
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

/// Whether nixpkgs says that the attribute is gone, not that something about
/// this machine or configuration rules it out.
fn says_removed(message: &str) -> bool {
	let message = message.to_ascii_lowercase();
	[
		"removed",
		"renamed",
		"replaced",
		"dropped",
		"deprecated",
		"moved to",
		"merged into",
		"end of life",
		"end-of-life",
		"no longer maintained",
		"no longer available",
		"no longer packaged",
		"no longer provided",
		"unmaintained",
		"superseded",
		"in favor of",
		"in favour of",
	]
	.iter()
	.any(|word| message.contains(word))
}

/// The quoted name a message starts with.
fn quoted_subject(message: &str) -> Option<&str> {
	let quote = message.chars().next().filter(|c| "'`\"".contains(*c))?;
	message[1..].split_once(quote).map(|(name, _)| name)
}

/// Every warning nix printed, once, with its continuation lines.
fn printed_warnings(stderr: &str) -> Vec<String> {
	const START: &str = "evaluation warning: ";
	let mut found: Vec<String> = Vec::new();
	let mut open = false;
	for line in stderr.lines() {
		if let Some(first) = line.strip_prefix(START) {
			found.push(first.trim().to_owned());
			open = true;
		} else if open && line.starts_with(&" ".repeat(START.len() - 1)) {
			if let Some(last) = found.last_mut() {
				last.push('\n');
				last.push_str(line.trim());
			}
		} else if !line.is_empty() {
			open = false;
		}
	}
	let mut seen = std::collections::BTreeSet::new();
	found.retain(|warning| seen.insert(warning.clone()));
	found
}

/// Traced before the attribute itself is read.
const OWN_WARNINGS: &str = "noxi-settings: reading the attribute itself";

/// Reads `attr` without its inputs: the attribute, and the platform, which
/// `lib.warnOnInstantiate` guards like every other field. The version would
/// not do: a package can take that from a dependency, whose warning it then
/// prints. The set that holds the attribute is read first, so its warnings
/// come before the marker.
fn own_warnings_expr(source: &PackageSource, attr: &str) -> String {
	let mut path = split_attr(attr);
	let last = path.pop().unwrap_or_default();
	let parent = path.iter().fold("pkgs".to_owned(), |set, name| {
		format!("{set}.{}", nix_string(name))
	});
	format!(
		"let pkgs = {pkgs}; parent = {parent}; read = value: (builtins.tryEval value).success; package = parent.{last}; in builtins.seq parent (builtins.trace {marker} (builtins.seq (read package) (builtins.isAttrs package && read (package.system or null))))",
		pkgs = source.permissive_expr(),
		last = nix_string(&last),
		marker = nix_string(OWN_WARNINGS),
	)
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
	fn a_replacement_belongs_to_the_package_the_message_is_about() {
		let warned = |warning: &str| PackageStatus {
			warnings: vec![warning.into()],
			..package()
		};
		assert_eq!(
			warned("'oldtool' has been renamed to 'other'").named_replacement(),
			None
		);
		let status = warned("tool is deprecated:\nuse 'other' instead");
		assert_eq!(status.named_replacement().as_deref(), Some("other"));
		assert!(status.usable());
		assert_eq!(
			PackageStatus {
				throws: true,
				message: Some("tool needs a newer kernel".into()),
				..package()
			}
			.concerns(),
			["refused by nixpkgs: tool needs a newer kernel"]
		);
	}

	#[test]
	fn printed_warnings_keep_their_later_lines() {
		assert_eq!(
			printed_warnings(
				"evaluation warning: tool is old:\n                      use x instead\n\n                    soon\ntrace: y\n                    z\nevaluation warning: b\nevaluation warning: b"
			),
			["tool is old:\nuse x instead\nsoon", "b"]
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
