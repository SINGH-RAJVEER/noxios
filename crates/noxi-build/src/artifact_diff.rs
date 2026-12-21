//! What differs between two builds of one output, and why.
//!
//! [`compare`] walks two store objects and looks inside compressed files,
//! archives, ELF objects and Python bytecode until it reaches the bytes that
//! differ. Each difference is a [`Finding`]. It names a cause only on evidence,
//! such as a value that is the time of its own build, and says how strong the
//! evidence is; what has none is [`Cause::Unexplained`], with its position.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::error::{BuildError, Result};

/// The largest file, or content of a compressed file, that is looked into.
const LIMIT: u64 = 1 << 30;
/// How deep archives are followed.
const DEPTH: usize = 8;
/// The differences reported in one file or archive member.
const PER_FILE: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Cause {
	/// A time stored as a number, in a field for one or in data.
	Timestamp,
	/// A date or time of day written as text.
	EmbeddedDate,
	/// The same parts in another order.
	Ordering,
	/// A path of the build or of a temporary directory.
	BuildPath,
	/// An archive member's owner or mode, or how it was compressed.
	ArchiveMetadata,
	/// A value that is random by its form.
	Randomness,
	/// A checksum of other parts of the file, such as a build ID.
	Derived,
	Unexplained,
}

impl Cause {
	pub fn name(self) -> &'static str {
		match self {
			Self::Timestamp => "timestamp",
			Self::EmbeddedDate => "embedded-date",
			Self::Ordering => "ordering",
			Self::BuildPath => "build-path",
			Self::ArchiveMetadata => "archive-metadata",
			Self::Randomness => "randomness",
			Self::Derived => "derived",
			Self::Unexplained => "unexplained",
		}
	}
}

/// How far the evidence for a cause goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Certainty {
	Certain,
	/// The values have the form, and nothing ties them to the builds.
	Likely,
}

#[derive(Clone, Debug)]
pub struct Finding {
	/// The file in the output, with `!` before each part inside a file.
	pub path: String,
	pub cause: Cause,
	pub certainty: Certainty,
	/// What differs, and the evidence for the cause.
	pub detail: String,
	/// The differing values or excerpts of them.
	pub first: String,
	pub second: String,
}

/// When a build ran, in seconds since 1970.
#[derive(Clone, Copy, Debug)]
pub struct Period {
	pub start: i64,
	pub end: i64,
}

impl Period {
	fn contains(self, time: i64) -> bool {
		(self.start..=self.end).contains(&time)
	}
}

/// What is known about the two builds.
#[derive(Clone, Debug, Default)]
pub struct Builds {
	/// When each ran, unless that is unknown, as for a substituted output.
	pub periods: [Option<Period>; 2],
	/// The directories builds run in, such as `/build`.
	pub build_dirs: Vec<String>,
}

struct Comparison<'a> {
	builds: &'a Builds,
	findings: Vec<Finding>,
}

/// The differences between the store objects at `first` and `second`.
pub fn compare(first: &Path, second: &Path, builds: &Builds) -> Result<Vec<Finding>> {
	let mut comparison = Comparison {
		builds,
		findings: Vec::new(),
	};
	comparison.tree(first, second, "")?;
	Ok(comparison.findings)
}

/// How much of a text an excerpt has.
const EXCERPT: usize = 100;

fn hex(bytes: &[u8]) -> String {
	let hex: Vec<String> = bytes
		.iter()
		.take(16)
		.map(|byte| format!("{byte:02x}"))
		.collect();
	let more = if bytes.len() > 16 { " ..." } else { "" };
	format!("{}{more}", hex.join(" "))
}

/// The start of `bytes` if that is text.
fn text_excerpt(bytes: &[u8]) -> Option<String> {
	let shown = &bytes[..bytes.len().min(EXCERPT)];
	let text = match std::str::from_utf8(shown) {
		Ok(text) => text,
		// The cut may be inside a character.
		Err(error) if error.error_len().is_none() && bytes.len() > EXCERPT => {
			std::str::from_utf8(&shown[..error.valid_up_to()]).ok()?
		}
		Err(_) => return None,
	};
	let mut text = if !text.chars().any(|c| c.is_control() && c != '\t') {
		text.to_owned()
	} else if is_text(shown) {
		text.escape_debug().to_string()
	} else {
		return None;
	};
	if bytes.len() > EXCERPT {
		text.push_str("...");
	}
	Some(text)
}

fn excerpt(bytes: &[u8]) -> String {
	text_excerpt(bytes).unwrap_or_else(|| hex(bytes))
}

/// Excerpts of two versions of the same bytes, in the same notation.
fn excerpts(first: &[u8], second: &[u8]) -> [String; 2] {
	match (text_excerpt(first), text_excerpt(second)) {
		(Some(first), Some(second)) => [first, second],
		_ => [hex(first), hex(second)],
	}
}

fn is_text(bytes: &[u8]) -> bool {
	!bytes
		.iter()
		.any(|byte| *byte < 9 || (14..32).contains(byte) && *byte != 27 || *byte == 127)
}

fn join(path: &str, name: &str) -> String {
	if path.is_empty() {
		name.to_owned()
	} else {
		format!("{path}/{name}")
	}
}

/// A Gregorian date as days since 1970.
fn days(year: i64, month: i64, day: i64) -> i64 {
	let year = if month <= 2 { year - 1 } else { year };
	let era = year.div_euclid(400);
	let of_era = year - era * 400;
	let of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
	era * 146097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719468
}

/// A time as `YYYY-MM-DD HH:MM:SS UTC`.
pub fn utc(time: i64) -> String {
	let (day, seconds) = (time.div_euclid(86400), time.rem_euclid(86400));
	let shifted = day + 719468;
	let era = shifted.div_euclid(146097);
	let of_era = shifted.rem_euclid(146097);
	let year = (of_era - of_era / 1460 + of_era / 36524 - of_era / 146096) / 365;
	let of_year = of_era - (365 * year + year / 4 - year / 100);
	let part = (5 * of_year + 2) / 153;
	let day = of_year - (153 * part + 2) / 5 + 1;
	let month = if part < 10 { part + 3 } else { part - 9 };
	let year = year + era * 400 + i64::from(month <= 2);
	format!(
		"{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
		seconds / 3600,
		seconds / 60 % 60,
		seconds % 60
	)
}

/// What a piece of text says about time.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Moment {
	/// Seconds since 1970, and how long the stated moment is.
	At(i64, i64),
	/// Seconds since midnight.
	OfDay(i64),
}

/// The first date or time of day in `text`, in the forms build tools print:
/// ISO 8601, `date`, C's `__DATE__` and `__TIME__`, and `YYYYMMDD`.
fn moment(text: &str) -> Option<Moment> {
	let words: Vec<&str> = text
		.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '/')))
		.filter(|word| !word.is_empty())
		.collect();
	let number = |word: &str| -> Option<i64> {
		word.bytes()
			.all(|byte| byte.is_ascii_digit())
			.then(|| word.parse().ok())?
	};
	let clock = |word: &str| -> Option<i64> {
		let word = word.get(..8).unwrap_or(word);
		let parts: Vec<i64> = word.split(':').map(number).collect::<Option<_>>()?;
		match parts[..] {
			[hour @ 0..24, minute @ 0..60, second @ 0..61] => {
				Some(hour * 3600 + minute * 60 + second)
			}
			[hour @ 0..24, minute @ 0..60] => Some(hour * 3600 + minute * 60),
			_ => None,
		}
	};
	let date = |year: i64, month: i64, day: i64| -> Option<i64> {
		((1980..2200).contains(&year) && (1..13).contains(&month) && (1..32).contains(&day))
			.then(|| days(year, month, day) * 86400)
	};
	let time_of_day = words.iter().find_map(|word| {
		clock(word).or_else(|| word.split_once('T').and_then(|(_, time)| clock(time)))
	});
	let found = words.iter().enumerate().find_map(|(index, word)| {
		let numeric = word.split('T').next()?;
		for separator in ['-', '/'] {
			let parts: Vec<&str> = numeric.split(separator).collect();
			if let [year, month, day] = parts[..]
				&& year.len() == 4
				&& let Some(found) = date(number(year)?, number(month)?, number(day)?)
			{
				return Some(found);
			}
		}
		if numeric.len() == 8
			&& let Some(value) = number(numeric)
			&& let Some(found) = date(value / 10000, value / 100 % 100, value % 100)
		{
			return Some(found);
		}
		let month = [
			"Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
		]
		.iter()
		.position(|month| word.starts_with(month) && word.len() <= 9)? as i64
			+ 1;
		let neighbour = |offset: usize| words.get(offset).and_then(|word| number(word));
		let day = neighbour(index + 1)
			.filter(|day| (1..32).contains(day))
			.or_else(|| neighbour(index.checked_sub(1)?))?;
		let year = (index + 1..words.len().min(index + 6))
			.find_map(|offset| neighbour(offset).filter(|year| (1980..2200).contains(year)))?;
		date(year, month, day)
	});
	match (found, time_of_day) {
		(Some(date), Some(time)) => Some(Moment::At(date + time, 60)),
		(Some(date), None) => Some(Moment::At(date, 86400)),
		(None, Some(time)) => Some(Moment::OfDay(time)),
		(None, None) => None,
	}
}

/// Whether `text` is a UUID, and one that is random by its version.
fn uuid(text: &str) -> Option<bool> {
	let bytes = text.as_bytes();
	(bytes.len() == 36
		&& bytes.iter().enumerate().all(|(index, byte)| match index {
			8 | 13 | 18 | 23 => *byte == b'-',
			_ => byte.is_ascii_hexdigit(),
		}))
	.then(|| bytes[14] == b'4')
}

/// The first position at which two strings differ, and the ends of what
/// differs in each.
fn differing(first: &[u8], second: &[u8]) -> (usize, usize, usize) {
	let start = first.iter().zip(second).take_while(|(a, b)| a == b).count();
	let end = first[start..]
		.iter()
		.rev()
		.zip(second[start..].iter().rev())
		.take_while(|(a, b)| a == b)
		.count();
	(start, first.len() - end, second.len() - end)
}

/// Widen `start..end` to where `test` stops holding.
fn widen(bytes: &[u8], start: usize, end: usize, test: impl Fn(u8) -> bool) -> &[u8] {
	let start = bytes[..start]
		.iter()
		.rposition(|byte| !test(*byte))
		.map_or(0, |position| position + 1);
	let end = bytes[end..]
		.iter()
		.position(|byte| !test(*byte))
		.map_or(bytes.len(), |position| end + position);
	&bytes[start..end]
}

struct Explained {
	cause: Cause,
	certainty: Certainty,
	why: String,
}

/// A member of an archive.
struct Member {
	name: String,
	/// Named metadata, such as the owner.
	fields: Vec<(&'static str, String)>,
	time: Option<i64>,
	data: Vec<u8>,
}

impl Comparison<'_> {
	fn add(
		&mut self,
		path: &str,
		cause: Cause,
		certainty: Certainty,
		detail: impl Into<String>,
		first: impl Into<String>,
		second: impl Into<String>,
	) {
		self.findings.push(Finding {
			path: path.to_owned(),
			cause,
			certainty,
			detail: detail.into(),
			first: first.into(),
			second: second.into(),
		});
	}

	fn unexplained(&mut self, path: &str, detail: impl Into<String>, first: &str, second: &str) {
		self.add(
			path,
			Cause::Unexplained,
			Certainty::Certain,
			detail,
			first,
			second,
		);
	}

	fn tree(&mut self, first: &Path, second: &Path, path: &str) -> Result<()> {
		let shown = if path.is_empty() { "." } else { path };
		let context = |path: &Path, error: io::Error| {
			BuildError::Other(format!("reading '{}': {error}", path.display()))
		};
		let (a, b) = (
			fs::symlink_metadata(first).map_err(|e| context(first, e))?,
			fs::symlink_metadata(second).map_err(|e| context(second, e))?,
		);
		let kind = |metadata: &fs::Metadata| {
			if metadata.is_dir() {
				"directory"
			} else if metadata.is_symlink() {
				"symlink"
			} else if metadata.permissions().mode() & 0o100 != 0 {
				"executable file"
			} else {
				"file"
			}
		};
		if a.file_type() != b.file_type() {
			self.unexplained(shown, "the kind of file differs", kind(&a), kind(&b));
			return Ok(());
		}
		if a.is_dir() {
			let names = |directory: &Path| -> Result<BTreeSet<std::ffi::OsString>> {
				fs::read_dir(directory)
					.map_err(|e| context(directory, e))?
					.map(|entry| Ok(entry?.file_name()))
					.collect()
			};
			let (a, b) = (names(first)?, names(second)?);
			for (ours, theirs, which) in [(&a, &b, "first"), (&b, &a, "second")] {
				for name in ours.difference(theirs) {
					let present = |here| if here { "present" } else { "absent" };
					self.unexplained(
						&join(path, &name.to_string_lossy()),
						format!("only the {which} build has it"),
						present(which == "first"),
						present(which == "second"),
					);
				}
			}
			for name in a.intersection(&b) {
				self.tree(
					&first.join(name),
					&second.join(name),
					&join(path, &name.to_string_lossy()),
				)?;
			}
			return Ok(());
		}
		if a.is_symlink() {
			let (a, b) = (fs::read_link(first)?, fs::read_link(second)?);
			if a != b {
				self.strings(
					shown,
					"symlink target",
					a.as_os_str().as_bytes(),
					b.as_os_str().as_bytes(),
				);
			}
			return Ok(());
		}
		if kind(&a) != kind(&b) {
			self.unexplained(shown, "the executable bit differs", kind(&a), kind(&b));
		}
		if same_contents(first, second).map_err(|e| context(first, e))? {
			return Ok(());
		}
		if a.len().max(b.len()) > LIMIT {
			self.unexplained(
				shown,
				"the contents differ; the file is too large to look into",
				&format!("{} bytes", a.len()),
				&format!("{} bytes", b.len()),
			);
			return Ok(());
		}
		let (a, b) = (
			fs::read(first).map_err(|e| context(first, e))?,
			fs::read(second).map_err(|e| context(second, e))?,
		);
		self.contents(shown, &a, &b, 0);
		Ok(())
	}

	/// Compare the contents of two files or archive members.
	fn contents(&mut self, path: &str, a: &[u8], b: &[u8], depth: usize) {
		if a == b {
			return;
		}
		let before = self.findings.len();
		if depth < DEPTH && self.structured(path, a, b, depth) {
			// A format whose parts are all the same still differs somewhere.
			if self.findings.len() == before {
				let (start, _, _) = differing(a, b);
				let shown = excerpts(&a[start.min(a.len())..], &b[start.min(b.len())..]);
				self.unexplained(
					path,
					format!("its parts are the same, but the file differs from offset {start:#x}"),
					&shown[0],
					&shown[1],
				);
			}
			return;
		}
		if is_text(a) && is_text(b) {
			self.text(path, a, b);
		} else {
			self.binary(path, a, b);
		}
	}

	/// Compare files of a known format by their parts. `false` if they are
	/// not of one, or are damaged.
	fn structured(&mut self, path: &str, a: &[u8], b: &[u8], depth: usize) -> bool {
		let both = |magic: &[u8]| a.starts_with(magic) && b.starts_with(magic);
		if both(b"\x1f\x8b\x08") {
			return self.gzip(path, a, b, depth);
		}
		for (magic, method) in [
			(&b"\xfd7zXZ\0"[..], "xz"),
			(b"BZh", "bzip2"),
			(b"\x28\xb5\x2f\xfd", "zstd"),
		] {
			if both(magic) {
				return self.compressed(path, method, a, b, depth);
			}
		}
		if both(b"\x7fELF") {
			return self.elf(path, a, b, depth);
		}
		if both(b"!<arch>\n") {
			return match (ar_members(a), ar_members(b)) {
				(Some(a), Some(b)) => self.members(path, "ar", a, b, depth),
				_ => false,
			};
		}
		if both(b"PK\x03\x04") {
			return match (zip_members(a), zip_members(b)) {
				(Some(a), Some(b)) => self.members(path, "zip", a, b, depth),
				_ => false,
			};
		}
		let tar = |data: &[u8]| data.get(257..262) == Some(b"ustar");
		if tar(a) && tar(b) {
			return match (tar_members(a), tar_members(b)) {
				(Some(a), Some(b)) => self.members(path, "tar", a, b, depth),
				_ => false,
			};
		}
		if path.ends_with(".pyc") && a.len() >= 16 && b.len() >= 16 && a[2..4] == *b"\r\n" {
			return self.bytecode(path, a, b, depth);
		}
		false
	}

	fn gzip(&mut self, path: &str, a: &[u8], b: &[u8], depth: usize) -> bool {
		if a.len() < 10 || b.len() < 10 {
			return false;
		}
		let time = |data: &[u8]| i64::from(u32::from_le_bytes(data[4..8].try_into().expect("4")));
		if time(a) != time(b) {
			self.add(
				path,
				Cause::Timestamp,
				Certainty::Certain,
				"the gzip header stores a time (gzip -n leaves it out)",
				utc(time(a)),
				utc(time(b)),
			);
		}
		// The time is explained; the rest of the header is compared below.
		let without = |data: &[u8]| {
			let mut data = data.to_vec();
			data[4..8].fill(0);
			data
		};
		let (a, b) = (without(a), without(b));
		a == b || self.compressed(path, "gzip", &a, &b, depth)
	}

	fn compressed(&mut self, path: &str, method: &str, a: &[u8], b: &[u8], depth: usize) -> bool {
		let read = |data: &[u8]| -> Option<Vec<u8>> {
			let mut contents = Vec::new();
			noxi_store::binary_cache::decompress(
				Some(method),
				Box::new(io::Cursor::new(data.to_vec())),
			)
			.ok()?
			.take(LIMIT + 1)
			.read_to_end(&mut contents)
			.ok()?;
			(contents.len() as u64 <= LIMIT).then_some(contents)
		};
		let (Some(plain_a), Some(plain_b)) = (read(a), read(b)) else {
			return false;
		};
		if plain_a == plain_b {
			let (start, _, _) = differing(a, b);
			self.add(
				path,
				Cause::ArchiveMetadata,
				Certainty::Certain,
				format!(
					"the {method} contents are the same, but were compressed differently from offset {start:#x}"
				),
				format!("{} bytes", a.len()),
				format!("{} bytes", b.len()),
			);
			return true;
		}
		self.contents(&format!("{path}!{method}"), &plain_a, &plain_b, depth + 1);
		true
	}

	fn members(
		&mut self,
		path: &str,
		format: &str,
		a: Vec<Member>,
		b: Vec<Member>,
		depth: usize,
	) -> bool {
		// Number repeated names, so that each member has its own.
		let index = |members: Vec<Member>| {
			let mut seen: BTreeMap<String, usize> = BTreeMap::new();
			let mut order = Vec::new();
			let mut named = BTreeMap::new();
			for member in members {
				let count = seen.entry(member.name.clone()).or_default();
				*count += 1;
				let name = if *count == 1 {
					member.name.clone()
				} else {
					format!("{} (copy {count})", member.name)
				};
				order.push(name.clone());
				named.insert(name, member);
			}
			(order, named)
		};
		let ((order_a, a), (order_b, b)) = (index(a), index(b));
		for (ours, theirs, which) in [(&a, &b, "first"), (&b, &a, "second")] {
			for name in ours.keys().filter(|name| !theirs.contains_key(*name)) {
				let present = |here| if here { "present" } else { "absent" };
				self.unexplained(
					&format!("{path}!{name}"),
					format!("only the {which} build's archive has it"),
					present(which == "first"),
					present(which == "second"),
				);
			}
		}
		let common = |order: &[String], other: &BTreeMap<String, Member>| -> Vec<String> {
			order
				.iter()
				.filter(|name| other.contains_key(*name))
				.cloned()
				.collect()
		};
		let (order_a, order_b) = (common(&order_a, &b), common(&order_b, &a));
		if let Some(position) = order_a.iter().zip(&order_b).position(|(a, b)| a != b) {
			self.add(
				path,
				Cause::Ordering,
				Certainty::Certain,
				format!(
					"the {format} archive has the same members in another order from member {}",
					position + 1
				),
				order_a[position].clone(),
				order_b[position].clone(),
			);
		}
		// One finding for a kind of metadata that differs in many members.
		let mut fields: BTreeMap<&str, Vec<(&str, &str, &str)>> = BTreeMap::new();
		let mut times = Vec::new();
		for (name, a) in &a {
			let Some(b) = b.get(name) else {
				continue;
			};
			if let (Some(first), Some(second)) = (a.time, b.time)
				&& first != second
			{
				times.push((name, first, second));
			}
			for ((field, first), (_, second)) in a.fields.iter().zip(&b.fields) {
				if first != second {
					fields.entry(field).or_default().push((name, first, second));
				}
			}
		}
		let many = |count: usize, name: &str| {
			if count == 1 {
				format!("member '{name}'")
			} else {
				format!("{count} members, '{name}' the first")
			}
		};
		if let Some((name, first, second)) = times.first() {
			self.add(
				path,
				Cause::Timestamp,
				Certainty::Certain,
				format!(
					"the {format} archive stores modification times: {}",
					many(times.len(), name)
				),
				utc(*first),
				utc(*second),
			);
		}
		for (field, members) in fields {
			let (name, first, second) = members[0];
			self.add(
				path,
				Cause::ArchiveMetadata,
				Certainty::Certain,
				format!(
					"the {format} archive stores another {field}: {}",
					many(members.len(), name)
				),
				first,
				second,
			);
		}
		for (name, a) in &a {
			if let Some(b) = b.get(name) {
				self.contents(&format!("{path}!{name}"), &a.data, &b.data, depth + 1);
			}
		}
		true
	}

	fn elf(&mut self, path: &str, a: &[u8], b: &[u8], depth: usize) -> bool {
		let (Some(sections_a), Some(sections_b)) = (elf_sections(a), elf_sections(b)) else {
			return false;
		};
		let names = |sections: &[(String, Vec<u8>)]| -> Vec<String> {
			sections.iter().map(|(name, _)| name.clone()).collect()
		};
		let (names_a, names_b) = (names(&sections_a), names(&sections_b));
		if names_a != names_b {
			let only = |ours: &[String], theirs: &[String]| {
				let only: Vec<&str> = ours
					.iter()
					.filter(|name| !theirs.contains(name))
					.map(String::as_str)
					.collect();
				if only.is_empty() {
					format!("{} sections", ours.len())
				} else {
					only.join(", ")
				}
			};
			self.unexplained(
				path,
				"the ELF sections are not the same",
				&only(&names_a, &names_b),
				&only(&names_b, &names_a),
			);
		}
		let mut sections: BTreeMap<&str, &[u8]> = BTreeMap::new();
		for (name, data) in &sections_b {
			sections.entry(name).or_insert(data);
		}
		let mut derived = Vec::new();
		for (name, data) in &sections_a {
			let Some(other) = sections.remove(name.as_str()) else {
				continue;
			};
			if data == other {
				continue;
			}
			match name.as_str() {
				".note.gnu.build-id" => derived.push((
					name,
					"the build ID, which the linker computes from the rest of the file",
					data.as_slice(),
					other,
				)),
				".gnu_debuglink" => derived.push((
					name,
					"the checksum of the separate debug file",
					data.as_slice(),
					other,
				)),
				_ => self.contents(&format!("{path}!{name}"), data, other, depth + 1),
			}
		}
		for (name, what, a, b) in derived {
			let tail = |data: &[u8]| {
				excerpt(
					&data[data.len().saturating_sub(if name == ".gnu_debuglink" {
						4
					} else {
						20
					})..],
				)
			};
			self.add(
				&format!("{path}!{name}"),
				Cause::Derived,
				Certainty::Certain,
				what,
				tail(a),
				tail(b),
			);
		}
		true
	}

	fn bytecode(&mut self, path: &str, a: &[u8], b: &[u8], depth: usize) -> bool {
		let word = |data: &[u8], at: usize| {
			u32::from_le_bytes(data[at..at + 4].try_into().expect("4 bytes"))
		};
		if word(a, 0) != word(b, 0) || word(a, 4) != 0 || word(b, 4) != 0 {
			return false;
		}
		if word(a, 8) != word(b, 8) {
			self.add(
				path,
				Cause::Timestamp,
				Certainty::Certain,
				"the Python bytecode stores its source's modification time",
				utc(word(a, 8).into()),
				utc(word(b, 8).into()),
			);
		}
		self.contents(&format!("{path}!code"), &a[12..], &b[12..], depth + 1);
		true
	}

	/// Compare text by its lines.
	fn text(&mut self, path: &str, a: &[u8], b: &[u8]) {
		let lines = |data: &'_ [u8]| -> Vec<Vec<u8>> {
			data.split(|byte| *byte == b'\n')
				.map(<[u8]>::to_vec)
				.collect()
		};
		let (a, b) = (lines(a), lines(b));
		let sorted = |lines: &[Vec<u8>]| {
			let mut lines = lines.to_vec();
			lines.sort();
			lines
		};
		if a.len() == b.len() && a != b && sorted(&a) == sorted(&b) {
			let position = a.iter().zip(&b).position(|(a, b)| a != b).expect("differ");
			self.add(
				path,
				Cause::Ordering,
				Certainty::Certain,
				format!(
					"the same {} lines are in another order from line {}",
					a.len(),
					position + 1
				),
				excerpt(&a[position]),
				excerpt(&b[position]),
			);
			return;
		}
		// Lines between equal ones are paired by position.
		let start = a.iter().zip(&b).take_while(|(a, b)| a == b).count();
		let end = a[start..]
			.iter()
			.rev()
			.zip(b[start..].iter().rev())
			.take_while(|(a, b)| a == b)
			.count();
		let (middle_a, middle_b) = (&a[start..a.len() - end], &b[start..b.len() - end]);
		if middle_a.len() != middle_b.len() {
			self.unexplained(
				path,
				format!("other lines from line {}", start + 1),
				&format!(
					"{} lines: {}",
					middle_a.len(),
					excerpt(middle_a.first().map_or(b"", |line| line))
				),
				&format!(
					"{} lines: {}",
					middle_b.len(),
					excerpt(middle_b.first().map_or(b"", |line| line))
				),
			);
			return;
		}
		let differing: Vec<usize> = (0..middle_a.len())
			.filter(|index| middle_a[*index] != middle_b[*index])
			.collect();
		for index in differing.iter().take(PER_FILE) {
			self.strings(
				path,
				&format!("line {}", start + index + 1),
				&middle_a[*index],
				&middle_b[*index],
			);
		}
		self.more(path, differing.len(), "lines");
	}

	fn more(&mut self, path: &str, count: usize, what: &str) {
		if count > PER_FILE {
			self.unexplained(
				path,
				format!(
					"{} more {what} differ and were not looked into",
					count - PER_FILE
				),
				"",
				"",
			);
		}
	}

	/// Report two different strings, explained if they can be.
	fn strings(&mut self, path: &str, place: &str, a: &[u8], b: &[u8]) {
		match self.explain(a, b) {
			Some(explained) => self.add(
				path,
				explained.cause,
				explained.certainty,
				format!("{place}: {}", explained.why),
				excerpt(a),
				excerpt(b),
			),
			None => {
				let (start, _, _) = differing(a, b);
				self.unexplained(
					path,
					format!("{place} differs from column {}", start + 1),
					&excerpt(a),
					&excerpt(b),
				);
			}
		}
	}

	/// The evidence that two values are the times of their builds.
	fn times(&self, a: i64, b: i64, length: i64) -> Option<(Certainty, &'static str)> {
		let [first, second] = self.builds.periods;
		let within = |period: Option<Period>, time: i64, slack: i64| {
			period.is_none_or(|period| {
				Period {
					start: period.start - slack - length,
					end: period.end + slack,
				}
				.contains(time)
			})
		};
		if within(first, a, 0) && within(second, b, 0) {
			Some(match (first, second) {
				(Some(_), Some(_)) => (Certainty::Certain, "each is the time of its own build"),
				(None, Some(_)) => (
					Certainty::Likely,
					"the second is the time of its build; when the first was built is unknown",
				),
				_ => (
					Certainty::Likely,
					"both are times; when the builds ran is unknown",
				),
			})
		} else if within(first, a, 14 * 3600) && within(second, b, 14 * 3600) {
			Some((
				Certainty::Likely,
				"each is within hours of its own build, as in another time zone",
			))
		} else {
			None
		}
	}

	/// Why two pieces of text differ, if there is evidence.
	fn explain(&self, a: &[u8], b: &[u8]) -> Option<Explained> {
		let (Ok(whole_a), Ok(whole_b)) = (std::str::from_utf8(a), std::str::from_utf8(b)) else {
			return None;
		};
		// The same words in another order.
		let words = |text: &str| -> Vec<String> {
			let mut words: Vec<String> = text
				.split(|c: char| c.is_whitespace() || ",;|{}[]()".contains(c))
				.filter(|word| !word.is_empty())
				.map(str::to_owned)
				.collect();
			words.sort();
			words
		};
		let words_a = words(whole_a);
		if words_a.len() > 1 && words_a == words(whole_b) {
			return Some(Explained {
				cause: Cause::Ordering,
				certainty: Certainty::Certain,
				why: format!("the same {} parts are in another order", words_a.len()),
			});
		}
		let (start, end_a, end_b) = differing(a, b);
		let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
		let token = |bytes: &[u8], end: usize, test: fn(u8) -> bool| {
			text(widen(bytes, start.min(end), end, test))
		};

		// A whole number that is a time, in seconds or a finer unit.
		let digits = |byte: u8| byte.is_ascii_digit();
		let (number_a, number_b) = (token(a, end_a, digits), token(b, end_b, digits));
		for (length, unit) in [(10, 1), (13, 1000), (16, 1_000_000), (19, 1_000_000_000)] {
			if number_a.len() == length
				&& number_b.len() == length
				&& let (Ok(a), Ok(b)) = (number_a.parse::<i64>(), number_b.parse::<i64>())
				&& let (a, b) = (a / unit, b / unit)
				&& (315_532_800..7_258_118_400).contains(&a)
				&& (315_532_800..7_258_118_400).contains(&b)
				&& let Some((certainty, why)) = self.times(a, b, 0)
			{
				return Some(Explained {
					cause: Cause::Timestamp,
					certainty,
					why: format!("seconds since 1970: {why}"),
				});
			}
		}

		// Paths, before their digits are taken for dates.
		let in_path = |byte: u8| {
			byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-' | b'+')
		};
		let (path_a, path_b) = (token(a, end_a, in_path), token(b, end_b, in_path));
		let temporary = |path: &str| {
			let below = |directory: &str| {
				path.find(&format!("{}/", directory.trim_end_matches('/')))
					.is_some_and(|at| at == 0 || !path.as_bytes()[at - 1].is_ascii_alphanumeric())
			};
			below("/tmp")
				|| below("/var/tmp")
				|| self
					.builds
					.build_dirs
					.iter()
					.any(|directory| below(directory))
		};
		if temporary(&path_a) && temporary(&path_b) {
			return Some(Explained {
				cause: Cause::BuildPath,
				certainty: Certainty::Certain,
				why: "a path in a directory of the build, with another name each time".into(),
			});
		}

		// Dates, read from the whole string: their parts differ on their own.
		match (moment(whole_a), moment(whole_b)) {
			(Some(Moment::At(a, length)), Some(Moment::At(b, _))) if a != b => {
				if let Some((certainty, why)) = self.times(a, b, length) {
					return Some(Explained {
						cause: Cause::EmbeddedDate,
						certainty,
						why: format!("a date: {why}"),
					});
				}
			}
			(Some(Moment::OfDay(a)), Some(Moment::OfDay(b))) if a != b => {
				let [first, second] = self.builds.periods;
				let near = [(first, a), (second, b)].iter().all(|(period, time)| {
					period.is_none_or(|period| {
						// The time of day on the day the build ended or the one before.
						(0..2).any(|day| {
							let midnight = (period.end.div_euclid(86400) - day) * 86400;
							(period.start - 60..=period.end + 60).contains(&(midnight + time))
						})
					})
				});
				if near {
					return Some(Explained {
						cause: Cause::EmbeddedDate,
						certainty: Certainty::Likely,
						why: "a time of day that fits the builds".into(),
					});
				}
			}
			_ => {}
		}

		let identifier = |byte: u8| byte.is_ascii_hexdigit() || byte == b'-';
		if let (Some(random_a), Some(random_b)) = (
			uuid(&token(a, end_a, identifier)),
			uuid(&token(b, end_b, identifier)),
		) {
			return Some(if random_a && random_b {
				Explained {
					cause: Cause::Randomness,
					certainty: Certainty::Certain,
					why: "a random UUID (version 4)".into(),
				}
			} else {
				Explained {
					cause: Cause::Randomness,
					certainty: Certainty::Likely,
					why: "a UUID that is not of the random version".into(),
				}
			});
		}
		None
	}

	/// Compare data that is neither text nor of a known format.
	fn binary(&mut self, path: &str, a: &[u8], b: &[u8]) {
		let regions: Vec<(usize, usize, usize)> = if a.len() == b.len() {
			let mut regions: Vec<(usize, usize, usize)> = Vec::new();
			for index in (0..a.len()).filter(|index| a[*index] != b[*index]) {
				match regions.last_mut() {
					// Close differences are parts of one.
					Some((_, end, _)) if index - *end < 8 => *end = index + 1,
					_ => regions.push((index, index + 1, index + 1)),
				}
			}
			regions
				.into_iter()
				.map(|(start, end, _)| (start, end, end))
				.collect()
		} else {
			vec![differing(a, b)]
		};
		for (start, end_a, end_b) in regions.iter().take(PER_FILE).copied() {
			let printable = |byte: u8| (32..127).contains(&byte);
			let (string_a, string_b) = (
				widen(a, start, end_a, printable),
				widen(b, start, end_b, printable),
			);
			let place = format!("offset {start:#x}");
			if string_a.len().min(string_b.len()) >= 4
				&& string_a.iter().chain(string_b).all(|byte| printable(*byte))
				&& let Some(explained) = self.explain(string_a, string_b)
			{
				self.add(
					path,
					explained.cause,
					explained.certainty,
					format!("{place}: {}", explained.why),
					excerpt(string_a),
					excerpt(string_b),
				);
				continue;
			}
			// A 32-bit number near the difference that is the build's time.
			// Without the builds' times anything could be one.
			let stamp = (start.saturating_sub(3)..=start)
				.filter(|at| {
					self.builds.periods.iter().all(Option::is_some)
						&& end_a - at <= 8
						&& at + 4 <= a.len().min(b.len())
				})
				.flat_map(|at| [(at, false), (at, true)])
				.find_map(|(at, big)| {
					let read = |data: &[u8]| {
						let bytes: [u8; 4] = data[at..at + 4].try_into().expect("4 bytes");
						i64::from(if big {
							u32::from_be_bytes(bytes)
						} else {
							u32::from_le_bytes(bytes)
						})
					};
					let (a, b) = (read(a), read(b));
					match self.times(a, b, 0) {
						Some((Certainty::Certain, why)) => Some((at, a, b, why)),
						_ => None,
					}
				});
			if let Some((at, first, second, why)) = stamp {
				self.add(
					path,
					Cause::Timestamp,
					Certainty::Certain,
					format!("offset {at:#x} holds a 32-bit time: {why}"),
					utc(first),
					utc(second),
				);
				continue;
			}
			let shown = excerpts(&a[start..end_a], &b[start..end_b]);
			self.unexplained(
				path,
				format!(
					"{} differ at {place}",
					if end_a - start == 1 && end_b - start == 1 {
						"1 byte".into()
					} else if end_a == end_b {
						format!("{} bytes", end_a - start)
					} else {
						format!("{} and {} bytes", end_a - start, end_b - start)
					}
				),
				&shown[0],
				&shown[1],
			);
		}
		self.more(path, regions.len(), "places");
	}
}

fn same_contents(first: &Path, second: &Path) -> io::Result<bool> {
	let (first, second) = (File::open(first)?, File::open(second)?);
	if first.metadata()?.len() != second.metadata()?.len() {
		return Ok(false);
	}
	let mut first = BufReader::with_capacity(1 << 16, first);
	let mut second = BufReader::with_capacity(1 << 16, second);
	let (mut a, mut b) = (vec![0; 1 << 16], vec![0; 1 << 16]);
	loop {
		let count = first.read(&mut a)?;
		if count == 0 {
			return Ok(true);
		}
		second.read_exact(&mut b[..count])?;
		if a[..count] != b[..count] {
			return Ok(false);
		}
	}
}

fn tar_members(data: &[u8]) -> Option<Vec<Member>> {
	let mut members = Vec::new();
	for entry in tar::Archive::new(data).entries().ok()? {
		let mut entry = entry.ok()?;
		let header = entry.header().clone();
		let mut contents = Vec::new();
		let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
		let link = entry
			.link_name_bytes()
			.map(|link| String::from_utf8_lossy(&link).into_owned())
			.unwrap_or_default();
		entry.read_to_end(&mut contents).ok()?;
		let user = |name: Option<&[u8]>, id: io::Result<u64>| {
			format!(
				"{} ({})",
				String::from_utf8_lossy(name.unwrap_or_default()),
				id.unwrap_or(0)
			)
		};
		members.push(Member {
			name,
			time: Some(header.mtime().ok()? as i64),
			fields: vec![
				("owner", user(header.username_bytes(), header.uid())),
				("group", user(header.groupname_bytes(), header.gid())),
				("mode", format!("{:o}", header.mode().ok()?)),
				("type", format!("{:?}", header.entry_type())),
				("link target", link),
			],
			data: contents,
		});
	}
	Some(members)
}

fn ar_members(data: &[u8]) -> Option<Vec<Member>> {
	let mut members = Vec::new();
	let mut names: &[u8] = b"";
	let mut at = 8;
	while at + 60 <= data.len() {
		let header = &data[at..at + 60];
		let field = |range: std::ops::Range<usize>| {
			String::from_utf8_lossy(&header[range]).trim().to_owned()
		};
		let size: usize = field(48..58).parse().ok()?;
		let contents = data.get(at + 60..at + 60 + size)?;
		at += 60 + size + size % 2;
		let mut name = field(0..16);
		if name == "//" {
			names = contents;
		} else if let Some(offset) = name
			.strip_prefix('/')
			.and_then(|offset| offset.parse::<usize>().ok())
		{
			let rest = names.get(offset..)?;
			let end = rest.iter().position(|byte| *byte == b'\n')?;
			name = String::from_utf8_lossy(&rest[..end]).into_owned();
		}
		if name.len() > 1 && name != "//" {
			name = name.trim_end_matches('/').to_owned();
		} else if name == "/" {
			name = "symbol table".into();
		}
		members.push(Member {
			name,
			time: field(16..28).parse().ok(),
			fields: vec![
				("owner", field(28..34)),
				("group", field(34..40)),
				("mode", field(40..48)),
			],
			data: contents.to_vec(),
		});
	}
	Some(members)
}

fn zip_members(data: &[u8]) -> Option<Vec<Member>> {
	let short = |at: usize| Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?));
	let long = |at: usize| Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?));
	// The end record is followed by a comment of at most 64 KiB.
	let end = (data.len().saturating_sub(22 + 65535)..=data.len().checked_sub(22)?)
		.rev()
		.find(|at| data[*at..].starts_with(b"PK\x05\x06"))?;
	let mut at = long(end + 16)? as usize;
	let mut members = Vec::new();
	for _ in 0..short(end + 10)? {
		if long(at)? != 0x0201_4b50 {
			return None;
		}
		let (method, time, date) = (short(at + 10)?, short(at + 12)?, short(at + 14)?);
		let size = long(at + 20)? as usize;
		let lengths = [short(at + 28)?, short(at + 30)?, short(at + 32)?].map(usize::from);
		let local = long(at + 42)? as usize;
		let name = data.get(at + 46..at + 46 + lengths[0])?;
		let extra = data.get(at + 46 + lengths[0]..at + 46 + lengths[0] + lengths[1])?;
		let start = local + 30 + usize::from(short(local + 26)?) + usize::from(short(local + 28)?);
		let stored = data.get(start..start.checked_add(size)?)?;
		let contents = match method {
			0 => stored.to_vec(),
			8 => {
				let mut contents = Vec::new();
				flate2::read::DeflateDecoder::new(stored)
					.take(LIMIT)
					.read_to_end(&mut contents)
					.ok()?;
				contents
			}
			_ => return None,
		};
		let (time, date) = (i64::from(time), i64::from(date));
		members.push(Member {
			name: String::from_utf8_lossy(name).into_owned(),
			time: Some(
				days(1980 + (date >> 9), date >> 5 & 15, date & 31) * 86400
					+ (time >> 11) * 3600
					+ (time >> 5 & 63) * 60
					+ (time & 31) * 2,
			),
			fields: vec![
				("mode", format!("{:o}", long(at + 38)? >> 16)),
				("compression method", method.to_string()),
				("creator", short(at + 4)?.to_string()),
				("extra field (precise times or owners)", excerpt(extra)),
			],
			data: contents,
		});
		at += 46 + lengths.iter().sum::<usize>();
	}
	Some(members)
}

/// The sections of an ELF file that have contents, in file order. Sections
/// that only hold offsets into others are left out: they follow from them.
fn elf_sections(data: &[u8]) -> Option<Vec<(String, Vec<u8>)>> {
	let wide = match data.get(4)? {
		1 => false,
		2 => true,
		_ => return None,
	};
	let big = *data.get(5)? == 2;
	let number = |at: usize, length: usize| -> Option<u64> {
		let bytes = data.get(at..at + length)?;
		let fold = |value: u64, byte: &u8| value << 8 | u64::from(*byte);
		Some(if big {
			bytes.iter().fold(0, fold)
		} else {
			bytes.iter().rev().fold(0, fold)
		})
	};
	let (table, entry, count, names) = if wide {
		(
			number(40, 8)?,
			number(58, 2)?,
			number(60, 2)?,
			number(62, 2)?,
		)
	} else {
		(
			number(32, 4)?,
			number(46, 2)?,
			number(48, 2)?,
			number(50, 2)?,
		)
	};
	if table == 0 || count == 0 {
		return None;
	}
	let header = |index: u64| -> Option<(u64, u64, usize, usize)> {
		let at = usize::try_from(table.checked_add(index.checked_mul(entry)?)?).ok()?;
		let (offset, size) = if wide {
			(number(at + 24, 8)?, number(at + 32, 8)?)
		} else {
			(number(at + 16, 4)?, number(at + 20, 4)?)
		};
		Some((
			number(at, 4)?,
			number(at + 4, 4)?,
			usize::try_from(offset).ok()?,
			usize::try_from(size).ok()?,
		))
	};
	let (_, _, offset, size) = header(names)?;
	let strings = data.get(offset..offset.checked_add(size)?)?;
	let mut sections = Vec::new();
	for index in 0..count {
		let (name, kind, offset, size) = header(index)?;
		const NULL: u64 = 0;
		const NOBITS: u64 = 8;
		if matches!(kind, NULL | NOBITS) {
			continue;
		}
		let name = strings.get(name as usize..)?;
		let end = name.iter().position(|byte| *byte == 0)?;
		sections.push((
			String::from_utf8_lossy(&name[..end]).into_owned(),
			data.get(offset..offset.checked_add(size)?)?.to_vec(),
		));
	}
	Some(sections)
}

#[cfg(test)]
mod tests {
	use super::*;

	const FIRST: i64 = 1_790_000_000;
	const SECOND: i64 = 1_797_870_090;

	#[test]
	fn both_sides_of_a_difference_are_written_alike() {
		assert_eq!(excerpts(b"one", b"two"), ["one", "two"]);
		assert_eq!(excerpts(b"one", b"\xe4\x53"), ["6f 6e 65", "e4 53"]);
		// A character that the cut splits does not make a text binary.
		let long = format!("{}\u{e9}", "a".repeat(EXCERPT - 1));
		assert_eq!(
			excerpt(long.as_bytes()),
			format!("{}...", "a".repeat(EXCERPT - 1))
		);
	}

	fn builds() -> Builds {
		Builds {
			periods: [
				Some(Period {
					start: FIRST - 100,
					end: FIRST + 5,
				}),
				Some(Period {
					start: SECOND - 20,
					end: SECOND + 5,
				}),
			],
			build_dirs: vec!["/build".into()],
		}
	}

	fn causes(path: &str, a: &[u8], b: &[u8]) -> Vec<(Cause, Certainty)> {
		let builds = builds();
		let mut comparison = Comparison {
			builds: &builds,
			findings: Vec::new(),
		};
		comparison.contents(path, a, b, 0);
		comparison
			.findings
			.iter()
			.map(|finding| (finding.cause, finding.certainty))
			.collect()
	}

	#[test]
	fn times_are_written_and_read_back() {
		assert_eq!(utc(0), "1970-01-01 00:00:00 UTC");
		assert_eq!(utc(951_782_400), "2000-02-29 00:00:00 UTC");
		assert_eq!(days(2000, 2, 29) * 86400, 951_782_400);
		for text in [
			"2026-12-21T16:21:30Z",
			"Mon Dec 21 16:21:30 UTC 2026",
			"built Dec 21 2026 16:21:30",
			"20261221 16:21:30",
			"2026/12/21 16:21:30",
			"21 December 2026 16:21:30",
		] {
			assert_eq!(moment(text), Some(Moment::At(1_797_870_090, 60)), "{text}");
		}
		assert_eq!(
			moment("Dec 21 2026"),
			Some(Moment::At(1_797_811_200, 86400))
		);
		assert_eq!(moment("at 16:21:30"), Some(Moment::OfDay(58890)));
		assert_eq!(moment("version 1.2.3 of 12"), None);
	}

	#[test]
	fn a_cause_needs_evidence() {
		use Cause::*;
		use Certainty::*;
		let one = |a: &str, b: &str| causes("file", a.as_bytes(), b.as_bytes());
		assert_eq!(
			one("at 1790000000\n", "at 1797870090\n"),
			[(Timestamp, Certain)]
		);
		// Numbers that are not the builds' times are just numbers.
		assert_eq!(
			one("n 1400000000", "n 1500000000"),
			[(Unexplained, Certain)]
		);
		assert_eq!(one(&utc(FIRST), &utc(SECOND)), [(EmbeddedDate, Certain)]);
		// A date that is not either build's is no evidence.
		assert_eq!(
			one("2001-01-01 00:00:00", "2002-02-02 00:00:00"),
			[(Unexplained, Certain)]
		);
		assert_eq!(one("a\nb\nc\n", "c\na\nb\n"), [(Ordering, Certain)]);
		assert_eq!(one("x={a, b, c}", "x={c, a, b}"), [(Ordering, Certain)]);
		assert_eq!(
			one("in /build/tmp.aB3 now", "in /build/tmp.Zx9 now"),
			[(BuildPath, Certain)]
		);
		// The same words around `/build` as part of a longer name.
		assert_eq!(
			one("https://x.org/build/1", "https://x.org/build/2"),
			[(Unexplained, Certain)]
		);
		assert_eq!(
			one(
				"id 9f1c7c1e-52a5-4c1b-9d53-0c4e4b6a8d11",
				"id 0a7d9b8c-0f3e-4d6a-8b1f-1e2d3c4b5a69"
			),
			[(Randomness, Certain)]
		);
		assert_eq!(one("n 7", "n 9"), [(Unexplained, Certain)]);
	}

	#[test]
	fn archives_and_objects_are_looked_into() {
		let ar = |time: i64, body: &str| {
			let mut data = b"!<arch>\n".to_vec();
			data.extend(
				format!(
					"{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
					"member/",
					time,
					0,
					0,
					"100644",
					body.len()
				)
				.bytes(),
			);
			data.extend(body.bytes());
			data
		};
		assert_eq!(
			causes("lib.a", &ar(FIRST, "same"), &ar(SECOND, "same")),
			[(Cause::Timestamp, Certainty::Certain)]
		);
		assert_eq!(
			causes("lib.a", &ar(0, "a\nb"), &ar(0, "b\na")),
			[(Cause::Ordering, Certainty::Certain)]
		);
		let pyc = |time: i64| {
			let mut data = b"\xa7\x0d\r\n\0\0\0\0".to_vec();
			data.extend((time as u32).to_le_bytes());
			data.extend(b"\x10\0\0\0code\0\x01");
			data
		};
		assert_eq!(
			causes("a.pyc", &pyc(FIRST), &pyc(SECOND)),
			[(Cause::Timestamp, Certainty::Certain)]
		);
		// A damaged archive is data, not an error.
		assert_eq!(
			causes("a.zip", b"PK\x03\x04\0abcdef", b"PK\x03\x04\0abcxyz"),
			[(Cause::Unexplained, Certainty::Certain)]
		);
	}
}
