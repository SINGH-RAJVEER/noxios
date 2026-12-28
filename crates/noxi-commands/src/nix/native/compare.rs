//! `noxi inputs compare`: what two reports of `noxi inputs ambient` say about
//! the same command. Two inputs are only called the same if both reports have
//! something of each that settles it.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::process::ExitCode;

use serde_json::{Map, Value, json};

use super::super::command_store::print_json;
use super::ambient::{SETTINGS, VERSION};
use super::{Arguments, plural, seal, trial};
use crate::cli::Failure;

pub(super) const USAGE: &str = "Usage: noxi inputs compare [--json] A.json B.json

Compare two reports of `noxi inputs ambient --json`, made on two machines or
at two times, and name each ambient input that differs, that only one of them
used, or that cannot be compared. The command, the version of noxi, the store
directory and the settings are compared too.

What settles that an input is the same: the NAR hash and the path below it for
a lookup in the store, the built-in file for <nix/...>, the keyed digest of
everything that was read of a lookup or file outside the store, of the project
and of other store paths, and of a value, and the contents or the revision of
a fetch, also for a registry entry. The revision that a Nixpkgs tree states is
only shown, since a changed tree keeps it. Without the same --key-file for both
reports, values, files, places and texts that were left out are not comparable,
so \"no differences\" (exit status 0) needs it.

The exit status is 0 if everything was compared and nothing differs, 1 if
something differs, and 2 if nothing that could be compared differs but
something could not be compared, or a command failed and its report is
incomplete. --json lists what was the same and by what, and what no report
covers.";

/// What two reports that agree say nothing about.
const NOT_COMPARED: &[&str] = &[
	"what the command prints besides the result of the evaluation, such as progress and warnings",
];

/// The kinds of uses, and whether one name can be there several times.
const KINDS: &[(&str, bool)] = &[
	("builtin", false),
	("env", false),
	("fetch", true),
	("file", false),
	("lookup", true),
	("registry", true),
	("unknown", true),
];

/// What a comparison of one thing came to.
#[derive(Clone, Debug, PartialEq)]
enum Verdict {
	/// By what it is known.
	Same(&'static str),
	Differs(String, String),
	Unknown(String),
}

use Verdict::{Differs, Same, Unknown};

/// Reads a report without believing anything about it.
struct Check {
	keyed: bool,
}

type Checked<T> = Result<T, String>;

impl Check {
	fn object<'v>(&self, what: &str, value: &'v Value) -> Checked<&'v Map<String, Value>> {
		value
			.as_object()
			.ok_or_else(|| format!("{what} is not an object"))
	}

	fn field<'v>(
		&self,
		what: &str,
		fields: &'v Map<String, Value>,
		name: &str,
	) -> Checked<&'v Value> {
		fields
			.get(name)
			.ok_or_else(|| format!("{what} has no field '{name}'"))
	}

	fn digest(&self, what: &str, value: &Value) -> Checked<()> {
		match value {
			Value::Null => Ok(()),
			Value::String(text)
				if text.strip_prefix("hmac-sha256:").is_some_and(|digits| {
					digits.len() == 64
						&& digits
							.bytes()
							.all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
				}) =>
			{
				if self.keyed {
					Ok(())
				} else {
					Err(format!("{what} has a digest, but the report has no key"))
				}
			}
			_ => Err(format!("{what} has a digest of an unknown form")),
		}
	}

	/// A text, whole or with something left out.
	fn text(&self, what: &str, value: &Value) -> Checked<()> {
		match value {
			Value::String(_) => Ok(()),
			Value::Object(fields) => {
				if !matches!(
					self.field(what, fields, "shown")?,
					Value::Null | Value::String(_)
				) || !self.field(what, fields, "withheld")?.is_string()
				{
					return Err(format!("{what} is not a text"));
				}
				self.digest(what, self.field(what, fields, "digest")?)
			}
			_ => Err(format!("{what} is not a text")),
		}
	}

	fn texts(&self, what: &str, value: &Value) -> Checked<()> {
		value
			.as_array()
			.ok_or_else(|| format!("{what} is not a list"))?
			.iter()
			.try_for_each(|item| self.text(what, item))
	}

	fn one_of(&self, what: &str, value: &Value, known: &[&str]) -> Checked<()> {
		match value.as_str() {
			Some(text) if known.contains(&text) => Ok(()),
			_ => Err(format!("{what} is {value}, which is not known")),
		}
	}

	fn entry(&self, entry: &Value) -> Checked<()> {
		let fields = self.object("a use", entry)?;
		let kind = self.field("a use", fields, "kind")?;
		self.one_of(
			"the kind of a use",
			kind,
			&KINDS.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
		)?;
		let kind = kind.as_str().unwrap_or("");
		let name = self.field("a use", fields, "name")?;
		self.text("the name of a use", name)?;
		let what = format!("{kind} {}", seal::text(name));
		let field = |name: &str| self.field(&what, fields, name);
		let bool_field = |name: &str| {
			field(name)?
				.as_bool()
				.ok_or_else(|| format!("the field '{name}' of {what} is not true or false"))
		};
		match kind {
			"lookup" => {
				let (result, resolved, contents) =
					(field("result")?, field("resolved")?, field("contents")?);
				self.one_of(
					&format!("the result of {what}"),
					result,
					&["found", "missing", "failed"],
				)?;
				if result != "found" {
					return if resolved.is_null() && contents.is_null() {
						Ok(())
					} else {
						Err(format!("{what} was not found, but has a result"))
					};
				}
				self.text(&what, resolved)?;
				let contents = self.object(&format!("the contents of {what}"), contents)?;
				let of =
					|name: &str| self.field(&format!("the contents of {what}"), contents, name);
				let kind = of("kind")?;
				self.one_of(
					&format!("where {what} is"),
					kind,
					&["built in", "store", "outside"],
				)?;
				match kind.as_str() {
					Some("built in") => hash(&what, of("sha256")?, ""),
					Some("store") if !contents.contains_key("digest") => {
						if !of("below")?.is_string() {
							return Err(format!("{what} has no path below its store path"));
						}
						match of("narHash")? {
							Value::Null => Ok(()),
							value => hash(&what, value, "sha256:"),
						}
					}
					_ => self.digest(&what, of("digest")?),
				}
			}
			"env" => {
				let set = bool_field("set")?;
				let digest = field("digest")?;
				self.digest(&what, digest)?;
				let value = fields.get("value").unwrap_or(&Value::Null);
				if !matches!(value, Value::Null | Value::String(_)) {
					return Err(format!("the value of {what} is not a text"));
				}
				if !set && (!digest.is_null() || !value.is_null()) {
					return Err(format!("{what} is unset, but has a value"));
				}
				Ok(())
			}
			"builtin" if *name == "nixPath" => self.texts(&what, field("resolved")?),
			"builtin" => self.text(&what, field("resolved")?),
			"registry" => {
				self.text(&what, field("resolved")?)?;
				let dir = field("dir")?;
				if !dir.is_null() {
					self.text(&what, dir)?;
				}
				match field("fetched")? {
					Value::Null => Ok(()),
					value => self.fetched(&what, value),
				}
			}
			"unknown" => Ok(()),
			"fetch" => {
				bool_field("pinned")?;
				self.fetched(&what, field("fetched")?)?;
				match field("resolved")? {
					Value::Null => Ok(()),
					value => self.text(&what, value),
				}
			}
			_ => {
				let ops = self.object(&format!("the uses of {what}"), field("ops")?)?;
				if ops.is_empty() {
					return Err(format!("{what} was not used"));
				}
				for seen in ops.values() {
					let seen = self.object(&what, seen)?;
					if !self.field(&what, seen, "state")?.is_string() {
						return Err(format!("{what} has no state"));
					}
					self.digest(&what, self.field(&what, seen, "digest")?)?;
				}
				Ok(())
			}
		}
	}

	fn fetched(&self, what: &str, value: &Value) -> Checked<()> {
		let fields = self.object(&format!("what was fetched of {what}"), value)?;
		["contents", "facts"]
			.iter()
			.try_for_each(|name| self.digest(what, self.field(what, fields, name)?))
	}

	/// A number of uses and their digest.
	fn lines(&self, what: &str, value: &Value) -> Checked<()> {
		let fields = self.object(what, value)?;
		if !self.field(what, fields, "uses")?.is_u64() {
			return Err(format!("{what} has no number of uses"));
		}
		self.digest(what, self.field(what, fields, "digest")?)
	}

	fn evidence(&self, value: &Value) -> Checked<()> {
		let fields = self.object("the evidence", value)?;
		let field = |name: &str| self.field("the evidence", fields, name);
		for name in ["project", "trees", "facts", "store"] {
			self.lines(&format!("the evidence '{name}'"), field(name)?)?;
		}
		self.digest("the evidence 'record'", field("record")?)?;
		let places = self.object("the places", field("places")?)?;
		self.lines(
			"the places of lookups",
			self.field("the places", places, "lookups")?,
		)?;
		let named = self.object("the named places", field("named")?)?;
		for name in ["home", "project"] {
			let named = self
				.field("the named places", named, name)?
				.as_bool()
				.ok_or_else(|| format!("the place '{name}' is neither named nor not"))?;
			let digest = self.field("the places", places, name)?;
			self.digest("a place", digest)?;
			if named != digest.is_string() && self.keyed {
				return Err(format!(
					"the place '{name}' has no digest that fits its use"
				));
			}
		}
		self.digest("a place", self.field("the places", places, "directory")?)?;
		self.object("the settings of the evidence", field("settings")?)?
			.values()
			.try_for_each(|digest| self.digest("a setting", digest))
	}

	fn report(report: &Value) -> Checked<()> {
		let mut check = Self { keyed: false };
		let fields = check.object("the report", report)?;
		let field = |name: &str| check.field("the report", fields, name);
		if *field("version")? != VERSION {
			return Err(format!(
				"it has version {}, and this noxi compares version {VERSION}; make both reports with the same noxi",
				fields["version"]
			));
		}
		let key = field("key")?;
		let keyed = match key {
			Value::Null => false,
			Value::String(id) if id.len() == 16 && id.bytes().all(|c| c.is_ascii_hexdigit()) => {
				true
			}
			_ => return Err("its key has an unknown form".into()),
		};
		for name in ["noxi", "storeDir", "status"] {
			if !field(name)?.is_string() {
				return Err(format!("its field '{name}' is not a text"));
			}
		}
		if !field("succeeded")?.is_boolean() {
			return Err("its field 'succeeded' is not true or false".into());
		}
		let (command, settings) = (field("command")?, field("settings")?);
		let (uses, evidence) = (field("uses")?, field("evidence")?);
		check.keyed = keyed;
		check.evidence(evidence)?;
		check.texts("the command", command)?;
		let settings = check.object("the settings", settings)?;
		for name in SETTINGS {
			let value = settings
				.get(*name)
				.ok_or_else(|| format!("the setting '{name}' is missing"))?;
			if !value.is_null() {
				check.text(&format!("the setting '{name}'"), value)?;
			}
		}
		if let Some(name) = settings
			.keys()
			.find(|name| !SETTINGS.contains(&name.as_str()))
		{
			return Err(format!("the setting '{name}' is not one this noxi records"));
		}
		let mut seen = BTreeSet::new();
		for entry in uses.as_array().ok_or("its uses are not a list")? {
			check.entry(entry)?;
			let Some(name) = name_of(entry, true) else {
				continue;
			};
			let kind = entry["kind"].as_str().unwrap_or("");
			let once = KINDS.contains(&(kind, false));
			let rest = if once {
				String::new()
			} else {
				entry.to_string()
			};
			if !seen.insert((kind, name, rest)) {
				return Err(format!(
					"it has {kind} {} more than once",
					seal::text(&entry["name"])
				));
			}
		}
		Ok(())
	}
}

fn hash(what: &str, value: &Value, prefix: &str) -> Checked<()> {
	match value.as_str().and_then(|text| text.strip_prefix(prefix)) {
		Some(digits) if digits.len() == 64 && digits.bytes().all(|c| c.is_ascii_hexdigit()) => {
			Ok(())
		}
		_ => Err(format!("the hash of {what} has an unknown form")),
	}
}

/// What tells the name of an entry apart from others, if anything does.
/// Digests do only between reports with the same key.
fn name_of(entry: &Value, same_key: bool) -> Option<String> {
	match &entry["name"] {
		Value::String(name) => Some(format!("text {name}")),
		name => name["digest"]
			.as_str()
			.filter(|_| same_key)
			.map(str::to_owned),
	}
}

const LEFT_OUT: &str =
	"a text was left out of a report that has no digest of it (use the same --key-file for both)";

struct Compare {
	/// Whether digests of the two reports can be compared.
	same_key: bool,
	different_keys: bool,
	/// Whether what was read of the project is the same.
	same_project: bool,
}

impl Compare {
	/// Why digests are not comparable.
	fn no_key(&self, what: &str) -> String {
		if self.different_keys {
			format!("{what}; the reports were made with different keys")
		} else {
			format!("{what}; use the same --key-file for both")
		}
	}

	fn digests(&self, what: &'static str, by: &'static str, a: &Value, b: &Value) -> Verdict {
		match (a.as_str(), b.as_str()) {
			(Some(a), Some(b)) if self.same_key => {
				if a == b {
					Same(by)
				} else {
					Differs(a.into(), b.into())
				}
			}
			_ => Unknown(self.no_key(what)),
		}
	}

	fn texts(&self, by: &'static str, a: &Value, b: &Value) -> Verdict {
		match (a, b) {
			(Value::String(a), Value::String(b)) if a == b => Same(by),
			(Value::String(a), Value::String(b)) => Differs(a.clone(), b.clone()),
			(Value::Object(_), Value::Object(_)) => {
				match self.digests("a text was left out", "digest", &a["digest"], &b["digest"]) {
					Differs(..) if seal::text(a) != seal::text(b) => {
						Differs(seal::text(a), seal::text(b))
					}
					verdict => verdict,
				}
			}
			_ => Unknown(LEFT_OUT.into()),
		}
	}

	fn lists(&self, by: &'static str, a: &Value, b: &Value) -> Verdict {
		let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
		let show = |value: &Value| {
			list(value)
				.iter()
				.map(seal::text)
				.collect::<Vec<_>>()
				.join(" ")
		};
		let (left, right) = (list(a), list(b));
		if left.len() != right.len() {
			return Differs(show(a), show(b));
		}
		let mut result = Same(by);
		for (x, y) in left.iter().zip(&right) {
			match self.texts(by, x, y) {
				Same(_) => {}
				Differs(..) => return Differs(show(a), show(b)),
				unknown => result = unknown,
			}
		}
		result
	}

	fn lookup(&self, a: &Value, b: &Value) -> Verdict {
		let show = |entry: &Value| match entry["result"].as_str() {
			Some("found") => {
				let contents = &entry["contents"];
				let mut text = seal::text(&entry["resolved"]);
				let hash = ["narHash", "sha256", "digest"]
					.iter()
					.find_map(|name| contents[name].as_str());
				if let Some(hash) = hash {
					text.push_str(&format!(" ({hash})"));
				}
				if let Some(revision) = entry["nixpkgs"]["revision"].as_str() {
					text.push_str(&format!(", states Nixpkgs revision {revision}"));
				}
				text
			}
			Some("missing") => "not found".into(),
			_ => "the lookup failed".into(),
		};
		let differs = || Differs(show(a), show(b));
		match (a["result"].as_str(), b["result"].as_str()) {
			(Some("found"), Some("found")) => {}
			(Some("missing"), Some("missing")) => return Same("not found"),
			(Some("failed"), Some("failed")) => {
				return Unknown("the lookup failed in both, and why can differ".into());
			}
			_ => return differs(),
		}
		let (x, y) = (&a["contents"], &b["contents"]);
		match (x["kind"].as_str(), y["kind"].as_str()) {
			(Some("built in"), Some("built in")) => {
				if x["sha256"] == y["sha256"] {
					Same("the built-in file")
				} else {
					differs()
				}
			}
			(Some("store"), Some("store")) => {
				if x.get("digest").is_some() || y.get("digest").is_some() {
					return self.digests(
						"where it was found was left out",
						"digest of the NAR hash",
						&x["digest"],
						&y["digest"],
					);
				}
				if x["narHash"].is_null() || y["narHash"].is_null() {
					return Unknown("the store did not say what the contents are".into());
				}
				if x["narHash"] == y["narHash"] && x["below"] == y["below"] {
					Same("NAR hash")
				} else {
					differs()
				}
			}
			(Some("outside"), Some("outside")) => match self.digests(
				"it is outside the store, and what was read of it has no digest",
				"digest of what was read",
				&x["digest"],
				&y["digest"],
			) {
				Differs(..) => differs(),
				// It can lead there by a link or by a name that it reads.
				Same(_) if !self.same_project => Unknown(
					"what was read below it is the same, but it can use files of the project, and those are not known to be the same"
						.into(),
				),
				verdict => verdict,
			},
			_ => Unknown("one is in the store or built in, and the other is not".into()),
		}
	}

	fn env(&self, a: &Value, b: &Value) -> Verdict {
		let set = |entry: &Value| entry["set"] == true;
		match (set(a), set(b)) {
			(false, false) => return Same("unset"),
			(true, true) => {}
			_ => {
				let show = |entry| if set(entry) { "set" } else { "unset" }.to_owned();
				return Differs(show(a), show(b));
			}
		}
		// The digest of a lookup path does not depend on the user's name, and
		// so is not the one of the variable itself.
		let same_use = a["via"] == b["via"];
		if same_use && self.same_key && a["digest"].is_string() && b["digest"].is_string() {
			return self.digests("", "digest", &a["digest"], &b["digest"]);
		}
		match (&a["value"], &b["value"]) {
			(Value::String(a), Value::String(b)) if a == b => Same("value"),
			(Value::String(a), Value::String(b)) => {
				Differs(format!("set to {a:?}"), format!("set to {b:?}"))
			}
			_ if !same_use => Unknown(
				"one evaluation read the variable itself, and the other only looked files up in it"
					.into(),
			),
			_ => self.digests(
				"it is set in both, and a report has no digest of the value",
				"digest",
				&a["digest"],
				&b["digest"],
			),
		}
	}

	/// Whether two fetches gave the same, if both reports have digests of that.
	fn fetched(&self, a: &Value, b: &Value) -> Option<Verdict> {
		let both = |name: &str| {
			let (x, y) = (a[name].as_str()?, b[name].as_str()?);
			self.same_key.then_some(x == y)
		};
		Some(match (both("contents")?, both("facts")?) {
			(true, true) => Same("digest of what was fetched"),
			(true, false) => Unknown(
				"the contents are the same, but not the revision, the address or the time of the last change, which the evaluation can read"
					.into(),
			),
			(false, _) => Differs(
				a["contents"].as_str().unwrap_or("").into(),
				b["contents"].as_str().unwrap_or("").into(),
			),
		})
	}

	fn registry(&self, a: &Value, b: &Value) -> Verdict {
		let show = |entry: &Value| match &entry["dir"] {
			Value::Null => seal::text(&entry["resolved"]),
			dir => format!(
				"{}, directory {}",
				seal::text(&entry["resolved"]),
				seal::text(dir)
			),
		};
		let dir = match (a["dir"].is_null(), b["dir"].is_null()) {
			(true, true) => Same(""),
			(false, false) => self.texts("text", &a["dir"], &b["dir"]),
			_ => Differs(String::new(), String::new()),
		};
		if let Differs(..) = dir {
			return Differs(show(a), show(b));
		}
		// The text alone does not say what is there.
		match (
			self.texts("text", &a["resolved"], &b["resolved"]),
			self.fetched(&a["fetched"], &b["fetched"]),
		) {
			(_, Some(Differs(x, y))) if show(a) == show(b) => {
				Differs(format!("{} ({x})", show(a)), format!("{} ({y})", show(b)))
			}
			(Differs(..), _) | (_, Some(Differs(..))) => Differs(show(a), show(b)),
			(unknown @ Unknown(_), _) => unknown,
			(_, Some(verdict)) if matches!(dir, Same(_)) => verdict,
			(_, Some(_)) => dir,
			(_, None) => Unknown(self.no_key("a report has no digest of what it led to")),
		}
	}

	/// Uses that are only known by one digest for all.
	fn lines(&self, a: &Value, b: &Value) -> Verdict {
		if a["uses"] == 0 && b["uses"] == 0 {
			return Same("nothing was read");
		}
		let show = |lines: &Value| {
			format!(
				"{} ({})",
				plural(lines["uses"].as_u64().unwrap_or(0) as usize, "use", "uses"),
				lines["digest"].as_str().unwrap_or("no digest")
			)
		};
		match self.digests(
			"a report has no digest of what was read, or something could not be read",
			"digest of what was read",
			&a["digest"],
			&b["digest"],
		) {
			Differs(..) => Differs(show(a), show(b)),
			verdict => verdict,
		}
	}

	/// The files of the project, and the project as a whole.
	fn project(&self, a: &Value, b: &Value) -> Verdict {
		let read = self.lines(&a["project"], &b["project"]);
		let Same(by) = read else {
			return read;
		};
		for (name, why) in [
			(
				"trees",
				"the files that were read are the same, but not the project as a whole, and the evaluation can use the hash of that",
			),
			(
				"facts",
				"the files are the same, but not the revision or the time of the last change, which the evaluation can read",
			),
		] {
			match self.lines(&a[name], &b[name]) {
				Same(_) => {}
				Differs(..) => return Unknown(why.into()),
				unknown => return unknown,
			}
		}
		Same(by)
	}

	/// Where something is. That only matters if the evaluation uses the name.
	fn place(&self, a: &Value, b: &Value) -> Verdict {
		match self.digests("a report has no digest of it", "digest", a, b) {
			Differs(..) => Unknown(
				"it is at another place, and an evaluation can use the name of one in its result"
					.into(),
			),
			verdict => verdict,
		}
	}

	fn fetch(&self, a: &Value, b: &Value) -> Verdict {
		let (x, y) = (&a["resolved"], &b["resolved"]);
		match self.fetched(&a["fetched"], &b["fetched"]) {
			Some(Differs(..)) if !x.is_null() && seal::text(x) != seal::text(y) => {
				return Differs(seal::text(x), seal::text(y));
			}
			Some(verdict) => return verdict,
			None => {}
		}
		if x.is_null() || y.is_null() {
			return Unknown("a report does not say what was fetched".into());
		}
		match self.texts("revision or hash", x, y) {
			Same(_) if a["pinned"] != true || b["pinned"] != true => {
				Unknown("what was fetched has no revision or hash".into())
			}
			verdict => verdict,
		}
	}

	fn file(&self, a: &Value, b: &Value) -> Verdict {
		let (none, mut by) = (Map::new(), "what it is");
		let ops = |entry: &'_ Value| entry["ops"].as_object().cloned().unwrap_or(none.clone());
		let (x, y) = (ops(a), ops(b));
		let names: BTreeSet<&String> = x.keys().chain(y.keys()).collect();
		let mut unknown = None;
		for op in names {
			let (Some(p), Some(q)) = (x.get(op), y.get(op)) else {
				let show = |seen: Option<&Value>| {
					format!("{} {op}", if seen.is_some() { "with" } else { "without" })
				};
				return Differs(show(x.get(op)), show(y.get(op)));
			};
			let state = |seen: &Value| seen["state"].as_str().unwrap_or("").to_owned();
			let (left, right) = (state(p), state(q));
			if [&left, &right].iter().any(|state| **state == "varied") {
				unknown = Some("it changed while a command ran".into());
			} else if left != right {
				return Differs(format!("{op}: {left}"), format!("{op}: {right}"));
			} else if left == "failed" {
				unknown = Some("it could not be read, and why can differ".into());
			} else if matches!(
				left.as_str(),
				"contents" | "entries" | "copied" | "link" | "several"
			) {
				match self.digests(
					"a report has no digest of what was read",
					"digest",
					&p["digest"],
					&q["digest"],
				) {
					Same(digest) => by = digest,
					Unknown(why) => unknown = Some(why),
					differs => return differs,
				}
			}
		}
		unknown.map_or(Same(by), Unknown)
	}

	fn entry(&self, a: &Value, b: &Value) -> Verdict {
		match a["kind"].as_str().unwrap_or("") {
			"lookup" => self.lookup(a, b),
			"env" => self.env(a, b),
			"fetch" => self.fetch(a, b),
			"file" => self.file(a, b),
			"registry" => self.registry(a, b),
			"unknown" => Unknown("this noxi does not know how to compare it".into()),
			"builtin" if a["name"] == "currentTime" => {
				Unknown("builtins.currentTime differs on every run".into())
			}
			"builtin" if a["name"] == "nixPath" => {
				self.lists("text", &a["resolved"], &b["resolved"])
			}
			_ => self.texts("text", &a["resolved"], &b["resolved"]),
		}
	}

	/// All uses of one name. An evaluation can get several results for it.
	fn uses(&self, a: &[&Value], b: &[&Value]) -> Verdict {
		if let ([a], [b]) = (a, b) {
			return self.entry(a, b);
		}
		let mut unknown = None;
		let mut by = "";
		for (these, those) in [(a, b), (b, a)] {
			for x in these {
				let verdicts: Vec<Verdict> = those.iter().map(|y| self.entry(x, y)).collect();
				if let Some(Same(how)) = verdicts.iter().find(|v| matches!(v, Same(_))) {
					by = how;
				} else if let Some(why) = verdicts.iter().find(|v| matches!(v, Unknown(_))) {
					unknown = Some(why.clone());
				} else {
					return Differs(
						plural(a.len(), "result", "results"),
						format!(
							"{}, of which not all are the same",
							plural(b.len(), "result", "results")
						),
					);
				}
			}
		}
		unknown.unwrap_or(Same(by))
	}
}

/// What was found out so far.
#[derive(Default)]
struct Outcome {
	same: Vec<Value>,
	findings: Vec<Value>,
}

impl Outcome {
	fn add(&mut self, kind: &str, name: &Value, verdict: Verdict) {
		let name = seal::text(name);
		match verdict {
			Same(by) => self
				.same
				.push(json!({"kind": kind, "name": name, "by": by})),
			Differs(a, b) => self
				.findings
				.push(json!({"kind": kind, "name": name, "result": "differs", "a": a, "b": b})),
			Unknown(why) => self.findings.push(
				json!({"kind": kind, "name": name, "result": "not comparable", "reason": why}),
			),
		}
	}
}

/// Compare two reports that were checked.
fn outcome(left: &Value, right: &Value) -> Outcome {
	let same_key = !left["key"].is_null() && left["key"] == right["key"];
	let mut compare = Compare {
		same_key,
		different_keys: !left["key"].is_null() && !right["key"].is_null() && !same_key,
		same_project: false,
	};
	let (a, b) = (&left["evidence"], &right["evidence"]);
	let project = compare.project(a, b);
	compare.same_project = matches!(project, Same(_));
	let mut outcome = Outcome::default();
	outcome.add(
		"command",
		&json!("arguments"),
		compare.lists("text", &left["command"], &right["command"]),
	);
	for (name, field) in [("version of noxi", "noxi"), ("store directory", "storeDir")] {
		outcome.add(
			"command",
			&json!(name),
			compare.texts("text", &left[field], &right[field]),
		);
	}
	if left["succeeded"] != right["succeeded"] {
		outcome.add(
			"command",
			&json!("status"),
			compare.texts("text", &left["status"], &right["status"]),
		);
	}

	outcome.add("project", &json!("files that were read"), project);
	outcome.add(
		"store",
		&json!("files of store paths, and locked fetches"),
		compare.lines(&a["store"], &b["store"]),
	);
	for (name, what) in [("project", "the project"), ("home", "the home directory")] {
		if [a, b].iter().any(|side| side["named"][name] == true) {
			let verdict = compare.place(&a["places"][name], &b["places"][name]);
			outcome.add("place", &json!(what), verdict);
		}
	}
	let place = |name: &str| compare.place(&a["places"][name], &b["places"][name]);
	outcome.add("place", &json!("the current directory"), place("directory"));
	let (x, y) = (&a["places"]["lookups"], &b["places"]["lookups"]);
	if x["uses"] != 0 || y["uses"] != 0 {
		outcome.add(
			"place",
			&json!("the results of lookups"),
			compare.place(&x["digest"], &y["digest"]),
		);
	}

	let sides = [left, right].map(|report| {
		let mut named: BTreeMap<(String, String), Vec<&Value>> = BTreeMap::new();
		let mut unnamed: Vec<&Value> = Vec::new();
		for entry in report["uses"].as_array().into_iter().flatten() {
			let kind = entry["kind"].as_str().unwrap_or("").to_owned();
			match name_of(entry, same_key) {
				Some(name) => named.entry((kind, name)).or_default().push(entry),
				None => unnamed.push(entry),
			}
		}
		(named, unnamed)
	});
	// Those that have no partner, by the report they are in.
	let mut alone = [sides[0].1.clone(), sides[1].1.clone()];
	let names: BTreeSet<_> = sides[0].0.keys().chain(sides[1].0.keys()).collect();
	for name in names {
		match (sides[0].0.get(name), sides[1].0.get(name)) {
			(Some(a), Some(b)) => outcome.add(&name.0, &a[0]["name"], compare.uses(a, b)),
			(Some(a), None) => alone[0].push(a[0]),
			(None, Some(b)) => alone[1].push(b[0]),
			(None, None) => {}
		}
	}
	for (index, side) in ["a", "b"].iter().enumerate() {
		let (other, report) = (&alone[1 - index], [right, left][index]);
		for entry in &alone[index] {
			let kind = entry["kind"].as_str().unwrap_or("");
			let reason = if report["succeeded"] != true {
				Some("only one report has it, and the command of the other one failed before it could use it".to_owned())
			} else if other.iter().any(|other| {
				other["kind"] == kind && !(entry["name"].is_string() && other["name"].is_string())
			}) {
				Some(compare.no_key("its name, or one in the other report, was left out"))
			} else {
				None
			};
			match reason {
				Some(why) => outcome.add(kind, &entry["name"], Unknown(why)),
				None => outcome.findings.push(json!({
					"kind": kind,
					"name": seal::text(&entry["name"]),
					"result": format!("only in {side}"),
				})),
			}
		}
	}
	for setting in SETTINGS {
		let (x, y) = (&left["settings"][setting], &right["settings"][setting]);
		let show = |value: &Value| {
			if value.is_null() {
				"unset".to_owned()
			} else {
				seal::text(value)
			}
		};
		let verdict = match (x.is_null(), y.is_null()) {
			(true, true) => Same("unset"),
			(false, false) => compare.texts("text", x, y),
			_ => Differs(show(x), show(y)),
		};
		outcome.add("setting", &json!(setting), verdict);
	}
	// Whether these had an influence is not known.
	let none = Map::new();
	let [x, y] = [a, b].map(|side| side["settings"].as_object().unwrap_or(&none));
	for name in x.keys().chain(y.keys()).collect::<BTreeSet<_>>() {
		let verdict = match (x.get(name), y.get(name)) {
			(Some(x), Some(y)) => match compare.digests(
				"it is set in both, and a report has no digest of the value",
				"digest",
				x,
				y,
			) {
				Differs(..) => Unknown("the values differ, and whether the evaluation depends on it is not known".into()),
				verdict => verdict,
			},
			_ => Unknown("it is only set in one of them, and whether the evaluation depends on it is not known".into()),
		};
		outcome.add("setting", &json!(name), verdict);
	}
	// All that was recorded, in case the above does not cover something.
	if outcome.findings.is_empty() {
		let verdict = match compare.digests(
			"a report has no digest of it",
			"digest",
			&a["record"],
			&b["record"],
		) {
			Differs(..) => Unknown(
				"the evaluations did not do the same, in a way that no other result explains"
					.into(),
			),
			verdict => verdict,
		};
		outcome.add("record", &json!("everything that was recorded"), verdict);
	}
	outcome
}

fn read(path: &str) -> Result<Value, Failure> {
	let text =
		fs::read_to_string(path).map_err(|e| Failure::Error(format!("reading '{path}': {e}")))?;
	let value: Value = serde_json::from_str(&text)
		.map_err(|e| Failure::Error(format!("'{path}' is not a JSON report: {e}")))?;
	Check::report(&value).map_err(|why| {
		Failure::Error(format!(
			"'{path}' is not a report of `noxi inputs ambient --json` that can be compared: {why}"
		))
	})?;
	Ok(value)
}

pub(super) fn run(args: Arguments) -> Result<ExitCode, Failure> {
	let [a, b] = args.parsed.operands.as_slice() else {
		return Err(Failure::Usage(
			"give two reports of `noxi inputs ambient --json`".into(),
		));
	};
	let (left, right) = (read(a)?, read(b)?);
	let Outcome { same, findings } = outcome(&left, &right);
	let mut notes = Vec::new();
	let mut partial = false;
	for (path, report) in [(a, &left), (b, &right)] {
		if report["succeeded"] != true {
			partial = true;
			notes.push(format!(
				"the command of {path} failed, so its report covers only part of the evaluation"
			));
		}
	}
	let mut not_compared: BTreeSet<String> = NOT_COMPARED.iter().map(|s| (*s).into()).collect();
	for report in [&left, &right] {
		not_compared.extend(
			report["notTraced"]
				.as_array()
				.into_iter()
				.flatten()
				.filter_map(|what| what.as_str().map(str::to_owned)),
		);
	}
	let differ = findings
		.iter()
		.any(|finding| finding["result"] != "not comparable");
	if args.has("json") {
		print_json(
			&args.parsed,
			&json!({
				"a": a,
				"b": b,
				"differ": differ,
				"complete": !partial && findings.iter().all(|f| f["result"] != "not comparable"),
				"same": same,
				"findings": findings,
				"notes": notes,
				"notCompared": not_compared,
			}),
		)?;
	} else {
		let mut out: Vec<u8> = Vec::new();
		for note in &notes {
			writeln!(out, "note: {note}")?;
		}
		for finding in &findings {
			let text = |name: &str| finding[name].as_str().unwrap_or("");
			let label = format!("{} {}", text("kind"), text("name"));
			match text("result") {
				"differs" => writeln!(
					out,
					"differs        {label}\n  a: {}\n  b: {}",
					text("a"),
					text("b")
				)?,
				"not comparable" => writeln!(out, "not comparable {label}: {}", text("reason"))?,
				only => writeln!(out, "{only}      {label}")?,
			}
		}
		let used = |entries: &[Value]| {
			entries
				.iter()
				.filter(|entry| entry["kind"] != "setting" && entry["kind"] != "command")
				.count()
		};
		if findings.is_empty() {
			writeln!(
				out,
				"no differences in the ambient inputs that were used: {}, the command and {} are the same",
				plural(used(&same), "input", "inputs"),
				plural(SETTINGS.len(), "setting", "settings")
			)?;
		} else {
			let count = |result: &str| findings.iter().filter(|f| f["result"] == result).count();
			writeln!(
				out,
				"{}, {} only in a, {} only in b, {} not comparable, {} the same",
				plural(count("differs"), "differs", "differ"),
				count("only in a"),
				count("only in b"),
				count("not comparable"),
				same.len()
			)?;
		}
		// Many are the same in the same way, so they are listed together.
		let mut known: BTreeMap<(&str, &str), Vec<&str>> = BTreeMap::new();
		for entry in &same {
			let text = |name: &str| entry[name].as_str().unwrap_or("");
			known
				.entry((text("kind"), text("by")))
				.or_default()
				.push(text("name"));
		}
		if !known.is_empty() {
			writeln!(out, "the same, and by what that is known:")?;
		}
		for ((kind, by), names) in known {
			writeln!(out, "  {kind} {} ({by})", names.join(", "))?;
		}
		writeln!(
			out,
			"not compared: {}",
			not_compared.into_iter().collect::<Vec<_>>().join("; ")
		)?;
		trial::print(&String::from_utf8_lossy(&out))?;
	}
	Ok(if differ {
		ExitCode::FAILURE
	} else if findings.is_empty() && !partial {
		ExitCode::SUCCESS
	} else {
		ExitCode::from(2)
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	fn report(uses: Value) -> Value {
		let settings: Map<String, Value> = SETTINGS
			.iter()
			.map(|name| ((*name).to_owned(), Value::Null))
			.collect();
		let none = json!({"uses": 0, "digest": null});
		json!({
			"version": VERSION, "noxi": "1", "storeDir": "/nix/store", "status": "exit status: 0",
			"command": ["eval"], "succeeded": true, "key": "0123456789abcdef",
			"settings": settings, "uses": uses,
			"evidence": {
				"project": none, "trees": none, "facts": none, "store": none,
				"places": {
					"home": null, "project": null, "directory": digest("d"), "lookups": none,
				},
				"named": {"home": false, "project": false}, "settings": {}, "record": digest("e"),
			},
		})
	}

	fn digest(digit: &str) -> String {
		format!("hmac-sha256:{}", digit.repeat(64))
	}

	fn env(name: Value, digest: Option<String>) -> Value {
		json!({"kind": "env", "name": name, "set": digest.is_some(), "digest": digest})
	}

	fn stored(nar: &str, below: &str) -> Value {
		json!({
			"kind": "lookup", "name": "x", "result": "found", "resolved": "/nix/store/x",
			"contents": {"kind": "store", "narHash": format!("sha256:{}", nar.repeat(64)), "below": below},
			"nixpkgs": {"revision": "r"},
		})
	}

	fn results(a: Value, b: Value) -> Vec<String> {
		let (a, b) = (report(a), report(b));
		Check::report(&a).unwrap();
		Check::report(&b).unwrap();
		outcome(&a, &b)
			.findings
			.iter()
			.map(|finding| finding["result"].as_str().unwrap().to_owned())
			.collect()
	}

	#[test]
	fn reports_that_are_not_whole_are_refused() {
		assert_eq!(Check::report(&report(json!([]))), Ok(()));
		let unset = |digest| json!([{"kind": "env", "name": "A", "set": false, "digest": digest}]);
		for (uses, why) in [
			(json!([{"kind": "other", "name": "A"}]), "not known"),
			(json!([{"kind": "env", "name": "A"}]), "no field 'set'"),
			(unset(json!(digest("0"))), "is unset, but"),
			(unset(json!("hmac-sha256:00")), "unknown form"),
			(
				json!([env(json!("A"), None), env(json!("A"), None)]),
				"more than once",
			),
			(
				json!([{"kind": "file", "name": "/a", "ops": {}}]),
				"was not used",
			),
			(json!([stored("0", ""), stored("0", "")]), "more than once"),
			(
				json!([{"kind": "lookup", "name": "x", "result": "found", "resolved": "/x", "contents": null}]),
				"not an object",
			),
		] {
			let error = Check::report(&report(uses)).unwrap_err();
			assert!(error.contains(why), "{error}");
		}
		let mut without = report(json!([]));
		without["settings"]
			.as_object_mut()
			.unwrap()
			.remove("nix-path");
		assert!(
			Check::report(&without)
				.unwrap_err()
				.contains("'nix-path' is missing")
		);
		let mut unkeyed = report(json!([env(json!("A"), Some(digest("0")))]));
		unkeyed["key"] = Value::Null;
		assert!(Check::report(&unkeyed).unwrap_err().contains("has no key"));
	}

	#[test]
	fn lookups_are_the_same_only_by_their_contents() {
		assert!(results(json!([stored("0", "a")]), json!([stored("0", "a")])).is_empty());
		// The revision they state is the same.
		assert_eq!(
			results(json!([stored("0", "a")]), json!([stored("1", "a")])),
			["differs"]
		);
		assert_eq!(
			results(json!([stored("0", "a")]), json!([stored("0", "b")])),
			["differs"]
		);
		// A second result for one name.
		let two = json!([stored("0", "a"), stored("1", "a")]);
		assert_eq!(results(two.clone(), json!([stored("0", "a")])), ["differs"]);
		assert!(results(two.clone(), two).is_empty());
	}

	#[test]
	fn fetches_are_the_same_only_if_what_was_fetched_is_known() {
		let none = json!({"contents": null, "facts": null});
		let fetch = |pinned: bool| json!([{"kind": "fetch", "name": "a", "resolved": "https://h/a", "pinned": pinned, "fetched": none}]);
		assert!(results(fetch(true), fetch(true)).is_empty());
		assert_eq!(results(fetch(false), fetch(false)), ["not comparable"]);
		assert_eq!(results(fetch(true), fetch(false)), ["not comparable"]);
	}

	#[test]
	fn a_lookup_path_is_compared_apart_from_the_variable() {
		let entry = |digit: &str, value: &str, via: Value| json!([{"kind": "env", "name": "NIX_PATH", "set": true, "digest": digest(digit), "value": value, "via": via}]);
		// The home directories differ, and their entries are the same.
		let via = || json!("lookup path");
		assert!(
			results(
				entry("0", "x=/home/a/x", via()),
				entry("0", "x=/home/b/x", via())
			)
			.is_empty()
		);
		assert_eq!(
			results(entry("0", "x=/a", via()), entry("1", "x=/b", via())),
			["differs"]
		);
		let mut own = entry("1", "", Value::Null);
		own[0].as_object_mut().unwrap().remove("value");
		assert_eq!(results(entry("0", "x=/a", via()), own), ["not comparable"]);
	}

	#[test]
	fn a_name_that_was_left_out_is_never_called_missing() {
		let left_out = json!({"shown": null, "withheld": "why", "digest": null});
		let found = results(
			json!([env(json!("A"), None)]),
			json!([env(left_out.clone(), None)]),
		);
		assert_eq!(found, ["not comparable", "not comparable"]);
		assert_eq!(
			results(json!([env(json!("A"), None)]), json!([])),
			["only in a"]
		);
		let keyed = json!({"shown": null, "withheld": "why", "digest": digest("2")});
		assert!(results(json!([env(keyed.clone(), None)]), json!([env(keyed, None)])).is_empty());
	}

	#[test]
	fn a_file_and_a_directory_are_not_the_same() {
		let file = |state: &str| json!([{"kind": "file", "name": "/a", "ops": {"readFileType": {"state": state, "digest": null}}}]);
		assert!(results(file("regular"), file("regular")).is_empty());
		assert_eq!(results(file("regular"), file("directory")), ["differs"]);
		assert_eq!(
			results(file("contents"), file("contents")),
			["not comparable"]
		);
	}
}
