//! What a report may show.
//!
//! The rule: a text goes into a report only if it is known where it comes
//! from, and that nothing from there is a secret. Everything else is left out
//! as a whole, with the reason. A text is never searched for a secret to
//! blank, because an evaluation can cut, encode or hash one first.
//!
//! What an evaluation makes is known to be harmless in two ways:
//!
//! - By the order of events. The evaluator is asked for every use as it
//!   happens, so what it asks for before it got anything from outside is made
//!   of the sources alone. "Anything from outside" is all but a short list in
//!   `ambient::harmless`: Nix code of the project that was imported, whether a
//!   file exists and of what type it is, a variable that is not set. A copy
//!   and a fetch, also a locked one, are from outside, and so is every file of
//!   the store that is not a copy of the project. Code and arguments on the
//!   command line are from outside from the start.
//! - By its text, after that. The whole text is a literal of the project's
//!   Nix code, or two of them that make a path. In code of others and on the
//!   command line, only what names something counts: a path, a `<name>`, the
//!   argument of `getEnv`. A few names that Nixpkgs always asks for are known
//!   to [`super::known`]. A text that is also a piece of a value or of a small
//!   file that was read is left out nevertheless.
//!
//! Where texts enter a report, and what lets them in:
//!
//! | Text | Shown |
//! | --- | --- |
//! | names of variables, paths, lookups, references of an evaluation | by the rule above, [`Origin::Clean`] or [`Origin::Evaluated`] |
//! | messages: errors, traces, warnings, logs of builds and fetchers | only if nothing came from outside at all, [`Secrets::message`] |
//! | words of the command | flags, paths and names; values and code never |
//! | lookup path, registries, settings | as they are configured, references without credentials, [`Origin::Given`] |
//! | where a link or a lookup leads | if the link or the lookup is shown |
//! | what a fetch led to | if the request is shown, with the revision that the fetcher added, [`fetched`] |
//! | hashes of contents, store paths made of them | not, as a small file can be guessed from its hash; with a key, as a keyed digest |
//! | release and revision of a Nixpkgs tree | if they have the form of one |
//! | values of variables, contents of files | never; with a key, as a keyed digest |
//! | settings that are not listed | their names, which noxi knows; with a key, a keyed digest of the value |
//! | what else an evaluation did, see `ambient::Run::evidence` | never; with a key, one keyed digest for all of a kind |
//!
//! `inputs duplicates`, `inputs releases` and `outputs` show messages of
//! evaluations too, since these say why something cannot be done. They leave
//! them out if the evaluation is impure or if a URL of the flake has
//! credentials. A pure evaluation can still quote its locked inputs, and
//! `docs/flakes.md` says so.
//!
//! The raw texts are in temporary files too: the record of an evaluation and
//! the copy of a flake. Both are in a directory that only the user can enter,
//! see [`super::scratch`].
//!
//! Not covered: a project that has a secret in its own code, and code that is
//! written to give one away by which of its literals it uses.
use std::collections::HashSet;
use std::path::Path;

use nix_compat::store_path::store_dir;
use serde_json::{Value, json};

use super::known::{Known, percent_decoded};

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
pub(super) const PARAMETERS: &[&str] = &[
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

/// Parameters of store addresses that say where a store is.
const STORE_PARAMETERS: &[&str] = &[
	"log",
	"read-only",
	"real",
	"root",
	"state",
	"store",
	"trusted",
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

const NOT_IN_SOURCES: &str =
	"the evaluation can have made it of something that is not in the sources";

pub(super) const CONTENT_HASH: &str =
	"it has a hash of the contents, from which small contents can be guessed";

/// Why a message is left out once something came from outside.
pub(super) const QUOTES: &str =
	"it can quote what the evaluation read; run the command itself to see it";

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
	let shown = if value.starts_with("//") {
		// What `git+https://` leaves of an address.
		Shown::withheld(CREDENTIALS)
	} else if value.starts_with(['/', '~'])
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

/// The entries of a lookup path, which was split at its colons, also at
/// those of a URL. A password can have any character, so nothing after a URL
/// is shown until it is certain that the URL has ended.
pub(super) fn entries(texts: &[String]) -> Vec<Shown> {
	#[derive(PartialEq)]
	enum Open {
		No,
		/// Up to the last `@`, which ends the password.
		User,
		/// A parameter can go on in all that follows.
		Query,
	}
	let last_user = texts.iter().rposition(|text| text.contains('@'));
	let mut open = Open::No;
	texts
		.iter()
		.enumerate()
		.map(|(index, text)| {
			let (prefixed, value) = match text.split_once('=') {
				Some((prefix, value)) => (only(prefix, "._/+-"), value),
				None => (false, text.as_str()),
			};
			let path = value.starts_with(['/', '~', '.']) && !value.starts_with("//");
			if open == Open::No && !path && last_user.is_some_and(|last| last > index) {
				open = Open::User;
			}
			match open {
				Open::No => {}
				Open::User if prefixed && path && last_user.is_none_or(|last| last < index) => {
					open = Open::No;
				}
				_ => return Shown::withheld(CREDENTIALS),
			}
			let shown = entry(text);
			if !path && !shown.is_whole() {
				open = if value.contains(['?', '#']) {
					Open::Query
				} else {
					Open::User
				};
			}
			shown
		})
		.collect()
}

/// Whether a word of a message has no parameter whose meaning is not known.
/// Addresses of stores and flakes have some without being URLs, such as
/// `local?root=/r&x=TOKEN` or `github:o/r?x=TOKEN`.
fn plain_parameters(word: &str) -> bool {
	let Some((address, query)) = word.split_once('?') else {
		return true;
	};
	if address.is_empty() {
		return true;
	}
	let certain = address.contains([':', '/'])
		|| ["auto", "daemon", "dummy", "local", "unix"].contains(&address);
	let query = query.split_once('#').map_or(query, |(query, _)| query);
	query.split('&').all(|part| match part.split_once('=') {
		Some((name, value)) if !name.is_empty() && only(name, "_-") => {
			(PARAMETERS.contains(&name) || STORE_PARAMETERS.contains(&name)) && !value.contains('@')
				|| value.chars().eq([GAP])
		}
		// Otherwise it can be code, such as `a?b`.
		_ => part.is_empty() || !certain,
	})
}

/// Whether each URL in a message is one that [`reference`] shows whole, and
/// each other address has only known parameters.
fn plain_urls(text: &str) -> bool {
	let lower = text.to_ascii_lowercase();
	if lower.contains("%3a%2f%2f") {
		return false;
	}
	let ends = |c: char| c.is_whitespace() || "'\"`«»<>()".contains(c);
	if !text
		.split(ends)
		.filter(|word| !word.contains("://"))
		.all(plain_parameters)
	{
		return false;
	}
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

/// Where a text comes from.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Origin {
	/// The command line, the configuration or the machine.
	Given,
	/// The evaluation, before anything came in that is not in its sources.
	Clean,
	/// The evaluation, which can make it from any value it has read.
	Evaluated,
}

/// What a text of an evaluation is, which says how its parts are looked up.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
	Path,
	Lookup,
	Reference,
	Entry,
}

/// The values that a report must not show.
#[derive(Default)]
pub(super) struct Secrets {
	secrets: Vec<Secret>,
	/// Why messages are left out: what they could quote.
	quotes: Option<String>,
	known: Known,
}

/// The strings of some code or of a JSON file.
pub(super) fn strings(text: &str) -> Vec<String> {
	fn visit(value: Value, result: &mut Vec<String>) {
		match value {
			Value::String(text) => result.push(text),
			Value::Array(items) => items.into_iter().for_each(|item| visit(item, result)),
			Value::Object(fields) => fields.into_values().for_each(|field| visit(field, result)),
			_ => {}
		}
	}
	let mut result = Vec::new();
	match serde_json::from_str(text) {
		Ok(value) => visit(value, &mut result),
		Err(_) => super::known::literals(text, &mut result),
	}
	result
}

impl Secrets {
	/// The credentials in these references. A string of another kind has none
	/// if it does not look like a URL or reference.
	pub(super) fn of_references<'a>(texts: impl IntoIterator<Item = &'a str>) -> Self {
		let mut secrets = Self::default();
		for text in texts {
			let found = credentials(text);
			let odd = text.contains('@')
				&& text.contains(':')
				&& !text.contains(char::is_whitespace)
				&& !reference(text).is_whole();
			if odd || !found.is_empty() {
				secrets.quote("it can quote the credentials of a URL");
			}
			if odd && found.is_empty() {
				// What is not an address can be anything.
				let rest = text.split_once(':').map_or(text, |(_, rest)| rest);
				secrets.add("a URL", rest.as_bytes());
			}
			for value in found {
				secrets.add("a URL", value.as_bytes());
			}
		}
		secrets
	}

	pub(super) fn with(known: Known) -> Self {
		Self {
			known,
			..Self::default()
		}
	}

	/// Messages can quote something that is not to be shown.
	pub(super) fn quote(&mut self, why: &str) {
		self.quotes.get_or_insert_with(|| why.to_owned());
	}

	/// Values that the evaluation can have read, by a name to show for them.
	pub(super) fn add(&mut self, name: impl Into<String>, value: &[u8]) {
		let text = String::from_utf8_lossy(value).into_owned();
		if !text.is_empty() {
			self.quote(QUOTES);
		}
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
		if let Some(why) = &only.quotes {
			self.quote(why);
		}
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

	/// The name of an environment variable. The evaluation knew it before it
	/// had the value, so the name is not made of that one, only of others.
	pub(super) fn seal_variable(&self, name: &str, origin: Origin) -> Shown {
		if origin == Origin::Clean {
			return Shown::whole(name);
		}
		if !self.known.variable(name) {
			return Shown::withheld(NOT_IN_SOURCES);
		}
		match self.holds(name, Some(name)) {
			Some(why) => Shown::withheld(why),
			None => Shown::whole(name),
		}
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

	/// The text around paths that are values, and the names of those values.
	fn pieces(&self, text: &str) -> Vec<(String, Option<&str>)> {
		let mut pieces: Vec<(String, Option<&str>)> = vec![(text.to_owned(), None)];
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
		pieces
	}

	/// `shown` stands for `raw`, unless a value can be in that.
	pub(super) fn seal(&self, shown: Shown, raw: &str, kind: Kind, origin: Origin) -> Shown {
		if origin == Origin::Clean {
			return shown;
		}
		let Shown {
			text: Some(text),
			why,
		} = shown
		else {
			return shown;
		};
		let pieces = self.pieces(&text);
		if origin == Origin::Evaluated {
			let known = match kind {
				Kind::Path => {
					self.known.path(raw)
						// After the value of a variable, a literal.
						|| pieces.len() > 1
							&& pieces
								.iter()
								.all(|(text, name)| name.is_some() || self.known.below(text))
				}
				Kind::Lookup => self.known.lookup(raw),
				Kind::Reference => self.known.reference(raw),
				Kind::Entry => self.known.entry(raw),
			};
			if !known {
				return Shown::withheld(NOT_IN_SOURCES);
			}
		}
		for (text, name) in &pieces {
			if name.is_none()
				&& let Some(why) = self.holds(text, None)
			{
				return Shown::withheld(why);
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

	/// The directory above a path that is not known, if that is.
	pub(super) fn above<'p>(&self, raw: &'p str) -> Option<&'p str> {
		self.known
			.above(raw)
			.filter(|above| self.holds(above, None).is_none())
	}

	pub(super) fn known(&self) -> &Known {
		&self.known
	}

	/// A message, which can quote anything: shown only if there was nothing
	/// that it could quote, and if its URLs are harmless.
	pub(super) fn message(&self, text: &str) -> Shown {
		match &self.quotes {
			Some(why) if !text.is_empty() => Shown::withheld(why.as_str()),
			_ => self.plain(text),
		}
	}

	/// A message of a command that read nothing secret but these values.
	fn plain(&self, text: &str) -> Shown {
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
					self.message(&looked_at).why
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

/// What a fetch of `asked` led to: an address, or a path of the store. Only
/// what the fetcher is known to add is shown, and hashes of the contents only
/// if those are `public`.
pub(super) fn fetched(asked: &str, result: &str, public: bool) -> Shown {
	if let Some(path) = result.strip_prefix(store_dir()) {
		return if public {
			Shown::whole(result)
		} else if path.starts_with('/') {
			Shown::part(format!("{}/{LEFT_OUT}", store_dir()), CONTENT_HASH)
		} else {
			Shown::withheld(NOT_IN_SOURCES)
		};
	}
	let hexadecimal = |text: &str, lengths: &[usize]| {
		lengths.contains(&text.len()) && text.bytes().all(|c| c.is_ascii_hexdigit())
	};
	let digits = |text: &str| !text.is_empty() && text.bytes().all(|c| c.is_ascii_digit());
	let split = |text: &str| -> (String, Vec<String>) {
		let (base, query) = text.split_once('?').unwrap_or((text, ""));
		let parts = query.split('&').filter(|part| !part.is_empty());
		(base.to_owned(), parts.map(str::to_owned).collect())
	};
	let ((asked, before), (base, parts)) = (split(asked), split(result));
	// `github:owner/name/branch` becomes `github:owner/name/revision`.
	let repository = |text: &str| -> Option<(String, String)> {
		let (scheme, names) = text.split_once(':')?;
		let names: Vec<&str> = names.split('/').collect();
		(["github", "gitlab", "sourcehut"].contains(&scheme) && names.len() >= 2).then(|| {
			(
				format!("{scheme}:{}/{}", names[0], names[1]),
				names[2..].join("/"),
			)
		})
	};
	let forge = repository(&asked)
		.zip(repository(&base))
		.is_some_and(|(asked, base)| asked.0 == base.0 && hexadecimal(&base.1, &[40, 64]));
	if !(base == asked || forge || base.starts_with("https://releases.nixos.org/")) {
		return Shown::withheld("it is an address that the server gave");
	}
	let revision = forge || parts.iter().any(|part| part.starts_with("rev="));
	let mut why = None;
	let mut kept = Vec::new();
	for part in parts {
		let (name, value) = part.split_once('=').unwrap_or((&part, ""));
		let value = percent_decoded(value);
		let hash = matches!(name, "narHash" | "treeHash");
		let harmless = match name {
			_ if hash => public,
			_ if before.contains(&part) => true,
			"rev" => hexadecimal(&value, &[40, 64]),
			"dirtyRev" => hexadecimal(value.trim_end_matches("-dirty"), &[40, 64]),
			"dirtyShortRev" => hexadecimal(value.trim_end_matches("-dirty"), &[7, 12]),
			"lastModified" | "revCount" => digits(&value),
			"ref" => ["HEAD", "main", "master"]
				.contains(&value.strip_prefix("refs/heads/").unwrap_or(&value)),
			_ => false,
		};
		if harmless {
			kept.push(part);
		} else if !(hash && revision) {
			// With a revision, the hash says nothing more.
			why.get_or_insert(if hash { CONTENT_HASH } else { NOT_IN_SOURCES });
			kept.push(if PARAMETERS.contains(&name) {
				format!("{name}={GAP}")
			} else {
				GAP.to_string()
			});
		}
	}
	let mut text = base;
	if !kept.is_empty() {
		text = format!("{text}?{}", kept.join("&"));
	}
	let shown = reference(&text);
	Shown {
		text: shown.text.map(|text| text.replace(GAP, LEFT_OUT)),
		why: shown.why.or(why.map(str::to_owned)),
	}
}

#[cfg(test)]
mod tests {
	use super::super::known::Code;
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
	fn a_message_with_an_odd_parameter_is_left_out() {
		for plain in [
			"opening 'local?root=/r&read-only=true': no such file",
			"in github:o/r/v1?narHash=sha256-A= and path:/x?lastModified=1&rev=a",
			"attribute 'a' missing in a ? b, a?b, what? and (?:x)",
			"what https://h/x?ref=a says",
		] {
			assert!(plain_urls(plain), "{plain}");
		}
		for odd in [
			"unsupported store parameter 'trusted=1' in 'local?root=/r&trusted=1&x=TOKEN'",
			"path '/p/github:o/r?token=TOKEN' does not exist",
			"cannot open local?TOKEN",
			"in daemon?a=TOKEN#x",
			"in local?root=TOKEN@h",
		] {
			assert!(!plain_urls(odd), "{odd}");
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
		// Passwords that look like entries: `k=v:/pw`, `k=/v:pw`, and one with
		// an `@`; and a scheme that is torn off.
		for torn in [
			["x=http://me", "k=v", "/pw@h/x"],
			["x=http://me", "k=/v", "pw@h/x"],
			["x=http://me", "/a@b", "k=/pw@h/x"],
			["x=flake:git+https", "//me", "/pw@h/x"],
			["x=git+https", "//me", "pw@h/x"],
		] {
			assert_eq!(show(&torn), [LEFT_OUT; 3], "{torn:?}");
		}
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

	/// Secrets with a value, and with code that has these literals.
	fn secrets(value: &[u8], literals: &[&str]) -> Secrets {
		let known = Known::new(None, Vec::new());
		known.learn(
			&json!(literals).to_string().replace(',', " "),
			Code::Own,
			Path::new("/"),
		);
		let mut secrets = Secrets::with(known);
		secrets.add("$PW", value);
		secrets
	}

	#[test]
	fn a_variable_is_named_though_its_value_is_like_its_name() {
		let mut secrets = secrets(b"", &["MY_TOKEN", "KIND", "DEPLOY_KEY"]);
		secrets.add_variable("MY_TOKEN", "$MY_TOKEN".into(), b"my-token-1");
		secrets.add_variable("KIND", "$KIND".into(), b"DEPLOY_KEY");
		let seal = |name: &str, origin| secrets.seal_variable(name, origin).is_whole();
		assert!(seal("MY_TOKEN", Origin::Evaluated) && seal("KIND", Origin::Evaluated));
		// Names that can be made of the value of another one, or of something.
		for name in ["DEPLOY_KEY", "OTHER_TOKEN", "unknown"] {
			assert!(!seal(name, Origin::Evaluated), "{name}");
			assert!(seal(name, Origin::Clean), "{name}");
		}
		// Elsewhere the value is looked for in every text.
		let path = "/srv/my-token-1";
		assert!(
			!secrets
				.seal(Shown::whole(path), path, Kind::Path, Origin::Given)
				.is_whole()
		);
	}

	#[test]
	fn a_text_that_can_hold_a_value_is_left_out() {
		let value = b"correct horse+battery/\"staple\"";
		let known = ["/srv/x", "/srv/battery", "/srv/CORRECT-HORSE"];
		let secrets = secrets(value, &known);
		let seal =
			|text: &str| secrets.seal(Shown::whole(text), text, Kind::Path, Origin::Evaluated);
		assert_eq!(seal("/srv/x"), Shown::whole("/srv/x"));
		for text in [
			"/srv/correct horse+battery/\"staple\"/x",
			"/srv/correct%20horse%2Bbattery%2F%22staple%22",
			// The code has these, but the value is in them all the same.
			"/srv/CORRECT-HORSE",
			"/srv/battery",
			// A hash, or anything else that was made of it.
			"/srv/5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
			"/srv/corr",
		] {
			assert_eq!(seal(text).text(), LEFT_OUT, "{text}");
			assert!(!seal(text).is_whole());
		}
		assert!(secrets.message("anything").text.is_none());
		// A value that is not UTF-8, and one of several lines.
		let secrets = self::secrets(b"\xff\xfeabc", &[]);
		let text = String::from_utf8_lossy(b"/srv/\xff\xfe").into_owned();
		assert!(
			!secrets
				.seal(Shown::whole(&*text), &text, Kind::Path, Origin::Given)
				.is_whole()
		);
		let secrets = self::secrets(b"BEGIN\nMIIEvQ\nEND", &[]);
		assert!(
			!secrets
				.plain("bad\n    BEGIN\n    MIIEvQ\n    END")
				.is_whole()
		);
		assert!(secrets.plain("nothing of it").is_whole());
	}

	#[test]
	fn paths_are_shown_relative_to_a_value_that_is_a_path() {
		let secrets = secrets(b"/tmp", &["/srv/x"]);
		let seal =
			|text: &str| secrets.seal(Shown::whole(text), text, Kind::Path, Origin::Evaluated);
		assert_eq!(seal("/tmp/srv/x").text(), "<value of $PW>/srv/x");
		assert!(!seal("/tmp/srv/x").is_whole());
		assert_eq!(seal("/tmpsrv/x").text(), LEFT_OUT);
	}

	#[test]
	fn a_fetch_shows_what_the_fetcher_added() {
		let rev = "0123456789abcdef0123456789abcdef01234567";
		let see = |asked: &str, result: &str| fetched(asked, result, false).text().to_owned();
		assert_eq!(
			see(
				"git+file:///a?ref=main",
				&format!("git+file:///a?lastModified=1&narHash=sha256-AA=&ref=main&rev={rev}")
			),
			format!("git+file:///a?lastModified=1&ref=main&rev={rev}")
		);
		assert_eq!(
			see("github:a/b/main", &format!("github:a/b/{rev}")),
			format!("github:a/b/{rev}")
		);
		// Nothing else tells what it was, so its place is held.
		assert_eq!(
			see("path:/a", "path:/a?narHash=sha256-AA="),
			"path:/a?narHash=<left out>"
		);
		assert_eq!(
			fetched("path:/a", "path:/a?narHash=sha256-AA=", true).text(),
			"path:/a?narHash=sha256-AA="
		);
		// A branch that was not asked for, and an address the server chose.
		assert_eq!(
			see("git+file:///a", "git+file:///a?ref=tok3n"),
			"git+file:///a?ref=<left out>"
		);
		assert_eq!(see("https://h/a", "https://h/tok3n"), LEFT_OUT);
		assert_eq!(
			see("https://h/a", "/nix/store/x-tok3n"),
			"/nix/store/<left out>"
		);
	}

	#[test]
	fn a_reference_that_is_not_shown_whole_leaves_messages_out() {
		for reference in [
			"github:a/PWLEAK@x",
			"https://me:PWLEAK@h/x",
			"https://h/x?t=PWLEAK",
		] {
			let secrets = Secrets::of_references([reference]);
			assert!(
				!secrets.message("'PWLEAK@x' is no name").is_whole(),
				"{reference}"
			);
		}
		let secrets = Secrets::of_references(["github:NixOS/nixpkgs", "a text: with an @ sign"]);
		assert!(secrets.message("not found").is_whole());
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
