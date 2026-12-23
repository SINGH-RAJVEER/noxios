//! What a report may show. A text that could hold a secret is left out as a
//! whole, with the reason, instead of being searched for patterns to blank:
//! URLs are taken apart and shown from the parts that are known to be
//! harmless, and a text that an evaluation made is shown only if none of the
//! values it could be made of are in it and its words are in the sources.
use std::cell::RefCell;
use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use serde_json::{Value, json};

/// Stands for what was left out of a text.
pub(super) const LEFT_OUT: &str = "<left out>";

/// The same in a URL that is looked at again.
const GAP: char = '…';

/// Words shorter than this are in everything.
const SHORT_WORD: usize = 3;

/// Values shorter than this are only looked for as words.
const SHORT_VALUE: usize = 4;

/// Parameters of flake references and URLs that say which version of a source
/// is meant, and so are no secrets.
const PARAMETERS: &[&str] = &[
	"allRefs",
	"dir",
	"dirtyRev",
	"dirtyShortRev",
	"exportIgnore",
	"host",
	"keytype",
	"lastModified",
	"lfs",
	"name",
	"narHash",
	"ref",
	"rev",
	"revCount",
	"shallow",
	"submodules",
	"treeHash",
	"type",
	"unpack",
	"verifyCommit",
];

/// A text for a report: whole, in part, or left out with a reason.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Shown {
	text: Option<String>,
	why: Option<String>,
}

impl Shown {
	pub(super) fn whole(text: impl Into<String>) -> Self {
		Self {
			text: Some(text.into()),
			why: None,
		}
	}

	pub(super) fn withheld(why: impl Into<String>) -> Self {
		Self {
			text: None,
			why: Some(why.into()),
		}
	}

	fn part(text: String, why: &str) -> Self {
		Self {
			text: Some(text),
			why: Some(why.into()),
		}
	}

	pub(super) fn is_whole(&self) -> bool {
		self.why.is_none()
	}

	/// The text for people.
	pub(super) fn text(&self) -> &str {
		self.text.as_deref().unwrap_or(LEFT_OUT)
	}

	/// A string if nothing was left out, and otherwise an object that says
	/// what is shown, why, and with a key a digest of the whole text.
	pub(super) fn json(&self, digest: impl FnOnce() -> Option<String>) -> Value {
		match &self.why {
			None => json!(self.text),
			Some(why) => json!({"shown": self.text, "withheld": why, "digest": digest()}),
		}
	}

	/// Several texts as one, which is whole if all of them are.
	pub(super) fn join(parts: &[Self], between: &str) -> Self {
		Self {
			text: Some(
				parts
					.iter()
					.map(Self::text)
					.collect::<Vec<_>>()
					.join(between),
			),
			why: parts.iter().find_map(|part| part.why.clone()),
		}
	}

	/// The same with `before` in front of it.
	fn after(mut self, before: &str) -> Self {
		self.text = self.text.map(|text| format!("{before}{text}"));
		self
	}
}

/// The text for people of a value made by [`Shown::json`].
pub(super) fn text(value: &Value) -> String {
	match value {
		Value::String(text) => text.clone(),
		Value::Object(fields) => fields
			.get("shown")
			.and_then(Value::as_str)
			.unwrap_or(LEFT_OUT)
			.to_owned(),
		_ => "unknown".into(),
	}
}

const CREDENTIALS: &str = "it can hold credentials";

const NOT_IN_SOURCES: &str = "the evaluation made it of something that is not in the sources";

fn only(text: &str, more: &str) -> bool {
	text.chars()
		.all(|c| c.is_ascii_alphanumeric() || more.contains(c))
}

/// A URL or flake reference without what can be a secret in it: user names,
/// passwords and parameters whose meaning is not known.
pub(super) fn reference(text: &str) -> Shown {
	if text.chars().any(|c| c.is_control() || c.is_whitespace()) {
		return Shown::withheld(CREDENTIALS);
	}
	let mut whole = true;
	let (rest, fragment) = match text.split_once('#') {
		Some((rest, fragment)) => (rest, Some(fragment)),
		None => (text, None),
	};
	let (base, query) = match rest.split_once('?') {
		Some((base, query)) => (base, Some(query)),
		None => (rest, None),
	};
	let mut result = match base.split_once("://") {
		Some((scheme, rest)) => {
			let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
			let host = match authority.rsplit_once('@') {
				// The user that Git over SSH always has.
				Some(("git", _)) => authority,
				Some((_, host)) => {
					whole = false;
					host
				}
				None => authority,
			};
			let bare = host.strip_prefix("git@").unwrap_or(host);
			let (name, port) = match bare.rsplit_once(':') {
				Some((name, port)) if !port.ends_with(']') => (name, Some(port)),
				_ => (bare, None),
			};
			// Otherwise it is not taken apart as it was meant: a password can
			// hold any character, also one that ends the host.
			if !only(scheme, "+.-")
				|| !only(name, "._-[:]")
				|| port.is_some_and(|port| !port.chars().all(|c| c.is_ascii_digit()))
				|| port.is_some() && path.contains('@')
			{
				return Shown::withheld(CREDENTIALS);
			}
			format!("{scheme}://{host}{path}")
		}
		None => {
			let local = base.strip_prefix("path:").unwrap_or(base);
			if base.contains('@') && !local.starts_with(['/', '.', '~']) {
				return Shown::withheld(CREDENTIALS);
			}
			base.to_owned()
		}
	};
	if let Some(query) = query {
		let parts: Vec<String> = query
			.split('&')
			.map(|part| match part.split_once('=') {
				Some((name, value)) if PARAMETERS.contains(&name) && !value.contains('@') => {
					part.to_owned()
				}
				Some((_, value)) if value.chars().eq([GAP]) => part.to_owned(),
				None if part.chars().eq([GAP]) => part.to_owned(),
				Some((name, value)) if !value.is_empty() && only(name, "_-") => {
					whole = false;
					format!("{name}={LEFT_OUT}")
				}
				_ => {
					whole = false;
					LEFT_OUT.to_owned()
				}
			})
			.collect();
		result.push('?');
		result.push_str(&parts.join("&"));
	}
	if let Some(fragment) = fragment {
		result.push('#');
		if only(fragment, "._\"'^*,+-…") {
			result.push_str(fragment);
		} else {
			whole = false;
			result.push_str(LEFT_OUT);
		}
	}
	if whole {
		Shown::whole(result)
	} else {
		Shown::part(result, CREDENTIALS)
	}
}

/// An entry of the lookup path. `NIX_PATH` is split at colons, also at those
/// of a URL, so a piece that is not clearly an entry can be part of one.
fn entry(text: &str) -> Shown {
	let (prefix, value) = match text.split_once('=') {
		Some((prefix, value)) if only(prefix, "._/+-") => (format!("{prefix}="), value),
		Some(_) => return Shown::withheld(CREDENTIALS),
		None => (String::new(), text),
	};
	let shown = if value.starts_with(['/', '~'])
		|| matches!(value, "." | "..")
		|| value.starts_with("./")
		|| value.starts_with("../")
	{
		Shown::whole(value)
	} else if let Some(flake) = value.strip_prefix("flake:") {
		reference(flake).after("flake:")
	} else if let Some((_, rest)) = value.split_once("://") {
		if rest.contains('/') {
			reference(value)
		} else {
			Shown::withheld(CREDENTIALS)
		}
	} else if value
		.strip_prefix("channel:")
		.is_some_and(|name| only(name, "._-"))
		|| !value.contains('@') && !value.is_empty() && Path::new(value).exists()
	{
		Shown::whole(value)
	} else {
		Shown::withheld(CREDENTIALS)
	};
	shown.after(&prefix)
}

/// The entries of a lookup path. What follows a piece that can end in the
/// middle of a URL can be the rest of that URL, up to the next prefix.
pub(super) fn entries(texts: &[String]) -> Vec<Shown> {
	let mut torn = false;
	texts
		.iter()
		.map(|text| {
			let prefixed = text
				.split_once('=')
				.is_some_and(|(prefix, _)| only(prefix, "._/+-"));
			torn &= !prefixed;
			let shown = if torn {
				Shown::withheld(CREDENTIALS)
			} else {
				entry(text)
			};
			torn |= text
				.split_once("://")
				.is_some_and(|(_, rest)| !rest.contains('/') || !shown.is_whole());
			shown
		})
		.collect()
}

/// Whether each URL in a message is one that [`reference`] shows whole.
fn plain_urls(text: &str) -> bool {
	let lower = text.to_ascii_lowercase();
	if lower.contains("%3a%2f%2f") {
		return false;
	}
	let ends = |c: char| c.is_whitespace() || "'\"`«»<>()".contains(c);
	text.match_indices("://").all(|(at, _)| {
		let start = text[..at].rfind(ends).map_or(0, |start| {
			start + text[start..].chars().next().map_or(1, char::len_utf8)
		});
		let end = text[at..].find(ends).map_or(text.len(), |end| at + end);
		let url = text[start..end].trim_end_matches(['.', ',', ':', ';']);
		let url = url.rsplit_once('=').map_or(url, |(before, after)| {
			// A lookup path entry.
			if before.contains("://") { url } else { after }
		});
		reference(url).is_whole()
	})
}

/// The passwords, tokens and unknown parameters in the URLs of a text.
fn credentials(text: &str) -> Vec<String> {
	let mut result = Vec::new();
	for (at, _) in text.match_indices("://") {
		let rest = &text[at + 3..];
		let rest = &rest[..rest
			.find(|c: char| c.is_whitespace() || "'\"".contains(c))
			.unwrap_or(rest.len())];
		if let Some((user, _)) = rest.rsplit_once('@')
			&& user != "git"
		{
			// Alone, it can be a token.
			result.push(match user.split_once(':') {
				Some((_, password)) => password.to_owned(),
				None => user.to_owned(),
			});
		}
		if let Some((_, query)) = rest.split_once('?') {
			for part in query.split(['&', '#']) {
				match part.split_once('=') {
					Some((name, _)) if PARAMETERS.contains(&name) => {}
					Some((_, value)) => result.push(value.to_owned()),
					None => result.push(part.to_owned()),
				}
			}
		}
	}
	result.retain(|value| !value.is_empty());
	result
}

/// `text` with `%XX` replaced by what it stands for.
fn percent_decoded(text: &str) -> String {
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

/// The words of a text, in lower case.
fn words(text: &str) -> impl Iterator<Item = String> + '_ {
	text.split(|c: char| !c.is_alphanumeric())
		.filter(|word| !word.is_empty())
		.map(str::to_lowercase)
}

/// The letters and digits of a text, in lower case.
fn letters(text: &str) -> String {
	text.chars()
		.filter(|c| c.is_alphanumeric())
		.flat_map(char::to_lowercase)
		.collect()
}

struct Secret {
	name: String,
	/// The environment variable it is the value of.
	variable: Option<String>,
	/// The value, if it is the path of a file that exists. That is no secret
	/// in itself, and a path below it can be shown relative to it.
	path: Option<String>,
	letters: String,
	words: HashSet<String>,
}

/// Where a text of an evaluation comes from.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Origin {
	/// The command line, the configuration or the machine.
	Given,
	/// The evaluation, which can make it from any value it has read.
	Evaluated,
	/// A fetcher, which added revisions and hashes to what was asked for.
	Fetched,
}

/// The values that a report must not show.
#[derive(Default)]
pub(super) struct Secrets {
	secrets: Vec<Secret>,
	/// Whether the evaluation read anything that is not in its sources.
	tainted: bool,
	/// The words of the sources, once they are known. Until then the words
	/// that are looked for are collected.
	known: Option<HashSet<String>>,
	asked: RefCell<BTreeSet<String>>,
}

impl Secrets {
	/// The credentials in the URLs of these texts.
	pub(super) fn of_urls<'a>(texts: impl IntoIterator<Item = &'a str>) -> Self {
		let mut secrets = Self::default();
		for value in texts.into_iter().flat_map(credentials) {
			secrets.add("a URL", value.as_bytes());
		}
		secrets
	}

	/// Values that the evaluation can have read, by a name to show for them.
	pub(super) fn add(&mut self, name: impl Into<String>, value: &[u8]) {
		let text = String::from_utf8_lossy(value).into_owned();
		self.tainted |= !text.is_empty();
		let letters = letters(&text);
		if letters.is_empty() {
			return;
		}
		self.secrets.push(Secret {
			name: name.into(),
			variable: None,
			path: (text.starts_with('/')
				&& !text.contains(char::is_control)
				&& Path::new(&text).symlink_metadata().is_ok())
			.then(|| text.trim_end_matches('/').to_owned()),
			letters,
			words: words(&text)
				.filter(|word| word.chars().count() >= SHORT_WORD)
				.collect(),
		});
		self.sort();
	}

	/// The value of an environment variable, by a name to show for it.
	pub(super) fn add_variable(&mut self, variable: &str, name: String, value: &[u8]) {
		let mut only = Self::default();
		only.add(name, value);
		self.tainted |= only.tainted;
		for mut secret in only.secrets {
			secret.variable = Some(variable.to_owned());
			self.secrets.push(secret);
		}
		self.sort();
	}

	/// A path inside of another one is replaced first.
	fn sort(&mut self) {
		self.secrets
			.sort_by_key(|secret| std::cmp::Reverse(secret.path.as_ref().map_or(0, String::len)));
	}

	/// The evaluation read something whose contents are not known here.
	pub(super) fn taint(&mut self) {
		self.tainted = true;
	}

	/// The words that texts of the evaluation were made of, so far.
	pub(super) fn asked(&self) -> BTreeSet<String> {
		self.asked.take()
	}

	pub(super) fn learn(&mut self, known: HashSet<String>) {
		self.known = Some(known);
	}

	/// The name of an environment variable. The evaluation knew it before it
	/// had the value, so the name is not made of that one, only of others.
	pub(super) fn seal_variable(&self, name: &str) -> Shown {
		if let Some(why) = self.holds(name, Some(name)) {
			return Shown::withheld(why);
		}
		if self.tainted && !self.in_sources(name, Origin::Evaluated) {
			return Shown::withheld(NOT_IN_SOURCES);
		}
		Shown::whole(name)
	}

	/// Why `text` cannot be shown, if it holds a value of another variable
	/// than `except`.
	fn holds(&self, text: &str, except: Option<&str>) -> Option<String> {
		let decoded = percent_decoded(text);
		if decoded.contains(|c: char| c == char::REPLACEMENT_CHARACTER || c.is_control())
			&& !self.secrets.is_empty()
		{
			return Some("it has characters that a value can be hidden in".into());
		}
		let (all, words) = (letters(&decoded), words(&decoded).collect::<HashSet<_>>());
		self.secrets
			.iter()
			.filter(|secret| except.is_none() || secret.variable.as_deref() != except)
			.find(|secret| {
				words.contains(&secret.letters)
					|| secret.letters.chars().count() >= SHORT_VALUE
						&& all.contains(&secret.letters)
					|| secret.path.is_none() && !secret.words.is_disjoint(&words)
			})
			.map(|secret| format!("it can hold the value of {}", secret.name))
	}

	/// `shown`, unless a value can be in it.
	pub(super) fn seal(&self, shown: Shown, origin: Origin) -> Shown {
		let Shown {
			text: Some(text),
			why,
		} = shown
		else {
			return shown;
		};
		// The text around paths that are values, and their names.
		let mut pieces: Vec<(String, Option<&str>)> = vec![(text, None)];
		for secret in &self.secrets {
			let Some(path) = secret.path.as_ref().filter(|path| !path.is_empty()) else {
				continue;
			};
			pieces = pieces
				.into_iter()
				.flat_map(|(text, name)| {
					if name.is_some() {
						return vec![(text, name)];
					}
					let mut result = Vec::new();
					let mut rest = text.as_str();
					while let Some(at) =
						rest.match_indices(path.as_str())
							.map(|(at, _)| at)
							.find(|at| {
								let after = &rest[at + path.len()..];
								(after.is_empty() || after.starts_with(['/', '?', '#']))
									&& !rest[..*at].ends_with(|c: char| c.is_alphanumeric())
							}) {
						result.push((rest[..at].to_owned(), None));
						result.push((
							format!("<value of {}>", secret.name),
							Some(secret.name.as_str()),
						));
						rest = &rest[at + path.len()..];
					}
					result.push((rest.to_owned(), None));
					result
				})
				.collect();
		}
		for (text, name) in &pieces {
			if name.is_some() {
				continue;
			}
			if let Some(why) = self.holds(text, None) {
				return Shown::withheld(why);
			}
			if self.tainted && origin != Origin::Given && !self.in_sources(text, origin) {
				return Shown::withheld(NOT_IN_SOURCES);
			}
		}
		let replaced = pieces
			.iter()
			.find_map(|(_, name)| *name)
			.map(|name| format!("it holds the value of {name}"));
		Shown {
			text: Some(pieces.into_iter().map(|(text, _)| text).collect()),
			why: why.or(replaced),
		}
	}

	fn in_sources(&self, text: &str, origin: Origin) -> bool {
		let decoded = match origin {
			// Only the fetcher makes these.
			Origin::Fetched => without_versions(text),
			_ => percent_decoded(text),
		};
		let mut needed = words(&decoded).filter(|word| {
			origin != Origin::Fetched
				|| !(matches!(word.len(), 40 | 64) && word.chars().all(|c| c.is_ascii_hexdigit())
					|| word.len() == 32)
		});
		match &self.known {
			None => {
				self.asked.borrow_mut().extend(needed);
				true
			}
			Some(known) => needed.all(|word| known.contains(&word)),
		}
	}

	/// A message, which can quote anything: shown only if nothing was read
	/// that it could quote, and if its URLs are harmless.
	pub(super) fn message(&self, text: &str) -> Shown {
		if text.is_empty() {
			return Shown::whole(text);
		}
		if self.tainted {
			return Shown::withheld(
				"it can quote what the evaluation read; run the command itself to see it",
			);
		}
		self.plain(text)
	}

	/// A message of a command that read nothing secret but these values.
	pub(super) fn plain(&self, text: &str) -> Shown {
		if !plain_urls(text) {
			return Shown::withheld("it names a URL that can hold credentials");
		}
		let one_line = text.replace(|c: char| c.is_control(), " ");
		match self.holds(&one_line, None) {
			Some(why) => Shown::withheld(why),
			None => Shown::whole(text),
		}
	}

	/// A message or log whose lines are looked at one by one, when no values
	/// are known that it could hold.
	pub(super) fn plain_lines(text: &str) -> String {
		let none = Self::default();
		text.lines()
			.map(|line| match none.plain(line).why {
				Some(why) => format!("<left out: {why}>"),
				None => line.to_owned(),
			})
			.collect::<Vec<_>>()
			.join("\n")
	}

	/// Leave out each string of a report with a URL that can hold
	/// credentials, and each message that can hold a value.
	pub(super) fn seal_report(&self, report: &mut Value) {
		self.seal_field("", report);
	}

	fn seal_field(&self, name: &str, value: &mut Value) {
		match value {
			Value::String(text) => {
				let looked_at = text.replace(LEFT_OUT, &GAP.to_string());
				let why = if matches!(name, "error" | "reason" | "problems") {
					self.plain(&looked_at).why
				} else {
					(!plain_urls(&looked_at)).then(|| CREDENTIALS.to_owned())
				};
				if let Some(why) = why {
					*text = format!("<left out: {why}>");
				}
			}
			Value::Array(items) => items
				.iter_mut()
				.for_each(|item| self.seal_field(name, item)),
			Value::Object(fields) => fields
				.iter_mut()
				.for_each(|(name, field)| self.seal_field(name, field)),
			_ => {}
		}
	}
}

/// A reference without the parameters that the fetcher adds.
fn without_versions(text: &str) -> String {
	let Some((base, query)) = text.split_once('?') else {
		return percent_decoded(text);
	};
	let query: Vec<String> = query
		.split('&')
		.filter(|part| {
			![
				"narHash=",
				"lastModified=",
				"revCount=",
				"dirtyRev=",
				"dirtyShortRev=",
			]
			.iter()
			.any(|name| part.starts_with(name))
		})
		// The names are not made by an evaluation either.
		.map(|part| match part.split_once('=') {
			Some((name, value)) if PARAMETERS.contains(&name) => percent_decoded(value),
			_ => percent_decoded(part),
		})
		.collect();
	format!("{} {}", percent_decoded(base), query.join(" "))
}

/// Those of `asked` that are words of `text`.
pub(super) fn find_words(text: &str, asked: &mut BTreeSet<String>, known: &mut HashSet<String>) {
	for word in words(text) {
		if let Some(word) = asked.take(&word) {
			known.insert(word);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn shown(text: &str) -> String {
		reference(text).text().to_owned()
	}

	#[test]
	fn references_are_shown_without_credentials() {
		for whole in [
			"https://example.org/a/b.tar.gz",
			"https://example.org:8080/b?ref=main&rev=0123#x86_64-linux.\"a.b\"",
			"https://example.org/@scope/b",
			"git+ssh://git@example.org/a?dir=b",
			"git+file:///srv/a",
			"github:NixOS/nixpkgs/nixos-26.05",
			"nixpkgs#hello",
			"/srv/me@here/x",
			"http://[::1]:80/x",
		] {
			assert_eq!(reference(whole), Shown::whole(whole));
		}
		for (text, expected) in [
			("https://me:pw@h/x", "https://h/x"),
			("https://token@h/x", "https://h/x"),
			(
				"https://h/x?token=abc&ref=a",
				"https://h/x?token=<left out>&ref=a",
			),
			("https://h/x?YWJj=", "https://h/x?<left out>"),
			("https://h/x?ref=a:b@c", "https://h/x?ref=<left out>"),
			("https://h/x#access_token=abc", "https://h/x#<left out>"),
		] {
			assert_eq!(shown(text), expected);
			assert!(!reference(text).is_whole());
		}
		// These cannot be taken apart as they were meant.
		for text in [
			"https://me:p/w@h/x",
			// This could be a port, too.
			"https://me:12/w@h/x",
			"me:pw@h:/x",
			"https://me:p w@h/x",
		] {
			assert_eq!(shown(text), LEFT_OUT, "{text}");
		}
	}

	#[test]
	fn torn_lookup_path_entries_are_left_out() {
		let show = |list: &[&str]| -> Vec<String> {
			let list: Vec<String> = list.iter().map(|text| (*text).to_owned()).collect();
			entries(&list)
				.iter()
				.map(|shown| shown.text().to_owned())
				.collect()
		};
		// `x=http://me:pw@h/x` and one whose password starts with a slash.
		assert_eq!(show(&["x=http://me", "pw@h/x"]), [LEFT_OUT, LEFT_OUT]);
		assert_eq!(
			show(&["x=http://me", "/pw@h/x", "a=/b"]),
			[LEFT_OUT, LEFT_OUT, "a=/b"]
		);
		assert_eq!(
			show(&["x=http://h/x?a=b", "/c", "/d"]),
			["x=http://h/x?a=<left out>", LEFT_OUT, LEFT_OUT]
		);
		assert_eq!(
			show(&[
				"nixpkgs=/a",
				"/b",
				"n=flake:nixpkgs",
				"https://h/x.tar.gz",
				"pw"
			]),
			[
				"nixpkgs=/a",
				"/b",
				"n=flake:nixpkgs",
				"https://h/x.tar.gz",
				LEFT_OUT
			]
		);
	}

	fn secrets(value: &[u8]) -> Secrets {
		let mut secrets = Secrets::default();
		secrets.add("$PW", value);
		secrets.learn(["srv", "x", "pw", "prod"].map(str::to_owned).into());
		secrets
	}

	#[test]
	fn a_variable_is_named_though_its_value_is_like_its_name() {
		let mut secrets = Secrets::default();
		secrets.add_variable("MY_TOKEN", "$MY_TOKEN".into(), b"my-token-1");
		secrets.add_variable("KIND", "$KIND".into(), b"DEPLOY_KEY");
		secrets.learn(["my", "token", "kind"].map(str::to_owned).into());
		assert_eq!(secrets.seal_variable("MY_TOKEN"), Shown::whole("MY_TOKEN"));
		assert_eq!(secrets.seal_variable("KIND"), Shown::whole("KIND"));
		// Names that were made of the value of another one, or of something.
		assert!(!secrets.seal_variable("DEPLOY_KEY").is_whole());
		assert!(!secrets.seal_variable("OTHER_TOKEN").is_whole());
		assert!(!secrets.seal_variable("unknown").is_whole());
		// Elsewhere the value is looked for in every text.
		let path = Shown::whole("/srv/my-token-1");
		assert!(!secrets.seal(path, Origin::Given).is_whole());
	}

	#[test]
	fn a_text_that_can_hold_a_value_is_left_out() {
		let value = b"correct horse+battery/\"staple\"";
		let secrets = secrets(value);
		let seal = |text: &str| secrets.seal(Shown::whole(text), Origin::Evaluated);
		assert_eq!(seal("/srv/x"), Shown::whole("/srv/x"));
		for text in [
			"/srv/correct horse+battery/\"staple\"/x",
			"/srv/correct%20horse%2Bbattery%2F%22staple%22",
			"/srv/CORRECT-HORSE",
			"/srv/battery",
			// A hash, or anything else that was made of it.
			"/srv/5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
			"/srv/corr",
		] {
			assert!(!seal(text).is_whole(), "{text}");
			assert_eq!(seal(text).text(), LEFT_OUT);
		}
		assert!(secrets.message("anything").text.is_none());
		// A value that is not UTF-8, and one of several lines.
		let secrets = self::secrets(b"\xff\xfeabc");
		let text = String::from_utf8_lossy(b"/srv/\xff\xfe").into_owned();
		assert!(!secrets.seal(Shown::whole(text), Origin::Given).is_whole());
		let secrets = self::secrets(b"BEGIN\nMIIEvQ\nEND");
		assert!(
			!secrets
				.plain("bad\n    BEGIN\n    MIIEvQ\n    END")
				.is_whole()
		);
		assert!(secrets.plain("nothing of it").is_whole());
	}

	#[test]
	fn paths_are_shown_relative_to_a_value_that_is_a_path() {
		let secrets = secrets(b"/tmp");
		let shown = secrets.seal(Shown::whole("/tmp/srv/x"), Origin::Evaluated);
		assert_eq!(shown.text(), "<value of $PW>/srv/x");
		assert!(!shown.is_whole());
		let other = secrets.seal(Shown::whole("/tmpsrv/x"), Origin::Evaluated);
		assert_eq!(other.text(), LEFT_OUT);
	}

	#[test]
	fn credentials_are_left_out_of_reports() {
		let mut secrets = Secrets::default();
		let source = "{ inputs.a.url = \"git+https://me:hunter2@h/a?token=t0ken&ref=main\"; }";
		for value in credentials(source) {
			secrets.add("a URL", value.as_bytes());
		}
		let mut report = json!({
			"plain": "see 'https://h/a?ref=main'.",
			"error": ["fetching https://x:y@h/a", "the password hunter2", "T0KEN was refused", 1],
			"from": reference("https://me:hunter2@h/a?token=t0ken&ref=main").text(),
		});
		secrets.seal_report(&mut report);
		assert_eq!(report["plain"], "see 'https://h/a?ref=main'.");
		assert_eq!(report["from"], "https://h/a?token=<left out>&ref=main");
		for index in 0..3 {
			assert!(
				report["error"][index]
					.as_str()
					.unwrap()
					.starts_with("<left out"),
				"{report}"
			);
		}
	}
}
