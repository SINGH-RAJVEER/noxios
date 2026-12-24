//! The texts that an evaluation can make without having a value in them: see
//! the rule in [`super::seal`].
use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use noxi_eval::canon_path;
use rnix::ast;
use rowan::ast::AstNode;

use super::seal::PARAMETERS;

/// What Nixpkgs asks for by itself. Its own code is not taken as a source,
/// because a tree on the lookup path can have anything in it.
const VARIABLES: &[&str] = &[
	"HOME",
	"IN_NIX_SHELL",
	"NIXPKGS_ACCEPT_ANDROID_SDK_LICENSE",
	"NIXPKGS_ALLOW_BROKEN",
	"NIXPKGS_ALLOW_INSECURE",
	"NIXPKGS_ALLOW_NONSOURCE",
	"NIXPKGS_ALLOW_UNFREE",
	"NIXPKGS_ALLOW_UNSUPPORTED_SYSTEM",
	"NIXPKGS_CONFIG",
	"NIX_ABORT_ON_WARN",
	"NIX_PATH",
	"UPDATE_NIX_ATTR_PATH",
];

const LOOKUPS: &[&str] = &[
	"nix/fetchurl.nix",
	"nixos-config",
	"nixpkgs",
	"nixpkgs-overlays",
	"nixpkgs/lib",
	"nixpkgs/nixos",
];

/// Below the home directory.
const HOME_PATHS: &[&str] = &[
	"/.config/nixpkgs/config.nix",
	"/.config/nixpkgs/overlays",
	"/.config/nixpkgs/overlays.nix",
	"/.nixpkgs/config.nix",
];

/// What the evaluator adds to the name of a directory.
const FILES: &[&str] = &["/default.nix", "/flake.nix"];

/// Shorter literals are in a lot of code, and a value can be spelled with
/// them one by one.
const SHORT: usize = 3;

/// What is known of the author of some code.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Code {
	/// It is the project's own, so each literal of it is harmless.
	Own,
	/// It was given on the command line and can have any value in it. What
	/// names a file, a lookup, a variable or an address there is no value.
	Typed,
	/// Someone else's. The same, without addresses.
	Other,
}

/// A file of code that is read once a text needs it.
pub(super) struct Source {
	pub(super) code: Code,
	/// Where it is on this machine.
	pub(super) file: PathBuf,
	/// The directory that its relative paths start from.
	pub(super) base: PathBuf,
}

#[derive(Default)]
struct Texts {
	texts: HashSet<String>,
	sources: VecDeque<Source>,
}

/// The texts whose origin is known to be harmless.
#[derive(Default)]
pub(super) struct Known {
	texts: RefCell<Texts>,
	home: Option<String>,
	/// Small files that were read as data. A text that is a piece of one of
	/// them can be made of it, though it is in the sources too.
	data: Vec<String>,
}

/// The text of a literal without interpolation.
fn literal(string: &ast::Str) -> Option<String> {
	string
		.normalized_parts()
		.into_iter()
		.map(|part| match part {
			ast::InterpolPart::Literal(text) => Some(text),
			ast::InterpolPart::Interpolation(_) => None,
		})
		.collect()
}

/// The texts of all string literals, also those around interpolations.
pub(super) fn literals(code: &str, result: &mut Vec<String>) {
	for string in rnix::Root::parse(code)
		.syntax()
		.descendants()
		.filter_map(ast::Str::cast)
	{
		for part in string.normalized_parts() {
			if let ast::InterpolPart::Literal(text) = part {
				result.push(text);
			}
		}
	}
}

/// The last name of `builtins.getEnv` and `getEnv`.
fn name_of(function: &ast::Expr) -> Option<String> {
	match function {
		ast::Expr::Ident(name) => Some(name.syntax().text().to_string()),
		ast::Expr::Select(select) => {
			let last = select.attrpath()?.attrs().last()?;
			Some(last.syntax().text().to_string())
		}
		ast::Expr::Apply(apply) => name_of(&apply.lambda()?),
		ast::Expr::Paren(inner) => name_of(&inner.expr()?),
		_ => None,
	}
}

/// Whether a string literal is where a name or an address has to be, and not
/// a value.
fn is_name(string: &ast::Str, code: Code) -> bool {
	const FETCHERS: &[&str] = &[
		"fetchGit",
		"fetchMercurial",
		"fetchTarball",
		"fetchTree",
		"fetchurl",
		"getFlake",
	];
	let mut node = string.syntax().clone();
	let mut attribute = None;
	while let Some(parent) = node.parent() {
		if let Some(apply) = ast::Apply::cast(parent.clone()) {
			let argument = apply
				.argument()
				.is_some_and(|argument| *argument.syntax() == node);
			let name = apply.lambda().and_then(|function| name_of(&function));
			let Some(name) = name.filter(|_| argument) else {
				return false;
			};
			return match (name.as_str(), attribute.as_deref()) {
				("getEnv", None) => true,
				_ if code == Code::Other => false,
				("findFile", None | Some("prefix" | "path")) => true,
				(name, None | Some("url" | "path" | "ref" | "rev")) => FETCHERS.contains(&name),
				_ => false,
			};
		}
		if let Some(binding) = ast::AttrpathValue::cast(parent.clone()) {
			if attribute.is_some() {
				return false;
			}
			attribute = binding
				.attrpath()
				.map(|path| path.syntax().text().to_string());
		} else if !(ast::Paren::can_cast(parent.kind())
			|| ast::List::can_cast(parent.kind())
			|| ast::AttrSet::can_cast(parent.kind()))
		{
			return false;
		}
		node = parent;
	}
	false
}

/// The place that a reference names, without its scheme.
fn place(reference: &str) -> &str {
	let mut rest = reference;
	for scheme in ["flake:", "git+", "hg+", "tarball+", "file+"] {
		rest = rest.strip_prefix(scheme).unwrap_or(rest);
	}
	["path:", "file://"]
		.iter()
		.find_map(|scheme| rest.strip_prefix(scheme))
		.unwrap_or(rest)
}

fn split_query(reference: &str) -> (&str, Option<&str>) {
	let reference = reference
		.split_once('#')
		.map_or(reference, |(reference, _)| reference);
	match reference.split_once('?') {
		Some((base, query)) => (base, Some(query)),
		None => (reference, None),
	}
}

/// `text` with `%XX` replaced by what it stands for.
pub(super) fn percent_decoded(text: &str) -> String {
	let bytes = text.as_bytes();
	let mut result = Vec::with_capacity(bytes.len());
	let mut at = 0;
	while at < bytes.len() {
		let digits = bytes
			.get(at + 1..at + 3)
			.filter(|_| bytes[at] == b'%')
			.and_then(|digits| std::str::from_utf8(digits).ok())
			.and_then(|digits| u8::from_str_radix(digits, 16).ok());
		result.push(digits.unwrap_or(bytes[at]));
		at += if digits.is_some() { 3 } else { 1 };
	}
	String::from_utf8_lossy(&result).into_owned()
}

impl Texts {
	fn add(&mut self, text: &str, base: &Path) {
		self.texts.insert(text.to_owned());
		// The parts of a reference, which the fetchers put together again.
		if !text.contains([':', '/', '?']) || text.contains(char::is_whitespace) {
			return;
		}
		let (address, query) = split_query(text);
		let address = percent_decoded(address);
		if let Some(name) = address.strip_prefix("channel:") {
			self.texts
				.insert(format!("https://channels.nixos.org/{name}/nixexprs.tar.xz"));
		}
		let place = place(&address);
		if place.starts_with('.') {
			self.path(base.join(place));
		}
		self.texts.insert(place.to_owned());
		for part in query.into_iter().flat_map(|query| query.split('&')) {
			if let Some((name, value)) = part.split_once('=') {
				self.texts.insert(name.to_owned());
				self.texts.insert(percent_decoded(value));
			}
		}
	}

	fn path(&mut self, path: PathBuf) {
		self.texts
			.insert(canon_path(path).to_string_lossy().into_owned());
	}

	fn learn(&mut self, text: &str, code: Code, base: &Path, home: Option<&str>) {
		for node in rnix::Root::parse(text).syntax().descendants() {
			if let Some(string) = ast::Str::cast(node.clone()) {
				let Some(text) = literal(&string) else {
					continue;
				};
				let own = code == Code::Own && text.chars().count() >= SHORT;
				if own || is_name(&string, code) {
					self.add(&text, base);
				}
				continue;
			}
			let Some(path) = ast::Path::cast(node) else {
				continue;
			};
			// Paths and `<names>` cannot be the value of anything secret.
			let text = path.syntax().text().to_string();
			if text.contains("${") {
				continue;
			}
			match path {
				ast::Path::PathSearch(_) => {
					self.texts.insert(text.trim_matches(['<', '>']).to_owned());
				}
				ast::Path::PathHome(_) => {
					if let Some(home) = home {
						self.path(PathBuf::from(format!("{home}{}", &text[1..])));
					}
				}
				_ => self.path(base.join(text)),
			}
		}
	}
}

impl Known {
	pub(super) fn new(home: Option<String>, data: Vec<String>) -> Self {
		Self {
			texts: RefCell::default(),
			home,
			data,
		}
	}

	/// A name, path or reference that was given on the command line or in
	/// the configuration.
	pub(super) fn add(&self, text: &str, base: &Path) {
		let mut known = self.texts.borrow_mut();
		known.add(text, base);
		let (address, _) = split_query(text);
		if !address.is_empty() && !address.contains(':') {
			known.path(base.join(address));
		}
		known.texts.insert(address.to_owned());
	}

	pub(super) fn learn(&self, text: &str, code: Code, base: &Path) {
		self.texts
			.borrow_mut()
			.learn(text, code, base, self.home.as_deref());
	}

	/// Code to read when a text is not known otherwise.
	pub(super) fn learn_later(&self, source: Source) {
		self.texts.borrow_mut().sources.push_back(source);
	}

	/// Whether `find` finds what it looks for, now or in more of the code.
	fn search<T>(&self, find: impl Fn() -> Option<T>) -> Option<T> {
		loop {
			if let Some(found) = find() {
				return Some(found);
			}
			let source = self.texts.borrow_mut().sources.pop_front()?;
			if let Ok(text) = fs::read(&source.file) {
				self.learn(&String::from_utf8_lossy(&text), source.code, &source.base);
			}
		}
	}

	/// Whether the code has just this text, and nothing that was read does.
	fn has(&self, text: &str) -> bool {
		self.texts.borrow().texts.contains(text)
			&& !self.data.iter().any(|data| data.contains(text))
	}

	pub(super) fn variable(&self, name: &str) -> bool {
		VARIABLES.contains(&name) || self.search(|| self.has(name).then_some(())).is_some()
	}

	pub(super) fn lookup(&self, name: &str) -> bool {
		LOOKUPS.contains(&name) || self.search(|| self.has(name).then_some(())).is_some()
	}

	/// What follows a directory that is not known, but shown otherwise.
	pub(super) fn below(&self, rest: &str) -> bool {
		matches!(rest, "" | "/")
			|| HOME_PATHS.contains(&rest)
			|| FILES.contains(&rest)
			|| self.search(|| self.has(rest).then_some(())).is_some()
	}

	fn has_path(&self, path: &str) -> bool {
		let path = FILES
			.iter()
			.find_map(|file| path.strip_suffix(file))
			.unwrap_or(path);
		let is_home = |path: &str| self.home.as_deref() == Some(path);
		let below = |rest: &str| HOME_PATHS.contains(&rest) || self.has(rest);
		is_home(path)
			|| self.has(path)
			// Two literals, such as `./dir + "/file"`.
			|| path.match_indices('/').any(|(at, _)| {
				let (above, rest) = path.split_at(at);
				if is_home(above) {
					below(rest)
				} else {
					!above.is_empty() && self.has(above) && self.has(rest)
				}
			})
	}

	pub(super) fn path(&self, path: &str) -> bool {
		self.search(|| self.has_path(path).then_some(())).is_some()
	}

	/// The longest known directory above `path`.
	pub(super) fn above<'p>(&self, path: &'p str) -> Option<&'p str> {
		// All code was read when the whole path was looked for.
		path.rmatch_indices('/')
			.map(|(at, _)| &path[..at])
			.find(|above| !above.is_empty() && self.has_path(above))
	}

	/// A reference as the fetchers write it, part by part.
	pub(super) fn reference(&self, reference: &str) -> bool {
		let value = |value: &str| matches!(value, "" | "0" | "1") || self.has(value);
		let find = || {
			let (address, query) = split_query(reference);
			let address = percent_decoded(address);
			let address = address.as_str();
			let place = place(address);
			let forge = ["github:", "gitlab:", "sourcehut:"]
				.iter()
				.find_map(|scheme| address.strip_prefix(scheme));
			let known = self.has(address)
				|| self.has(place)
				|| place.starts_with('/') && self.has_path(place)
				|| forge.is_some_and(|names| names.split('/').all(|name| self.has(name)));
			let parts = || query.into_iter().flat_map(|query| query.split('&'));
			(known
				&& parts().all(|part| match part.split_once('=') {
					Some((name, text)) if PARAMETERS.contains(&name) => {
						value(&percent_decoded(text))
					}
					// Of others, only the name is shown, if there is one.
					Some((name, _)) => self.has(name),
					None => true,
				}))
			.then_some(())
		};
		self.search(find).is_some()
	}

	/// An entry of a lookup path that the evaluation made.
	pub(super) fn entry(&self, entry: &str) -> bool {
		match entry.split_once('=') {
			Some((prefix, value)) => {
				(prefix.is_empty() || self.lookup(prefix)) && self.entry_value(value)
			}
			None => self.entry_value(entry),
		}
	}

	fn entry_value(&self, value: &str) -> bool {
		if value.starts_with('/') {
			self.path(value)
		} else {
			self.reference(value)
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn known(code: Code, text: &str) -> Known {
		let known = Known::new(Some("/home/me".into()), vec!["token\nPROD".into()]);
		known.learn(text, code, Path::new("/srv/project"));
		known
	}

	#[test]
	fn literals_of_the_project_are_known_as_a_whole() {
		let known = known(
			Code::Own,
			"{ x }: [ (/srv/a + \"/b/c\") ../d.nix ~/e \"NAME\" \"PROD\" \"a\" \"/n/${x}\" \"file:///ext/t?ref=main\" <f/g> ]",
		);
		for path in [
			"/srv/a",
			"/srv/a/b/c",
			"/srv/d.nix",
			"/srv/d.nix/default.nix",
			"/home/me/e",
			"/home/me",
			"/home/me/.config/nixpkgs/config.nix",
			"/ext/t",
		] {
			assert!(known.path(path), "{path}");
		}
		for path in ["/n", "/srv/b", "/srv/a/b", "/n/x", "/", "/home/me/b/x"] {
			assert!(!known.path(path), "{path}");
		}
		assert_eq!(known.above("/srv/a/x/y"), Some("/srv/a"));
		assert_eq!(known.above("/n/x"), None);
		assert!(known.variable("NAME") && known.variable("HOME"));
		// A single letter, or a piece of what was read, can spell a value.
		assert!(!known.variable("a") && !known.variable("PROD"));
		assert!(known.lookup("f/g") && known.lookup("nixpkgs"));
		assert!(known.reference("git+file:///ext/t?ref=main&shallow=1"));
		assert!(known.reference("path:/ext/t"));
		assert!(!known.reference("git+file:///ext/t?ref=other"));
		assert!(!known.reference("git+file:///ext/u?ref=main"));
	}

	#[test]
	fn other_code_is_known_by_what_names_something() {
		let text = "[ (builtins.getEnv \"NAME\") \"value\" /srv/a (throw \"message\") (f { path = \"/v\"; }) (builtins.fetchTree { type = \"path\"; path = \"/ext\"; }) (builtins.findFile [ { prefix = \"pre\"; path = \"/tree\"; } ] \"look\") ]";
		for (code, names) in [(Code::Typed, true), (Code::Other, false)] {
			let known = known(code, text);
			assert!(known.variable("NAME") && known.path("/srv/a"));
			for text in ["value", "message"] {
				assert!(!known.variable(text), "{text}");
			}
			assert!(!known.path("/v"));
			assert_eq!(known.reference("path:/ext"), names);
			assert_eq!(known.entry("pre=/tree"), names);
			assert_eq!(known.lookup("look"), names);
		}
	}
}
