//! Detects packages declared in the user's main nix config (outside the
//! noxios-settings-managed file) so they can be surfaced in the TUI and optionally
//! migrated into noxios-settings's manifest.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use rnix::{SyntaxKind as Kind, SyntaxNode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanTarget {
	HomeManager,
	Nixos,
}

/// A package found declared inline in the user's main nix config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalPackage {
	/// Display/manifest name (after stripping any `pkgs.` prefix).
	pub name: String,
	/// Source attribute path the package was found in (e.g.
	/// `environment.systemPackages`, `fonts.packages`).
	pub source_attr: String,
	/// 0-indexed line in the source file.
	pub line: usize,
	/// True if this entry is on a dedicated line and can be cleanly removed
	/// from the source as part of a migration. Same-line list entries
	/// (`[ pkgs.foo pkgs.bar ]`) are tagged false.
	pub migratable: bool,
	/// Which target's scope this package belongs to (set by `scan`).
	pub scope: ScanTarget,
}

/// Reads `path` and returns package declarations found inside attribute lists
/// like `home.packages`, `environment.systemPackages`, `fonts.packages`,
/// `xdg.portal.extraPortals`, etc.
pub fn scan(path: &Path, target: ScanTarget) -> Result<Vec<ExternalPackage>> {
	if !path.exists() {
		return Ok(Vec::new());
	}
	let raw = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
	Ok(parse(&raw, target))
}

/// A flake package declared by hand in the user's main nix config, such as
/// `inputs.zen-browser.packages.${pkgs.stdenv.hostPlatform.system}.default`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalFlakePackage {
	/// The root flake input, as written (quoted when it is not an identifier).
	pub input: String,
	/// The package attribute under `packages.<system>`.
	pub package: String,
	/// Source attribute path of the list it sits in (e.g. `home.packages`).
	pub source_attr: String,
	/// 0-indexed line in the source file.
	pub line: usize,
	/// True when the entry has a line of its own and can be removed cleanly.
	pub removable: bool,
	/// True when moving this entry to the generated package list preserves
	/// its option and system selector.
	pub migratable: bool,
	pub scope: ScanTarget,
}

/// Reads `path` and returns the flake packages declared in its package lists.
pub fn scan_flake_packages(path: &Path, target: ScanTarget) -> Result<Vec<ExternalFlakePackage>> {
	if !path.exists() {
		return Ok(Vec::new());
	}
	let raw = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
	Ok(parse_flake_packages(&raw, target))
}

pub(crate) fn parse(raw: &str, target: ScanTarget) -> Vec<ExternalPackage> {
	list_entries(raw, target)
		.into_iter()
		.filter_map(|entry| {
			Some(ExternalPackage {
				name: clean_token(&entry.token, entry.with_pkgs)?,
				source_attr: entry.source_attr,
				line: entry.line,
				migratable: entry.own_line,
				scope: target,
			})
		})
		.collect()
}

pub(crate) fn parse_flake_packages(raw: &str, target: ScanTarget) -> Vec<ExternalFlakePackage> {
	list_entries(raw, target)
		.into_iter()
		.filter_map(|entry| {
			let (input, package) = flake_package_token(&entry.token)?;
			let package_list = matches!(
				(target, entry.source_attr.as_str()),
				(ScanTarget::HomeManager, "home.packages")
					| (ScanTarget::Nixos, "environment.systemPackages")
			);
			let system_output = entry
				.token
				.contains(".packages.${pkgs.stdenv.hostPlatform.system}.")
				|| entry.token.contains(".packages.${pkgs.system}.");
			let migratable = entry.own_line && package_list && system_output;
			Some(ExternalFlakePackage {
				input,
				package,
				source_attr: entry.source_attr,
				line: entry.line,
				removable: entry.own_line,
				migratable,
				scope: target,
			})
		})
		.collect()
}

/// One whitespace-free item of a package list, before deciding what kind of
/// package it names.
struct ListEntry {
	token: String,
	source_attr: String,
	line: usize,
	/// Whether the token has a line to itself.
	own_line: bool,
	with_pkgs: bool,
}

fn list_entries(raw: &str, target: ScanTarget) -> Vec<ListEntry> {
	let mut out = Vec::new();
	// Where the last list ended: what is bound inside of it is not one.
	let mut end = 0;
	for binding in rnix::Root::parse(raw).syntax().descendants() {
		if binding.kind() != Kind::NODE_ATTRPATH_VALUE
			|| usize::from(binding.text_range().start()) < end
		{
			continue;
		}
		let mut parts = binding.children();
		let (Some(path), Some(value)) = (parts.next(), parts.next()) else {
			continue;
		};
		let Some(source_attr) = extract_trailing_attr_path(&path.to_string()) else {
			continue;
		};
		for (list, with_pkgs) in package_lists(raw, &path, &value) {
			// `with pkgs;` is a strong signal that this is a package list, even
			// when the key doesn't match the suffix heuristic (e.g. a
			// `let myPkgs = with pkgs; [ ... ]` binding).
			if !matches_target(&source_attr, target)
				&& !(with_pkgs && in_scope(&source_attr, target))
			{
				continue;
			}
			end = end.max(list.text_range().end().into());
			out.extend(
				crate::inline::list_items(raw, &list)
					.into_iter()
					.map(|item| ListEntry {
						token: item.token,
						source_attr: source_attr.clone(),
						line: item.line,
						own_line: item.own_line,
						with_pkgs,
					}),
			);
		}
	}
	out
}

/// Whether `node`, an operation, is `++`.
pub(crate) fn concatenates(node: &SyntaxNode) -> bool {
	node.children_with_tokens()
		.any(|part| part.kind() == Kind::TOKEN_CONCAT)
}

/// The lists that `value` puts together, and whether `with pkgs;` is around
/// each. Without any, the first list in it counts if it opens on the line of
/// its `path`.
fn package_lists(raw: &str, path: &SyntaxNode, value: &SyntaxNode) -> Vec<(SyntaxNode, bool)> {
	let mut lists = Vec::new();
	collect_lists(value, &mut lists);
	if lists.is_empty() {
		lists.extend(
			value
				.descendants()
				.find(|node| node.kind() == Kind::NODE_LIST)
				.filter(|list| {
					let between =
						usize::from(path.text_range().end())..list.text_range().start().into();
					!raw[between].contains('\n')
				}),
		);
	}
	lists
		.into_iter()
		.filter_map(|list| {
			let around: Vec<SyntaxNode> = list
				.ancestors()
				.skip(1)
				.take_while(|above| above.kind() != Kind::NODE_ATTRPATH_VALUE)
				.collect();
			let with_pkgs = around.iter().any(|above| {
				above.kind() == Kind::NODE_WITH
					&& above
						.children()
						.next()
						.is_some_and(|namespace| namespace.to_string() == "pkgs")
			});
			around
				.iter()
				.all(|above| above.kind() != Kind::NODE_ATTR_SET)
				.then_some((list, with_pkgs))
		})
		.collect()
}

/// Adds every list whose items `value` has, also if only under a condition.
fn collect_lists(value: &SyntaxNode, lists: &mut Vec<SyntaxNode>) {
	match value.kind() {
		Kind::NODE_LIST => lists.push(value.clone()),
		Kind::NODE_WITH | Kind::NODE_PAREN | Kind::NODE_LET_IN => {
			if let Some(body) = value.children().last() {
				collect_lists(&body, lists);
			}
		}
		Kind::NODE_BIN_OP if concatenates(value) => {
			for side in value.children() {
				collect_lists(&side, lists);
			}
		}
		Kind::NODE_IF_ELSE => {
			for branch in value.children().skip(1) {
				collect_lists(&branch, lists);
			}
		}
		Kind::NODE_APPLY => {
			let mut function = value.clone();
			while function.kind() == Kind::NODE_APPLY {
				let Some(inner) = function.children().next() else {
					return;
				};
				function = inner;
			}
			let function = function.to_string();
			let name = function.rsplit('.').next().unwrap_or_default();
			let Some(argument) = value.children().last() else {
				return;
			};
			match name {
				"optionals" | "mkIf" | "mkForce" | "mkDefault" | "mkBefore" | "mkAfter"
				| "mkOverride" | "mkOrder" => collect_lists(&argument, lists),
				"mkMerge" | "concatLists" | "flatten" if argument.kind() == Kind::NODE_LIST => {
					for part in argument.children() {
						collect_lists(&part, lists);
					}
				}
				_ => {}
			}
		}
		_ => {}
	}
}

/// Splits `inputs.<input>.packages.<system>.<attr>` into the input as written
/// and the unquoted package attribute. The system segment may be an
/// interpolation, quoted or not, or a literal system name.
pub(crate) fn flake_package_token(token: &str) -> Option<(String, String)> {
	let rest = token.strip_prefix("inputs.")?;
	let (input, rest) = take_attr(rest)?;
	let rest = rest.strip_prefix(".packages.")?;
	let rest = if let Some(inner) = rest.strip_prefix("\"${") {
		&inner[inner.find("}\"")? + 2..]
	} else if let Some(inner) = rest.strip_prefix("${") {
		&inner[inner.find('}')? + 1..]
	} else {
		take_attr(rest)?.1
	};
	let (package, rest) = take_attr(rest.strip_prefix('.')?)?;
	if !rest.is_empty() {
		return None;
	}
	Some((input.to_string(), crate::manifest::unquote(package)))
}

/// Takes one attribute name, quoted or not, off the front of `s`.
fn take_attr(s: &str) -> Option<(&str, &str)> {
	let end = if let Some(quoted) = s.strip_prefix('"') {
		quoted.find('"')? + 2
	} else {
		s.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '\'')))
			.unwrap_or(s.len())
	};
	(end > 0).then(|| s.split_at(end))
}

/// The plain names at the end of an attribute path. `None` if there are none.
fn extract_trailing_attr_path(s: &str) -> Option<String> {
	let chars: Vec<char> = s.trim_end().chars().collect();
	let end = chars.len();
	let mut start = end;
	while start > 0 {
		let c = chars[start - 1];
		if c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '\'' || c == '.' {
			start -= 1;
		} else {
			break;
		}
	}
	let raw: String = chars[start..end].iter().collect();
	let cleaned = raw.trim_matches('.');
	if cleaned.is_empty() {
		return None;
	}
	for seg in cleaned.split('.') {
		if !is_nix_ident(seg) {
			return None;
		}
	}
	Some(cleaned.to_string())
}

/// Returns true if the last `.`-separated segment of `lhs` ends in a
/// package-list-ish suffix and the path is in scope for `target`.
fn matches_target(lhs: &str, target: ScanTarget) -> bool {
	let last = lhs.rsplit('.').next().unwrap_or("");
	let pkg_like = last.ends_with("ackages") || last.ends_with("ortals") || last.ends_with("hemes");
	if !pkg_like {
		return false;
	}
	// Reject negative lists (`excludePackages`, `disabledPackages`, etc.) —
	// those are packages the user is removing, not declaring.
	let last_lower = last.to_ascii_lowercase();
	if last_lower.contains("exclude") || last_lower.contains("disable") {
		return false;
	}
	in_scope(lhs, target)
}

/// Home Manager has the `home.*` keys, NixOS all others.
fn in_scope(lhs: &str, target: ScanTarget) -> bool {
	match target {
		ScanTarget::HomeManager => lhs.starts_with("home.") || lhs == "packages",
		ScanTarget::Nixos => !lhs.starts_with("home."),
	}
}

/// Validates and normalises one package token. Returns the manifest-style
/// name (with the `pkgs.` prefix stripped) on success.
pub(crate) fn clean_token(token: &str, with_pkgs: bool) -> Option<String> {
	if token.is_empty() {
		return None;
	}
	// Reject anything with syntactic noise — these are complex expressions,
	// function applications, attribute selections through interpolation,
	// string literals, etc.
	if token.chars().any(|c| {
		matches!(
			c,
			'(' | ')' | '{' | '}' | '[' | ']' | '\'' | '=' | '$' | '\\'
		)
	}) {
		return None;
	}
	let (candidate, had_prefix) = if let Some(rest) = token.strip_prefix("pkgs.") {
		(rest, true)
	} else {
		(token, false)
	};
	if candidate.is_empty() {
		return None;
	}
	// Without an explicit `pkgs.` prefix, we can only trust the entry if it
	// came from a `with pkgs;` block. Otherwise we'd misinterpret things like
	// a bare `inputs.foo` as a package.
	if !had_prefix && !with_pkgs {
		return None;
	}
	// On its own that is a string, not a package.
	if !had_prefix && candidate.starts_with('"') {
		return None;
	}
	// Reject things that are clearly not in pkgs.
	if candidate.starts_with("inputs.") || candidate.starts_with("self.") {
		return None;
	}
	crate::nix_cli::attr_from_code(candidate)
}

pub(crate) fn is_nix_ident(s: &str) -> bool {
	let mut chars = s.chars();
	let Some(first) = chars.next() else {
		return false;
	};
	if !(first.is_ascii_alphabetic() || first == '_') {
		return false;
	}
	chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '\'')
}

/// Rewrites `path` removing every line that the scanner currently associates
/// with one of the package names in `names`. Lines outside package blocks and
/// non-matching package lines are preserved verbatim.
///
/// Only entries flagged `migratable` are eligible — same-line inline entries
/// stay where they are.
///
/// Returns the names that were actually removed.
pub fn remove_from_source(
	path: &Path,
	target: ScanTarget,
	names: &[String],
) -> Result<Vec<String>> {
	if names.is_empty() || !path.exists() {
		return Ok(Vec::new());
	}
	let raw = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
	let (out, removed) = without_packages(&raw, target, names);
	if !removed.is_empty() {
		noxios_settings_config::files::write(path, Some(raw.as_bytes()), out)?;
	}
	Ok(removed)
}

/// `raw` as [`remove_from_source`] leaves it, and the names it removes.
pub(crate) fn without_packages(
	raw: &str,
	target: ScanTarget,
	names: &[String],
) -> (String, Vec<String>) {
	let wanted: HashSet<&str> = names.iter().map(String::as_str).collect();
	let mut remove_lines: HashSet<usize> = HashSet::new();
	let mut removed: Vec<String> = Vec::new();
	for ep in parse(raw, target) {
		if ep.migratable && wanted.contains(ep.name.as_str()) {
			remove_lines.insert(ep.line);
			removed.push(ep.name);
		}
	}
	let trailing_newline = raw.ends_with('\n');
	let mut out = String::with_capacity(raw.len());
	for (idx, line) in raw.lines().enumerate() {
		if remove_lines.contains(&idx) {
			continue;
		}
		out.push_str(line);
		out.push('\n');
	}
	if !trailing_newline && out.ends_with('\n') {
		out.pop();
	}
	(out, removed)
}

/// Removes the dedicated lines that declare `input`'s `package` in `path`'s
/// package lists, and reports whether any were removed. Entries that share a
/// line with others are left alone.
pub fn remove_flake_package_from_source(
	path: &Path,
	target: ScanTarget,
	input: &str,
	package: &str,
) -> Result<bool> {
	if !path.exists() {
		return Ok(false);
	}
	let raw = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
	let remove_lines: HashSet<usize> = parse_flake_packages(&raw, target)
		.into_iter()
		.filter(|entry| entry.removable && entry.input == input && entry.package == package)
		.map(|entry| entry.line)
		.collect();
	if remove_lines.is_empty() {
		return Ok(false);
	}

	let trailing_newline = raw.ends_with('\n');
	let mut out = String::with_capacity(raw.len());
	for (idx, line) in raw.lines().enumerate() {
		if !remove_lines.contains(&idx) {
			out.push_str(line);
			out.push('\n');
		}
	}
	if !trailing_newline && out.ends_with('\n') {
		out.pop();
	}
	noxios_settings_config::files::write(path, Some(raw.as_bytes()), out)?;
	Ok(true)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn names(pkgs: &[ExternalPackage]) -> Vec<&str> {
		pkgs.iter().map(|p| p.name.as_str()).collect()
	}

	#[test]
	fn flake_migration_requires_the_same_package_option_and_system_selector() {
		let src = r#"{ inputs, pkgs, ... }: {
	home.packages = [
		inputs.demo.packages.${pkgs.stdenv.hostPlatform.system}.default
		inputs.demo.packages.x86_64-linux.fixed
	];
	home.extraPackages = [
		inputs.demo.packages.${pkgs.system}.font
	];
}"#;
		let found = parse_flake_packages(src, ScanTarget::HomeManager);
		assert_eq!(found.len(), 3);
		assert!(found[0].migratable);
		assert!(!found[1].migratable);
		assert!(!found[2].migratable);
	}

	#[test]
	fn parses_with_pkgs_multiline() {
		let src = r#"
{ pkgs, ... }:
{
  home.packages = with pkgs; [
    ripgrep
    fd
    jq
  ];
}
"#;
		let pkgs = parse(src, ScanTarget::HomeManager);
		assert_eq!(names(&pkgs), vec!["ripgrep", "fd", "jq"]);
		assert!(pkgs.iter().all(|p| p.migratable));
	}

	#[test]
	fn parses_pkgs_prefix() {
		let src = r#"
{
  environment.systemPackages = [
    pkgs.htop
    pkgs.curl
  ];
}
"#;
		let pkgs = parse(src, ScanTarget::Nixos);
		assert_eq!(names(&pkgs), vec!["htop", "curl"]);
	}

	#[test]
	fn skips_complex_expressions() {
		let src = r#"
{
  home.packages = with pkgs; [
    ripgrep
    (python3.withPackages (ps: [ ps.requests ]))
    fd
  ];
}
"#;
		let pkgs = parse(src, ScanTarget::HomeManager);
		assert_eq!(names(&pkgs), vec!["ripgrep", "fd"]);
	}

	#[test]
	fn allows_dotted_package_paths() {
		let src = r#"
{
  fonts.packages = with pkgs; [
    nerd-fonts._3270
  ];
  hardware.graphics.extraPackages = [
    pkgs.rocmPackages.clr.icd
  ];
}
"#;
		let pkgs = parse(src, ScanTarget::Nixos);
		let names: Vec<&str> = pkgs.iter().map(|p| p.name.as_str()).collect();
		assert!(names.contains(&"nerd-fonts._3270"), "got {:?}", names);
		assert!(names.contains(&"rocmPackages.clr.icd"), "got {:?}", names);
	}

	#[test]
	fn recognises_portals_attribute() {
		let src = r#"
{
  xdg.portal.extraPortals = [
    pkgs.xdg-desktop-portal-gtk
    pkgs.xdg-desktop-portal-gnome
  ];
}
"#;
		let pkgs = parse(src, ScanTarget::Nixos);
		assert_eq!(
			names(&pkgs),
			vec!["xdg-desktop-portal-gtk", "xdg-desktop-portal-gnome"]
		);
	}

	#[test]
	fn handles_inline_list() {
		let src = "{ hardware.graphics.extraPackages = [ pkgs.rocmPackages.clr.icd ]; }\n";
		let pkgs = parse(src, ScanTarget::Nixos);
		assert_eq!(names(&pkgs), vec!["rocmPackages.clr.icd"]);
		assert!(
			!pkgs[0].migratable,
			"inline list entries should not be migratable"
		);
	}

	#[test]
	fn ignores_inline_comments() {
		let src = r#"
{
  home.packages = with pkgs; [
    ripgrep  # fast grep
    # fd is great too
    fd
  ];
}
"#;
		let pkgs = parse(src, ScanTarget::HomeManager);
		assert_eq!(names(&pkgs), vec!["ripgrep", "fd"]);
	}

	#[test]
	fn parses_nested_environment_block() {
		let src = r#"
{ config, pkgs, ... }:
{
  environment = {
    sessionVariables.NIXOS_OZONE_WL = "1";

    systemPackages = with pkgs; [
      asusctl
      git
    ];
  };
}
"#;
		let pkgs = parse(src, ScanTarget::Nixos);
		assert_eq!(names(&pkgs), vec!["asusctl", "git"]);
	}

	#[test]
	fn skips_flake_input_entries() {
		let src = r#"
{
  environment.systemPackages = with pkgs; [
    asusctl
    inputs.noctalia.packages.${pkgs.stdenv.hostPlatform.system}.default
    inputs.zen-browser.packages."${pkgs.stdenv.hostPlatform.system}".default
  ];
}
"#;
		let pkgs = parse(src, ScanTarget::Nixos);
		assert_eq!(names(&pkgs), vec!["asusctl"]);
	}

	#[test]
	fn finds_flake_packages_in_every_system_spelling() {
		let src = r#"
{
  home.packages = with pkgs; [
    ripgrep
    inputs.noctalia.packages.${pkgs.stdenv.hostPlatform.system}.default
    inputs.zen-browser.packages."${pkgs.stdenv.hostPlatform.system}".default
    inputs.llm-agents.packages.x86_64-linux.claude-code
    inputs."owner/repo".packages.${pkgs.system}."bun-latest"
  ];
}
"#;
		let found: Vec<(String, String)> = parse_flake_packages(src, ScanTarget::HomeManager)
			.into_iter()
			.map(|entry| (entry.input, entry.package))
			.collect();
		assert_eq!(
			found,
			vec![
				("noctalia".into(), "default".into()),
				("zen-browser".into(), "default".into()),
				("llm-agents".into(), "claude-code".into()),
				("\"owner/repo\"".into(), "bun-latest".into()),
			]
		);
	}

	#[test]
	fn removes_one_flake_package_line() {
		let path = std::env::temp_dir().join(format!(
			"noxios-settings-scan-flake-{}.nix",
			std::process::id()
		));
		fs::write(
            &path,
            "{\n  home.packages = [\n    inputs.llm-agents.packages.${pkgs.stdenv.hostPlatform.system}.chatgpt\n    inputs.llm-agents.packages.${pkgs.stdenv.hostPlatform.system}.claude-code\n  ];\n}\n",
        )
        .unwrap();

		assert!(
			remove_flake_package_from_source(
				&path,
				ScanTarget::HomeManager,
				"llm-agents",
				"chatgpt"
			)
			.unwrap()
		);

		assert_eq!(
			fs::read_to_string(&path).unwrap(),
			"{\n  home.packages = [\n    inputs.llm-agents.packages.${pkgs.stdenv.hostPlatform.system}.claude-code\n  ];\n}\n"
		);
		let _ = fs::remove_file(path);
	}

	#[test]
	fn hm_scope_filters_out_system_lists() {
		let src = r#"
{
  environment.systemPackages = with pkgs; [ git ];
  home.packages = with pkgs; [ ripgrep ];
}
"#;
		let pkgs = parse(src, ScanTarget::HomeManager);
		assert_eq!(names(&pkgs), vec!["ripgrep"]);
	}

	#[test]
	fn nixos_scope_filters_out_home_lists() {
		let src = r#"
{
  environment.systemPackages = with pkgs; [ git ];
  home.packages = with pkgs; [ ripgrep ];
}
"#;
		let pkgs = parse(src, ScanTarget::Nixos);
		assert_eq!(names(&pkgs), vec!["git"]);
	}

	#[test]
	fn words_of_scripts_and_comments_are_no_packages() {
		let src = "{ pkgs, ... }: {\n  home.packages = with pkgs; [\n    (writeText \"a\" ''\n      orphan\n      start)\n    '')\n    /* not needed :(\n    finder\n    */\n    viewer\n  ];\n}\n";
		let pkgs = parse(src, ScanTarget::HomeManager);
		assert_eq!(names(&pkgs), vec!["viewer"]);
		assert!(pkgs[0].migratable);
	}

	#[test]
	fn every_list_of_a_value_is_read_with_its_own_namespace() {
		let src = "{ lib, pkgs, ... }: {\n  home.packages = with pkgs; [\n    viewer\n  ] ++ lib.optionals true [\n    orphan\n  ] ++ (if a then [\n    left\n  ] else [\n    right\n  ]);\n  home.morePackages = lib.mkIf true (with pkgs; [\n    finder\n  ]);\n  home.lastPackages = lib.mkMerge [\n    [\n      bare\n      pkgs.one\n    ]\n    (with pkgs; [\n      two\n    ])\n  ];\n}\n";
		let pkgs = parse(src, ScanTarget::HomeManager);
		assert_eq!(
			names(&pkgs),
			vec!["viewer", "orphan", "left", "right", "finder", "one", "two"]
		);
		assert!(pkgs.iter().all(|package| package.migratable));
	}

	#[test]
	fn skips_exclude_packages() {
		let src = r#"
{
  services.xserver = {
    excludePackages = [ pkgs.xterm ];
  };
  environment.systemPackages = with pkgs; [ git ];
}
"#;
		let pkgs = parse(src, ScanTarget::Nixos);
		assert_eq!(names(&pkgs), vec!["git"]);
	}

	#[test]
	fn skips_themepackages_complex_override() {
		let src = r#"
{
  boot.plymouth.themePackages = with pkgs; [
    (adi1090x-plymouth-themes.override {
      selected_themes = [
        "cubes"
      ];
    })
  ];
}
"#;
		let pkgs = parse(src, ScanTarget::Nixos);
		assert!(
			pkgs.is_empty(),
			"complex override should produce no entries: {:?}",
			pkgs
		);
	}

	#[test]
	fn remove_from_source_round_trip() {
		let tmp = std::env::temp_dir().join(format!(
			"noxios-settings-scan-test-{}.nix",
			std::process::id()
		));
		let src = r#"{ pkgs, ... }:
{
  home.packages = with pkgs; [
    ripgrep
    fd
    jq
  ];
}
"#;
		fs::write(&tmp, src).unwrap();
		let removed =
			remove_from_source(&tmp, ScanTarget::HomeManager, &["fd".into(), "jq".into()]).unwrap();
		assert_eq!(removed, vec!["fd".to_string(), "jq".to_string()]);
		let after = fs::read_to_string(&tmp).unwrap();
		let _ = fs::remove_file(&tmp);
		assert!(after.contains("ripgrep"));
		assert!(!after.contains("fd"));
		assert!(!after.contains("jq"));
	}

	#[test]
	#[ignore = "reads live config files; run with --ignored to inspect"]
	fn real_config_detection() {
		let home_nix = std::path::Path::new("/home/rajveer/.config/nixos/home.nix");
		let config_nix = std::path::Path::new("/home/rajveer/.config/nixos/configuration.nix");

		println!("\n=== HomeManager scan ({}) ===", home_nix.display());
		let hm = parse(
			&fs::read_to_string(home_nix).unwrap(),
			ScanTarget::HomeManager,
		);
		println!("Found {} entries:", hm.len());
		for ep in &hm {
			println!(
				"  {} {:<30} in {} (line {})",
				if ep.migratable { "[M]" } else { "[-]" },
				ep.name,
				ep.source_attr,
				ep.line + 1
			);
		}

		println!("\n=== NixOS scan ({}) ===", config_nix.display());
		let nx = parse(&fs::read_to_string(config_nix).unwrap(), ScanTarget::Nixos);
		println!("Found {} entries:", nx.len());
		for ep in &nx {
			println!(
				"  {} {:<30} in {} (line {})",
				if ep.migratable { "[M]" } else { "[-]" },
				ep.name,
				ep.source_attr,
				ep.line + 1
			);
		}

		println!(
			"\nTotal: {} hm + {} nixos = {} packages detected",
			hm.len(),
			nx.len(),
			hm.len() + nx.len()
		);
	}
}
