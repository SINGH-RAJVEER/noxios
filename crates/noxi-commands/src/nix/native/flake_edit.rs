//! Small edits of the `inputs` of a `flake.nix` that leave every other byte
//! of the file as it is. A file whose inputs are written in a way that is not
//! understood is refused, with the reason, rather than guessed at.
use rnix::ast::{self, HasEntry};
use rnix::{TextRange, TextSize};
use rowan::ast::AstNode;

/// A binding `a.b.c = value;`, with its full path from the root of the file.
struct Binding {
	path: Vec<String>,
	node: ast::AttrpathValue,
	/// How many leading components the enclosing sets contribute.
	depth: usize,
}

/// A name as it is written in an attribute path.
pub(super) fn attribute(name: &str) -> String {
	let mut characters = name.chars();
	let plain = characters
		.next()
		.is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
		&& characters.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '\''))
		&& !matches!(
			name,
			"assert" | "else" | "if" | "in" | "inherit" | "let" | "or" | "rec" | "then" | "with"
		);
	if plain { name.to_owned() } else { string(name) }
}

pub(super) fn attribute_path(path: &[String]) -> String {
	path.iter()
		.map(|name| attribute(name))
		.collect::<Vec<_>>()
		.join(".")
}

/// A Nix string literal.
fn string(text: &str) -> String {
	let mut result = String::from("\"");
	for c in text.chars() {
		match c {
			'"' => result.push_str("\\\""),
			'\\' => result.push_str("\\\\"),
			'\n' => result.push_str("\\n"),
			'\r' => result.push_str("\\r"),
			'\t' => result.push_str("\\t"),
			c => result.push(c),
		}
	}
	result.push('"');
	result.replace("${", "\\${")
}

/// The text of a string literal without interpolation.
fn literal(string: &ast::Str) -> Option<String> {
	let mut text = String::new();
	for part in string.normalized_parts() {
		match part {
			ast::InterpolPart::Literal(part) => text.push_str(&part),
			ast::InterpolPart::Interpolation(_) => return None,
		}
	}
	Some(text)
}

fn name(attr: &ast::Attr) -> Option<String> {
	match attr {
		ast::Attr::Ident(ident) => Some(ident.ident_token()?.text().to_owned()),
		ast::Attr::Str(string) => literal(string),
		ast::Attr::Dynamic(_) => None,
	}
}

struct File {
	bindings: Vec<Binding>,
	/// Sets written out in the file, by their path.
	sets: Vec<(Vec<String>, ast::AttrSet)>,
}

fn unparen(expression: ast::Expr) -> Option<ast::Expr> {
	match expression {
		ast::Expr::Paren(inner) => unparen(inner.expr()?),
		other => Some(other),
	}
}

impl File {
	fn parse(text: &str) -> Result<Self, String> {
		let parsed = rnix::Root::parse(text);
		if let Some(error) = parsed.errors().first() {
			return Err(format!("flake.nix does not parse: {error}"));
		}
		let Some(ast::Expr::AttrSet(root)) = parsed.tree().expr().and_then(unparen) else {
			return Err("flake.nix is not an attribute set".into());
		};
		let mut file = Self {
			bindings: Vec::new(),
			sets: Vec::new(),
		};
		file.collect(&[], root)?;
		Ok(file)
	}

	fn collect(&mut self, prefix: &[String], set: ast::AttrSet) -> Result<(), String> {
		self.sets.push((prefix.to_vec(), set.clone()));
		let relevant = |path: &[String]| path.first().is_none_or(|first| first == "inputs");
		for entry in set.entries() {
			match entry {
				ast::Entry::AttrpathValue(node) => {
					let names: Option<Vec<String>> = node
						.attrpath()
						.ok_or("a binding has no name")?
						.attrs()
						.map(|attr| name(&attr))
						.collect();
					let Some(names) = names else {
						if relevant(prefix) {
							return Err("the inputs use computed attribute names".into());
						}
						continue;
					};
					let mut path = prefix.to_vec();
					path.extend(names);
					let value = node.value().and_then(unparen);
					self.bindings.push(Binding {
						path: path.clone(),
						node,
						depth: prefix.len(),
					});
					if path[0] == "inputs"
						&& let Some(ast::Expr::AttrSet(inner)) = value
					{
						if inner.rec_token().is_some() {
							return Err("the inputs use a recursive set".into());
						}
						self.collect(&path, inner)?;
					}
				}
				ast::Entry::Inherit(inherit) => {
					for attr in inherit.attrs() {
						let inherited = name(&attr);
						if prefix.first().is_some_and(|first| first == "inputs")
							|| prefix.is_empty()
								&& inherited.as_deref().is_none_or(|name| name == "inputs")
						{
							return Err("the inputs use `inherit`".into());
						}
					}
				}
			}
		}
		Ok(())
	}

	fn binding(&self, path: &[String]) -> Option<&Binding> {
		self.bindings.iter().find(|binding| binding.path == path)
	}
}

fn offset(size: TextSize) -> usize {
	size.into()
}

/// The indentation of the line `at` is on, if only blanks precede it there.
fn indentation(text: &str, at: usize) -> Option<&str> {
	let line = text[..at].rfind('\n').map_or(0, |newline| newline + 1);
	let before = &text[line..at];
	(line > 0 && before.chars().all(|c| c == ' ' || c == '\t')).then_some(before)
}

/// Where a new line after the binding ending at `end` goes: after the rest
/// of its line, if that is blank or a comment to the end of the line.
fn end_of_line(text: &str, end: usize) -> usize {
	let rest = text[end..].split('\n').next().unwrap_or("");
	let trimmed = rest.trim();
	if trimmed.is_empty() || trimmed.starts_with('#') {
		end + rest.trim_end_matches('\r').len()
	} else {
		end
	}
}

fn check(text: String, path: &[String], value: &str) -> Result<String, String> {
	let file = File::parse(&text).map_err(|e| format!("the edited file would be wrong: {e}"))?;
	let found = file
		.binding(path)
		.and_then(|binding| binding.node.value())
		.and_then(unparen);
	match found {
		Some(ast::Expr::Str(string)) if literal(&string).as_deref() == Some(value) => Ok(text),
		_ => Err("the edit could not be made in the way this file is written".into()),
	}
}

/// The path of `follows` for the input at `input`, such as `a/nixpkgs`.
fn follows_path(input: &[String]) -> Vec<String> {
	let mut path = Vec::new();
	for name in input {
		path.push("inputs".to_owned());
		path.push(name.clone());
	}
	path.push("follows".into());
	path
}

/// The line that makes the input at `input` follow the one at `target`.
pub(super) fn follows_line(input: &[String], target: &[String]) -> String {
	format!(
		"{} = {};",
		attribute_path(&follows_path(input)),
		string(&target.join("/"))
	)
}

/// `text` with the input at `input` following the one at `target`.
pub(super) fn add_follows(
	text: &str,
	input: &[String],
	target: &[String],
) -> Result<String, String> {
	let file = File::parse(text)?;
	let path = follows_path(input);
	let own = &path[..path.len() - 1];
	for binding in &file.bindings {
		if binding.path.starts_with(own)
			&& !matches!(
				binding.node.value().and_then(unparen),
				Some(ast::Expr::AttrSet(_))
			) {
			return Err(format!(
				"flake.nix already sets {}",
				attribute_path(&binding.path)
			));
		}
		if path.starts_with(&binding.path)
			&& !matches!(
				binding.node.value().and_then(unparen),
				Some(ast::Expr::AttrSet(_))
			) {
			return Err(format!(
				"{} is not written as an attribute set",
				attribute_path(&binding.path)
			));
		}
	}
	let value = target.join("/");
	// The innermost set that encloses the new binding.
	let (prefix, set) = file
		.sets
		.iter()
		.filter(|(prefix, _)| path.starts_with(prefix))
		.max_by_key(|(prefix, _)| prefix.len())
		.ok_or("flake.nix has no inputs")?;
	if prefix.is_empty() && !file.bindings.iter().any(|b| b.path[0] == "inputs") {
		return Err("flake.nix has no inputs".into());
	}
	let shared = |binding: &Binding| {
		binding
			.path
			.iter()
			.zip(&path)
			.take_while(|(a, b)| a == b)
			.count()
	};
	let anchor = file
		.bindings
		.iter()
		.filter(|binding| {
			binding.depth == prefix.len()
				&& set
					.syntax()
					.text_range()
					.contains_range(binding.node.syntax().text_range())
				&& binding.node.syntax().parent().as_ref() == Some(set.syntax())
		})
		// The last of the closest relatives.
		.max_by_key(|binding| (shared(binding), binding.node.syntax().text_range().start()));
	let line = format!(
		"{} = {};",
		attribute_path(&path[prefix.len()..]),
		string(&value)
	);
	let edited = match anchor {
		Some(anchor) => {
			let range = anchor.node.syntax().text_range();
			let end = offset(range.end());
			match indentation(text, offset(range.start())) {
				Some(indent) => {
					let at = end_of_line(text, end);
					let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
					format!("{}{newline}{indent}{line}{}", &text[..at], &text[at..])
				}
				None => format!("{} {line}{}", &text[..end], &text[end..]),
			}
		}
		None => {
			let open = set.l_curly_token().ok_or("a set has no opening brace")?;
			let at = offset(open.text_range().end());
			let gap = if text[at..].starts_with([' ', '\n', '\r', '\t']) {
				""
			} else {
				" "
			};
			format!("{} {line}{gap}{}", &text[..at], &text[at..])
		}
	};
	check(edited, &path, &value)
}

/// The URL that flake.nix gives the root input `input`.
pub(super) fn input_url(text: &str, input: &str) -> Result<String, String> {
	let file = File::parse(text)?;
	url_binding(&file, input).map(|(url, _)| url)
}

fn url_binding(file: &File, input: &str) -> Result<(String, TextRange), String> {
	let path = ["inputs".to_owned(), input.to_owned(), "url".to_owned()];
	let binding = file.binding(&path).ok_or_else(|| {
		format!(
			"flake.nix does not set {} as a string",
			attribute_path(&path)
		)
	})?;
	let Some(ast::Expr::Str(value)) = binding.node.value() else {
		return Err(format!("{} is not a string literal", attribute_path(&path)));
	};
	let url = literal(&value).ok_or_else(|| format!("{} is computed", attribute_path(&path)))?;
	Ok((url, value.syntax().text_range()))
}

/// `text` with another URL for the root input `input`.
pub(super) fn set_url(text: &str, input: &str, url: &str) -> Result<String, String> {
	let file = File::parse(text)?;
	let (_, range) = url_binding(&file, input)?;
	let edited = format!(
		"{}{}{}",
		&text[..offset(range.start())],
		string(url),
		&text[offset(range.end())..]
	);
	check(
		edited,
		&["inputs".to_owned(), input.to_owned(), "url".to_owned()],
		url,
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn path(text: &str) -> Vec<String> {
		text.split('/').map(str::to_owned).collect()
	}

	fn follows(text: &str) -> Result<String, String> {
		add_follows(text, &path("a/n"), &path("n"))
	}

	#[test]
	fn follows_are_added_where_the_input_is_written() {
		for (before, after) in [
			(
				"{\n  inputs.a.url = \"x\"; # keep\n  inputs.n.url = \"y\";\n  outputs = _: { };\n}\n",
				"{\n  inputs.a.url = \"x\"; # keep\n  inputs.a.inputs.n.follows = \"n\";\n  inputs.n.url = \"y\";\n  outputs = _: { };\n}\n",
			),
			(
				"{\n\tinputs = {\n\t\ta.url = \"x\";\n\t\tn.url = \"y\";\n\t};\n\toutputs = _: { };\n}\n",
				"{\n\tinputs = {\n\t\ta.url = \"x\";\n\t\ta.inputs.n.follows = \"n\";\n\t\tn.url = \"y\";\n\t};\n\toutputs = _: { };\n}\n",
			),
			(
				"{\n  inputs = {\n    a = {\n      # why\n      url = \"x\";\n    };\n  };\n  outputs = _: { };\n}\n",
				"{\n  inputs = {\n    a = {\n      # why\n      url = \"x\";\n      inputs.n.follows = \"n\";\n    };\n  };\n  outputs = _: { };\n}\n",
			),
			(
				"{ inputs.a = { url = \"x\"; }; outputs = _: { }; }",
				"{ inputs.a = { url = \"x\"; inputs.n.follows = \"n\"; }; outputs = _: { }; }",
			),
			(
				"{ inputs.a = { url = \"x\"; inputs.o.follows = \"n\"; }; outputs = _: { }; }",
				"{ inputs.a = { url = \"x\"; inputs.o.follows = \"n\"; inputs.n.follows = \"n\"; }; outputs = _: { }; }",
			),
			(
				"{ inputs.a.inputs = {}; outputs = _: { }; }",
				"{ inputs.a.inputs = { n.follows = \"n\"; }; outputs = _: { }; }",
			),
		] {
			assert_eq!(follows(before).as_deref(), Ok(after));
		}
	}

	#[test]
	fn inputs_written_another_way_are_refused() {
		for text in [
			"{ inputs = import ./inputs.nix; outputs = _: { }; }",
			"let inputs = { }; in { inherit inputs; outputs = _: { }; }",
			"{ inherit (import ./x) inputs; outputs = _: { }; }",
			"{ inputs.a.inputs.n.url = \"z\"; outputs = _: { }; }",
			"{ inputs.a.inputs.n.follows = \"z\"; outputs = _: { }; }",
			"{ outputs = _: { }; }",
			"{ inputs.a.url = ; }",
		] {
			assert!(follows(text).is_err(), "{text}");
		}
	}

	#[test]
	fn a_url_is_replaced_in_place() {
		let text = "{\n  inputs.a = { url = \"x/release-1\"; /* c */ };\n  outputs = _: { };\n}\n";
		assert_eq!(input_url(text, "a").as_deref(), Ok("x/release-1"));
		assert_eq!(
			set_url(text, "a", "x/release-2").unwrap(),
			text.replace("release-1", "release-2")
		);
		assert!(set_url("{ inputs.a.url = \"x\" + \"y\"; }", "a", "z").is_err());
		assert!(set_url("{ inputs.a.url = \"${x}\"; }", "a", "z").is_err());
	}

	#[test]
	fn unusual_names_are_quoted() {
		assert_eq!(attribute("home-manager"), "home-manager");
		assert_eq!(attribute("1a"), "\"1a\"");
		assert_eq!(attribute("a.b"), "\"a.b\"");
		assert_eq!(attribute("in"), "\"in\"");
		assert_eq!(string("a${b}\"\\"), "\"a\\${b}\\\"\\\\\"");
	}
}
