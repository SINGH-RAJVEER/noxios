//! The package list in a project's `devenv.nix`.
//!
//! Only a list that is written out can be edited. A computed one is refused:
//! what an edit of it does is not visible in the file.

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use crate::inline::Doc;
use crate::nix_cli::attr_code;
use crate::scan::clean_token;

/// A package the list names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Listed {
	pub attr: String,
	/// One-based.
	pub line: usize,
}

/// An entry of the list that is not the plain name of a package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unread {
	/// Its first line, shortened.
	pub text: String,
	/// One-based.
	pub line: usize,
}

/// The text of a `devenv.nix`.
#[derive(Debug, Clone)]
pub struct ProjectFile(Doc);

impl ProjectFile {
	/// # Errors
	///
	/// Fails when writing the text back would change more than the list.
	pub fn parse(raw: &str) -> Result<Self> {
		let doc = Doc::parse(raw);
		ensure!(
			doc.render() == raw,
			"it has line endings that an edit would change"
		);
		Ok(Self(doc))
	}

	#[must_use]
	pub fn render(&self) -> String {
		self.0.render()
	}

	/// The option as this file spells it: a module that has `config` keeps
	/// every option in there.
	fn option(&self) -> &'static str {
		if self.0.has_attr("config") || self.0.has_attr("config.packages") {
			"config.packages"
		} else {
			"packages"
		}
	}

	/// Every entry of the list: its line, its text, and the package it names, if
	/// it is a plain name.
	fn entries(&self) -> Result<Vec<(usize, String, Option<String>)>> {
		let Some(list) = self.0.find_list(self.option())? else {
			return Ok(Vec::new());
		};
		Ok(self
			.0
			.elements(self.option())?
			.into_iter()
			.map(|((line, _), text)| {
				let attr = named(&text, list.with_pkgs);
				(line + 1, text, attr)
			})
			.collect())
	}

	/// The packages the list names, without the expressions in it. A file
	/// without a list names none.
	///
	/// # Errors
	///
	/// Fails when the packages are computed.
	pub fn listed(&self) -> Result<Vec<Listed>> {
		Ok(self
			.entries()?
			.into_iter()
			.filter_map(|(line, _, attr)| Some(Listed { attr: attr?, line }))
			.collect())
	}

	/// The entries of the list that [`Self::listed`] leaves out.
	///
	/// # Errors
	///
	/// Fails when the packages are computed.
	pub fn unread(&self) -> Result<Vec<Unread>> {
		Ok(self
			.entries()?
			.into_iter()
			.filter(|(_, _, attr)| attr.is_none())
			.map(|(line, text, _)| {
				let first = text.lines().next().unwrap_or_default();
				let mut shown: String = first.chars().take(60).collect();
				if shown.len() < text.len() {
					shown.push_str("...");
				}
				Unread { text: shown, line }
			})
			.collect())
	}

	/// Adds `attr` to the list, and the list to a file without one.
	///
	/// # Errors
	///
	/// Fails when the packages are computed, or the file is no module.
	pub fn add(&mut self, attr: &str) -> Result<()> {
		let code = attr_code(attr);
		let bare = self
			.0
			.find_list(self.option())?
			.is_some_and(|list| list.with_pkgs)
			// On its own that is a string.
			&& !code.starts_with('"');
		if bare {
			return self.0.add_item(self.option(), &code, None);
		}
		let item = format!("pkgs.{code}");
		self.0.add_item(self.option(), &item, None)?;
		self.0
			.ensure_args(&["pkgs"])
			.context("the module does not take pkgs")
	}

	/// Takes every mention of `attr` out of the list, and says how many there
	/// were.
	///
	/// # Errors
	///
	/// Fails when the packages are computed.
	pub fn remove(&mut self, attr: &str) -> Result<usize> {
		let with_pkgs = self
			.0
			.find_list(self.option())?
			.is_some_and(|list| list.with_pkgs);
		self.0.remove_elements(self.option(), |text| {
			named(text, with_pkgs).as_deref() == Some(attr)
		})
	}
}

/// The package that an entry of a list names, also in parentheses.
fn named(text: &str, with_pkgs: bool) -> Option<String> {
	let mut text = text.trim();
	while let Some(inner) = text
		.strip_prefix('(')
		.and_then(|text| text.strip_suffix(')'))
	{
		text = inner.trim();
	}
	clean_token(text, with_pkgs)
}

#[cfg(test)]
mod tests {
	use super::ProjectFile;

	fn edited(raw: &str, edit: impl FnOnce(&mut ProjectFile)) -> String {
		let mut file = ProjectFile::parse(raw).unwrap();
		edit(&mut file);
		file.render()
	}

	#[test]
	fn an_edit_changes_only_the_list() {
		let raw = "{ pkgs, ... }:\n{\n\t# Tools.\n\tpackages = [\n\t\tpkgs.a # one\n\t\t(pkgs.b.override { x = 1; })\n\t];\n\n\tenv.X = \"packages = [ pkgs.a ]\";\n}\n";
		let added = edited(raw, |file| file.add("haskellPackages.3d-view").unwrap());
		assert_eq!(
			added,
			raw.replace(
				"x = 1; })\n",
				"x = 1; })\n\t\tpkgs.haskellPackages.\"3d-view\"\n"
			)
		);
		let file = ProjectFile::parse(&added).unwrap();
		let listed: Vec<_> = file
			.listed()
			.unwrap()
			.into_iter()
			.map(|listed| (listed.attr, listed.line))
			.collect();
		assert_eq!(
			listed,
			[("a".into(), 5), ("haskellPackages.3d-view".into(), 7)]
		);
		assert_eq!(
			edited(&added, |file| assert_eq!(
				file.remove("haskellPackages.3d-view").unwrap(),
				1
			)),
			raw
		);
	}

	#[test]
	fn an_entry_that_is_no_name_is_said_to_be_unread() {
		let file = ProjectFile::parse(
			"{ pkgs, own, ... }:\n{\n\tpackages = [\n\t\tpkgs.a\n\t\town.tool # ours\n\t\t(pkgs.b.override {\n\t\t\tx = 1;\n\t\t}) pkgs.c\n\t\t(pkgs.d)\n\t];\n}\n",
		)
		.unwrap();
		let listed: Vec<_> = file
			.listed()
			.unwrap()
			.into_iter()
			.map(|listed| (listed.attr, listed.line))
			.collect();
		assert_eq!(listed, [("a".into(), 4), ("c".into(), 8), ("d".into(), 9)]);
		let unread: Vec<_> = file
			.unread()
			.unwrap()
			.into_iter()
			.map(|unread| (unread.text, unread.line))
			.collect();
		assert_eq!(
			unread,
			[("own.tool".into(), 5), ("(pkgs.b.override {...".into(), 6),]
		);
	}

	#[test]
	fn names_beside_an_expression_can_be_taken_out() {
		let raw = "{ pkgs, ... }:\n{\n\tpackages = [ (pkgs.finder) (pkgs.python3.withPackages (p: [ p.x ])) pkgs.viewer ];\n}\n";
		for (attr, without) in [("viewer", " pkgs.viewer"), ("finder", " (pkgs.finder)")] {
			assert_eq!(
				edited(raw, |file| assert_eq!(file.remove(attr).unwrap(), 1)),
				raw.replace(without, "")
			);
		}
		// An entry that begins on the line of another keeps its rest.
		let raw = "{ pkgs, ... }:\n{\n\tpackages = with pkgs; [\n\t\ta # the first\n\t\t(b.override {\n\t\t\tx = 1;\n\t\t}) c # both\n\t\t(\n\t\t\td\n\t\t)\n\t];\n}\n";
		for (attr, now) in [
			("a", raw.replace("\t\ta # the first\n", "")),
			("c", raw.replace(" c # both", " # both")),
			("d", raw.replace("\t\t(\n\t\t\td\n\t\t)\n", "")),
		] {
			assert_eq!(
				edited(raw, |file| assert_eq!(file.remove(attr).unwrap(), 1)),
				now,
				"{attr}"
			);
		}
		assert_eq!(
			edited(raw, |file| assert_eq!(file.remove("b").unwrap(), 0)),
			raw
		);
	}

	#[test]
	fn a_file_without_a_list_gets_one() {
		assert_eq!(
			edited("{\n\tenv.X = \"1\";\n}\n", |file| file.add("a").unwrap()),
			"{ pkgs, ... }:\n{\n\tenv.X = \"1\";\n\tpackages = [\n\t\tpkgs.a\n\t];\n}\n"
		);
		assert_eq!(
			edited(
				"{ pkgs, ... }:\n{\n\tconfig = {\n\t\tpackages = with pkgs; [ b ];\n\t};\n}\n",
				|file| file.add("a").unwrap()
			),
			"{ pkgs, ... }:\n{\n\tconfig = {\n\t\tpackages = with pkgs; [ b a ];\n\t};\n}\n"
		);
	}

	#[test]
	fn a_computed_list_is_refused() {
		for value in [
			"[ pkgs.a ] ++ extra",
			"lib.optionals x [ pkgs.a ]",
			"import ./packages.nix pkgs",
		] {
			let raw = format!("{{ pkgs, lib, ... }}:\n{{\n\tpackages = {value};\n}}\n");
			let mut file = ProjectFile::parse(&raw).unwrap();
			assert!(file.listed().is_err(), "{value}");
			assert!(file.add("b").is_err(), "{value}");
			assert!(file.remove("a").is_err(), "{value}");
			assert_eq!(file.render(), raw);
		}
		assert!(ProjectFile::parse("{\r\n}\r\n").is_err());
	}
}
