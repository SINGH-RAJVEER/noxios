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
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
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

/// A word of a text and where it starts.
type Word<'a> = (usize, &'a str);

const MONTHS: [&str; 12] = [
	"Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

fn number(word: &str) -> Option<i64> {
	(!word.is_empty() && word.bytes().all(|byte| byte.is_ascii_digit()))
		.then(|| word.parse().ok())?
}

/// The time zones that `date` and build tools print by name.
const ZONES: [&str; 30] = [
	"Z", "UTC", "GMT", "EST", "EDT", "CST", "CDT", "MST", "MDT", "PST", "PDT", "WET", "WEST",
	"CET", "CEST", "EET", "EEST", "BST", "IST", "JST", "KST", "MSK", "HST", "AKST", "AKDT", "AEST",
	"AEDT", "NZST", "NZDT", "SAST",
];

/// The seconds since midnight of `HH:MM`, `HH:MM:SS` or, after a `T`,
/// `HHMMSS` at the start of `word`, and the length of that.
fn clock(word: &str) -> Option<(i64, usize)> {
	let bytes = word.as_bytes();
	let two = |at: usize| number(word.get(at..at + 2)?);
	if bytes.get(2) != Some(&b':') {
		return None;
	}
	let (hour, minute) = (two(0)?, two(3)?);
	let (second, length) = if bytes.get(5) == Some(&b':') {
		(two(6)?, 8)
	} else {
		(0, 5)
	};
	(hour < 24 && minute < 60 && second < 61)
		.then_some((hour * 3600 + minute * 60 + second, length))
}

/// The date that starts at the word `index`.
struct Date {
	midnight: i64,
	/// The last word of it, and how much of that belongs to it.
	last: usize,
	length: usize,
	/// The time of day if that is in the same word.
	time: Option<i64>,
}

fn date_at(words: &[Word<'_>], index: usize) -> Option<Date> {
	let date = |year: i64, month: i64, day: i64| -> Option<i64> {
		((1980..2200).contains(&year) && (1..13).contains(&month) && (1..32).contains(&day))
			.then(|| days(year, month, day) * 86400)
	};
	let word = words[index].1;
	let (numeric, time) = match word.split_once('T') {
		Some((numeric, time)) => (
			numeric,
			clock(time).or_else(|| {
				let compact = time.get(..6)?;
				number(compact)?;
				let spelled = format!("{}:{}:{}", &compact[..2], &compact[2..4], &compact[4..]);
				Some((clock(&spelled)?.0, 6))
			}),
		),
		None => (word, None),
	};
	let in_word = |midnight: i64| Date {
		midnight,
		last: index,
		length: numeric.len() + time.map_or(0, |(_, length)| 1 + length),
		time: time.map(|(time, _)| time),
	};
	let in_words = |midnight: i64, last: usize| Date {
		midnight,
		last,
		length: words[last].1.len(),
		time: None,
	};
	for separator in ['-', '/'] {
		let parts: Vec<&str> = numeric.split(separator).collect();
		if let [year, month, day] = parts[..]
			&& year.len() == 4
			&& let (Some(year), Some(month), Some(day)) = (number(year), number(month), number(day))
			&& let Some(found) = date(year, month, day)
		{
			return Some(in_word(found));
		}
	}
	if numeric.len() == 8
		&& let Some(value) = number(numeric)
		&& let Some(found) = date(value / 10000, value / 100 % 100, value % 100)
	{
		return Some(in_word(found));
	}
	let month = |word: &str| {
		MONTHS
			.iter()
			.position(|month| word.starts_with(month) && word.len() <= 9)
			.map(|month| month as i64 + 1)
	};
	let neighbour = |offset: usize| words.get(offset).and_then(|(_, word)| number(word));
	// Only a time of day, with its fraction and zone, may be between the
	// day and the year.
	let year = |from: usize| {
		for offset in from..words.len().min(from + 5) {
			if let Some(year) = neighbour(offset).filter(|year| (1980..2200).contains(year)) {
				return Some((year, offset));
			}
			let word = words[offset].1;
			if clock(word).is_none_or(|(_, length)| length != word.len())
				&& !ZONES.contains(&word)
				&& !(number(word).is_some()
					&& (word.len() == 4 || clock(words[offset - 1].1).is_some()))
			{
				return None;
			}
		}
		None
	};
	let day = |offset: usize| neighbour(offset).filter(|day| (1..32).contains(day));
	if let Some(month) = month(word) {
		let day = day(index + 1)?;
		let (year, last) = year(index + 2)?;
		return Some(in_words(date(year, month, day)?, last));
	}
	let (first, month) = (day(index)?, month(words.get(index + 1)?.1)?);
	let (year, last) = year(index + 2)?;
	Some(in_words(date(year, month, first)?, last))
}

/// The end of what belongs to a time of day that ends at `at`: a fraction of
/// a second and a time zone.
fn zone_end(text: &str, at: usize) -> usize {
	let digits = |text: &str| text.bytes().take_while(u8::is_ascii_digit).count();
	let mut end = at;
	if let Some(rest) = text[end..].strip_prefix(['.', ',']) {
		let fraction = digits(rest);
		if fraction > 0 {
			end += 1 + fraction;
		}
	}
	let rest = &text[end..];
	let spaced = rest.strip_prefix(' ').unwrap_or(rest);
	let gap = rest.len() - spaced.len();
	if let Some(offset) = spaced.strip_prefix(['+', '-']) {
		let length = offset
			.bytes()
			.take_while(|byte| byte.is_ascii_digit() || *byte == b':')
			.count();
		if matches!(length, 4 | 5) || length == 2 && gap == 0 {
			return end + gap + 1 + length;
		}
	}
	let letters = spaced.bytes().take_while(u8::is_ascii_alphanumeric).count();
	if ZONES.contains(&&spaced[..letters]) {
		return end + gap + letters;
	}
	end
}

/// The dates and times of day in `text` and where they are, in the forms
/// build tools print: ISO 8601, `date`, C's `__DATE__` and `__TIME__`, and
/// `YYYYMMDD`.
fn moments(text: &str) -> Vec<(Moment, Range<usize>)> {
	let mut words: Vec<Word<'_>> = Vec::new();
	let mut start = None;
	for (at, c) in text.char_indices().chain([(text.len(), ' ')]) {
		if c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '/') {
			start.get_or_insert(at);
		} else if let Some(start) = start.take() {
			words.push((start, &text[start..at]));
		}
	}
	let mut found = Vec::new();
	let mut index = 0;
	while index < words.len() {
		let Some(date) = date_at(&words, index) else {
			let (start, word) = words[index];
			if let Some((time, length)) = clock(word) {
				found.push((Moment::OfDay(time), start..zone_end(text, start + length)));
			}
			index += 1;
			continue;
		};
		let last = date.last;
		let (mut from, mut to) = (words[index].0, words[last].0 + date.length);
		let (mut time, mut next) = (date.time, last + 1);
		if time.is_some() {
			to = zone_end(text, to);
		} else {
			// The time of day is in the date, or next to it.
			let near = (index..=last)
				.chain([last + 1])
				.chain((words.get(last + 1).map(|word| word.1) == Some("at")).then_some(last + 2))
				.find_map(|at| {
					let (start, word) = *words.get(at)?;
					let (time, length) = clock(word)?;
					Some((time, start + length, at))
				});
			if let Some((clock, end, at)) = near {
				time = Some(clock);
				to = to.max(zone_end(text, end));
				next = next.max(at + 1);
			} else if index > 0
				&& let Some((clock, _)) = clock(words[index - 1].1)
				&& found
					.pop_if(|(moment, _)| matches!(moment, Moment::OfDay(_)))
					.is_some()
			{
				time = Some(clock);
				from = words[index - 1].0;
			}
		}
		if index > 0
			&& WEEKDAYS
				.iter()
				.any(|day| words[index - 1].1.starts_with(day) && words[index - 1].1.len() <= 9)
		{
			from = from.min(words[index - 1].0);
		}
		found.push((
			match time {
				Some(time) => Moment::At(date.midnight + time, 60),
				None => Moment::At(date.midnight, 86400),
			},
			from..to,
		));
		index = next;
	}
	found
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
fn widen(bytes: &[u8], start: usize, end: usize, test: impl Fn(u8) -> bool) -> Range<usize> {
	let start = bytes[..start]
		.iter()
		.rposition(|byte| !test(*byte))
		.map_or(0, |position| position + 1);
	let end = bytes[end..]
		.iter()
		.position(|byte| !test(*byte))
		.map_or(bytes.len(), |position| end + position);
	start..end
}

/// Widen the position `at` to where `test` stops holding on both sides.
fn token(bytes: &[u8], at: usize, test: impl Fn(u8) -> bool) -> Range<usize> {
	let at = at.min(bytes.len());
	widen(bytes, at, at, test)
}

/// What Nix named the directory of a build for, if `name` is such a name: the
/// process in `nix-PID-N` (nothing), or the derivation in
/// `nix-build-NAME.drv-N`.
fn names_a_build(name: &str) -> Option<Option<&str>> {
	let (name, last) = name.strip_prefix("nix-")?.rsplit_once('-')?;
	number(last)?;
	if number(name).is_some() {
		return Some(None);
	}
	name.strip_prefix("build-")?.strip_suffix(".drv").map(Some)
}

/// Whether two names look like ones that were made up for a build. Any program
/// may give a file such a name on purpose, so that is never certain, but for
/// the names with `.drv` that only Nix has.
fn temporary_names(a: &str, b: &str) -> Option<Certainty> {
	match (names_a_build(a), names_a_build(b)) {
		// Only the number is made up. Another derivation is another input.
		(Some(Some(a)), Some(Some(b))) => return (a == b).then_some(Certainty::Certain),
		(Some(_), Some(_)) => return Some(Certainty::Likely),
		_ => {}
	}
	if a.len() != b.len() {
		return None;
	}
	let start = differing(a.as_bytes(), b.as_bytes()).0;
	let random = |name: &str| {
		let range = token(name.as_bytes(), start, |byte| {
			byte.is_ascii_alphanumeric() || byte == b'_'
		});
		(range.start, name[range].to_owned())
	};
	let ((at, random_a), (_, random_b)) = (random(a), random(b));
	// Two random names have hardly a character in common, unlike `part01` and
	// `part02`.
	let differing = random_a.bytes().zip(random_b.bytes());
	if differing.filter(|(a, b)| a != b).count() < 4 {
		return None;
	}
	// `mktemp` of busybox and of coreutils.
	if a[..at].ends_with("tmp.") {
		return (matches!(random_a.len(), 6 | 10)
			&& [&random_a, &random_b]
				.iter()
				.all(|name| name.bytes().all(|byte| byte.is_ascii_alphanumeric())))
		.then_some(Certainty::Likely);
	}
	// Python's `tempfile` and GCC.
	if [("tmp", 11), ("cc", 8)].iter().any(|(prefix, length)| {
		random_a.starts_with(prefix) && random_b.starts_with(prefix) && random_a.len() == *length
	}) {
		return Some(Certainty::Likely);
	}
	let mixed = |text: &str| {
		let has = |test: fn(&u8) -> bool| usize::from(text.bytes().any(|byte| test(&byte)));
		has(u8::is_ascii_digit) + has(u8::is_ascii_lowercase) + has(u8::is_ascii_uppercase) >= 2
	};
	(random_a.len() >= 6 && mixed(&random_a) && mixed(&random_b)).then_some(Certainty::Likely)
}

/// An excerpt of the text `line` that shows `range`.
fn around(line: &[u8], range: &Range<usize>) -> String {
	if line.len() <= EXCERPT {
		return excerpt(line);
	}
	let mut start = range.start.min(line.len()).saturating_sub(20);
	if range.end <= EXCERPT {
		start = 0;
	}
	while start < line.len() && line[start] & 0xc0 == 0x80 {
		start += 1;
	}
	let shown = excerpt(&line[start..]);
	if start == 0 {
		shown
	} else {
		format!("...{shown}")
	}
}

/// Why a part of a text differs.
struct Explained {
	cause: Cause,
	certainty: Certainty,
	why: String,
	/// The part, in each text.
	parts: [Range<usize>; 2],
}

/// What was found out about two different texts.
struct Explanation {
	causes: Vec<Explained>,
	/// The first part that differs for no known reason.
	left: Option<[String; 2]>,
}

/// A member of an archive.
struct Member {
	name: String,
	/// Named metadata, such as the owner.
	fields: Vec<(&'static str, String)>,
	/// The rest of the metadata, as it is stored.
	raw: Vec<(&'static str, Vec<u8>)>,
	time: Option<i64>,
	data: Vec<u8>,
	/// The contents as they are stored, if that is in another form.
	stored: Vec<u8>,
}

struct Archive {
	members: Vec<Member>,
	/// What is in no member.
	outside: Vec<(&'static str, Vec<u8>)>,
}

/// A part of an ELF file that has contents.
struct Section {
	name: String,
	range: Range<usize>,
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
			} else if metadata.file_type().is_fifo() {
				"FIFO"
			} else if metadata.file_type().is_socket() {
				"socket"
			} else if !metadata.is_file() {
				"device"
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
						format!("only the {which} has it"),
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
		// Opening a FIFO waits for a writer, and a device does whatever it does.
		if !a.is_file() {
			if a.rdev() != b.rdev() {
				let number = |of: &fs::Metadata| {
					format!("{}:{}", libc::major(of.rdev()), libc::minor(of.rdev()))
				};
				self.unexplained(shown, "the device differs", &number(&a), &number(&b));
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
			return match (ar_archive(a), ar_archive(b)) {
				(Some(a), Some(b)) => self.members(path, "ar", a, b, depth),
				_ => false,
			};
		}
		if both(b"PK\x03\x04") {
			return match (zip_archive(a), zip_archive(b)) {
				(Some(a), Some(b)) => self.members(path, "zip", a, b, depth),
				_ => false,
			};
		}
		let tar = |data: &[u8]| data.get(257..262) == Some(b"ustar");
		if tar(a) && tar(b) {
			return match (tar_archive(a), tar_archive(b)) {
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
		let (Some(body_a), Some(body_b)) = (gzip_body(a), gzip_body(b)) else {
			return false;
		};
		let before = self.findings.len();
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
		// The time is dealt with; compare the rest of the header, and the data
		// without it.
		let header = |data: &[u8], body: usize| [&data[..4], &data[8..body]].concat();
		let (header_a, header_b) = (header(a, body_a), header(b, body_b));
		if header_a != header_b {
			let shown = shown(&header_a, &header_b);
			self.add(
				path,
				Cause::ArchiveMetadata,
				Certainty::Certain,
				"the gzip header stores another file name, compression level or system",
				&shown[0],
				&shown[1],
			);
		}
		let plain =
			|data: &[u8], body: usize| [b"\x1f\x8b\x08\0\0\0\0\0\0\0", &data[body..]].concat();
		let (a, b) = (plain(a, body_a), plain(b, body_b));
		if a == b || self.compressed(path, "gzip", &a, &b, depth) {
			return true;
		}
		// Damaged: it is compared as data.
		self.findings.truncate(before);
		false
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
				format!("the {method} contents are the same, but were compressed differently"),
				format!("{} bytes from there: {}", a.len() - start, hex(&a[start..])),
				format!("{} bytes from there: {}", b.len() - start, hex(&b[start..])),
			);
			return true;
		}
		// The part of the header that holds the settings.
		let settings = match method {
			"xz" => 12,
			"bzip2" => 4,
			_ => 0,
		};
		let (settings_a, settings_b) = (&a[..settings.min(a.len())], &b[..settings.min(b.len())]);
		if settings_a != settings_b {
			self.add(
				path,
				Cause::ArchiveMetadata,
				Certainty::Certain,
				format!("the {method} header has other settings"),
				hex(settings_a),
				hex(settings_b),
			);
		}
		self.contents(&format!("{path}!{method}"), &plain_a, &plain_b, depth + 1);
		true
	}

	fn members(
		&mut self,
		path: &str,
		format: &str,
		first: Archive,
		second: Archive,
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
		let ((order_a, a), (order_b, b)) = (index(first.members), index(second.members));
		for (ours, theirs, which) in [(&a, &b, "first"), (&b, &a, "second")] {
			for name in ours.keys().filter(|name| !theirs.contains_key(*name)) {
				let present = |here| if here { "present" } else { "absent" };
				self.unexplained(
					&format!("{path}!{name}"),
					format!("only the {which} archive has it"),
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
					"the members that both {format} archives have are in another order from member {}",
					position + 1
				),
				order_a[position].clone(),
				order_b[position].clone(),
			);
		}
		// One finding for a kind of metadata that differs in many members.
		let mut fields: BTreeMap<&str, Vec<(&str, String, String)>> = BTreeMap::new();
		let mut times = Vec::new();
		let mut stored = Vec::new();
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
					fields
						.entry(field)
						.or_default()
						.push((name, first.clone(), second.clone()));
				}
			}
			for ((field, first), (_, second)) in a.raw.iter().zip(&b.raw) {
				if first != second {
					let [first, second] = shown(first, second);
					fields.entry(field).or_default().push((name, first, second));
				}
			}
			if a.data == b.data && a.stored != b.stored {
				stored.push((name, a.stored.len(), b.stored.len()));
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
					"the {format} archive stores other modification times: {}",
					many(times.len(), name)
				),
				utc(*first),
				utc(*second),
			);
		}
		for (field, members) in fields {
			let (name, first, second) = &members[0];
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
		if let Some((name, first, second)) = stored.first() {
			self.add(
				path,
				Cause::ArchiveMetadata,
				Certainty::Certain,
				format!(
					"the contents are the same, but the {format} archive stores them differently: {}",
					many(stored.len(), name)
				),
				format!("{first} bytes"),
				format!("{second} bytes"),
			);
		}
		for ((what, first), (_, second)) in first.outside.iter().zip(&second.outside) {
			if first != second {
				let shown = shown(first, second);
				self.unexplained(
					path,
					format!("{what} of the {format} archive differs"),
					&shown[0],
					&shown[1],
				);
			}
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
		let before = self.findings.len();
		// A name may be there more than once, so that a section is known by its
		// name and how many of that name come before it.
		let numbered = |sections: &[Section]| -> Vec<(String, usize)> {
			let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
			sections
				.iter()
				.map(|section| {
					let count = seen.entry(&section.name).or_default();
					*count += 1;
					(section.name.clone(), *count)
				})
				.collect()
		};
		let (names_a, names_b) = (numbered(&sections_a), numbered(&sections_b));
		if names_a != names_b {
			let only = |ours: &[(String, usize)], theirs: &[(String, usize)]| {
				let only: Vec<&str> = ours
					.iter()
					.filter(|name| !theirs.contains(name))
					.map(|(name, _)| name.as_str())
					.collect();
				if only.is_empty() {
					format!("{} sections", ours.len())
				} else {
					only.join(", ")
				}
			};
			let mut sorted = [names_a.clone(), names_b.clone()];
			sorted.iter_mut().for_each(|names| names.sort());
			self.unexplained(
				path,
				if sorted[0] == sorted[1] {
					"the same ELF sections are in another order"
				} else {
					"the ELF sections are not the same"
				},
				&only(&names_a, &names_b),
				&only(&names_b, &names_a),
			);
		}
		let mut derived = Vec::new();
		for (section, key) in sections_a.iter().zip(&names_a) {
			let Some(position) = names_b.iter().position(|name| name == key) else {
				continue;
			};
			let (data, other) = (
				&a[section.range.clone()],
				&b[sections_b[position].range.clone()],
			);
			if data == other {
				continue;
			}
			let name = &section.name;
			let shown = if key.1 == 1 {
				format!("{path}!{name}")
			} else {
				format!("{path}!{name} (copy {})", key.1)
			};
			// What is before the ID and before the checksum has to be the same.
			let value = match name.as_str() {
				".note.gnu.build-id" => 16,
				".gnu_debuglink" => data.len().saturating_sub(4),
				_ => usize::MAX,
			};
			if value < data.len() && data.len() == other.len() && data[..value] == other[..value] {
				derived.push((
					shown,
					&data[value..],
					&other[value..],
					name == ".gnu_debuglink",
				));
			} else {
				self.contents(&shown, data, other, depth + 1);
			}
		}
		// The headers, the tables of them and what is between the sections.
		let layout = |sections: &[Section]| -> Vec<Range<usize>> {
			sections
				.iter()
				.map(|section| section.range.clone())
				.collect()
		};
		let without = |data: &[u8], ranges: &[Range<usize>]| {
			let mut data = data.to_vec();
			for range in ranges {
				data[range.clone()].fill(0);
			}
			data
		};
		let (layout_a, layout_b) = (layout(&sections_a), layout(&sections_b));
		if names_a == names_b && layout_a == layout_b {
			let (rest_a, rest_b) = (without(a, &layout_a), without(b, &layout_b));
			if rest_a != rest_b {
				self.binary(&format!("{path}!headers"), &rest_a, &rest_b);
			}
		} else {
			// The kind of file and the machine, which do not depend on it.
			const FIXED: usize = 24;
			if a[..FIXED] != b[..FIXED] {
				self.unexplained(
					&format!("{path}!headers"),
					"the ELF header has another kind of file, system or machine",
					&hex(&a[8..FIXED]),
					&hex(&b[8..FIXED]),
				);
			}
			let place = |section: Option<&Section>| {
				section.map_or("none".into(), |section| {
					format!(
						"{}: {} bytes at {:#x}",
						section.name,
						section.range.len(),
						section.range.start
					)
				})
			};
			let position = layout_a
				.iter()
				.zip(&layout_b)
				.position(|(a, b)| a != b)
				.unwrap_or(layout_a.len().min(layout_b.len()));
			self.add(
				&format!("{path}!headers"),
				Cause::Derived,
				Certainty::Likely,
				"the sections have other places or sizes, which the headers store; whether anything else in the headers or between the sections differs was not looked into",
				place(sections_a.get(position)),
				place(sections_b.get(position)),
			);
		}
		let alone = self.findings.len() == before;
		for (shown, a, b, link) in derived {
			let (certainty, what) = if link {
				(
					Certainty::Certain,
					"the checksum of the separate debug file, which therefore differs",
				)
			} else if alone {
				(
					Certainty::Likely,
					"the build ID, and nothing it is computed from differs here; it may be random, or come from parts that are no longer in the file, such as debug information",
				)
			} else {
				(
					Certainty::Likely,
					"the build ID, which the linker computes from the rest of the file unless it was told to use another",
				)
			};
			self.add(&shown, Cause::Derived, certainty, what, hex(a), hex(b));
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

	/// Report two different strings, explained as far as they can be.
	fn strings(&mut self, path: &str, place: &str, a: &[u8], b: &[u8]) {
		let explanation = self.explain(a, b);
		if explanation.causes.is_empty() {
			let (start, end_a, end_b) = differing(a, b);
			self.unexplained(
				path,
				format!("{place} differs from column {}", start + 1),
				&around(a, &(start..end_a)),
				&around(b, &(start..end_b)),
			);
		} else {
			self.explained(path, place, a, b, explanation);
		}
	}

	/// Report the causes found for two strings, and that they do not explain
	/// everything if so.
	fn explained(&mut self, path: &str, place: &str, a: &[u8], b: &[u8], explanation: Explanation) {
		let mut seen = BTreeSet::new();
		for explained in explanation.causes {
			// Two dates in a line have one cause.
			if seen.insert((explained.cause, explained.why.clone())) {
				self.add(
					path,
					explained.cause,
					explained.certainty,
					format!("{place}: {}", explained.why),
					around(a, &explained.parts[0]),
					around(b, &explained.parts[1]),
				);
			}
		}
		if let Some([a, b]) = explanation.left {
			self.unexplained(
				path,
				format!("{place}: another part of it differs too"),
				&a,
				&b,
			);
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
				(Some(_), Some(_)) => (Certainty::Certain, "each fits the time of its own build"),
				(None, Some(_)) => (
					Certainty::Likely,
					"the second fits the time of its build; when the first was built is unknown",
				),
				(Some(_), None) => (
					Certainty::Likely,
					"the first fits the time of its build; when the second was built is unknown",
				),
				(None, None) => (
					Certainty::Likely,
					"both can be times; when the builds ran is unknown",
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

	/// Why two pieces of text differ, as far as there is evidence.
	fn explain(&self, a: &[u8], b: &[u8]) -> Explanation {
		/// Stands for a part that was dealt with, in one byte.
		const DONE: &str = "\u{1}";
		let mut explanation = Explanation {
			causes: Vec::new(),
			left: None,
		};
		let (Ok(whole_a), Ok(whole_b)) = (std::str::from_utf8(a), std::str::from_utf8(b)) else {
			return explanation;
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
		let between = |text: &str| -> String {
			text.chars()
				.filter(|c| c.is_whitespace() || ",;|{}[]()".contains(*c))
				.collect()
		};
		let words_a = words(whole_a);
		if words_a.len() > 1 && words_a == words(whole_b) && between(whole_a) == between(whole_b) {
			let (start, end_a, end_b) = differing(a, b);
			explanation.causes.push(Explained {
				cause: Cause::Ordering,
				certainty: Certainty::Certain,
				why: format!("the same {} parts are in another order", words_a.len()),
				parts: [start..end_a, start..end_b],
			});
			return explanation;
		}
		// Take the first difference, set aside the part it is explained by, and
		// go on with what is left.
		let (mut rest_a, mut rest_b) = (whole_a.to_owned(), whole_b.to_owned());
		// How far a place in the whole text is after the one in the rest.
		let (mut shift_a, mut shift_b) = (0_isize, 0_isize);
		for _ in 0..PER_FILE {
			if rest_a == rest_b {
				return explanation;
			}
			let (mut start, _, _) = differing(rest_a.as_bytes(), rest_b.as_bytes());
			while !rest_a.is_char_boundary(start) {
				start -= 1;
			}
			let [part_a, part_b] = match self.cause_at(&rest_a, &rest_b, start) {
				Some(mut explained) => {
					let parts = explained.parts.clone();
					let whole = |part: &Range<usize>, shift: isize| {
						part.start.saturating_add_signed(shift)
							..part.end.saturating_add_signed(shift)
					};
					explained.parts = [whole(&parts[0], shift_a), whole(&parts[1], shift_b)];
					explanation.causes.push(explained);
					parts
				}
				None => {
					let part = |rest: &str| {
						let mut part = token(rest.as_bytes(), start, |byte| {
							byte > b' ' && byte != 127 && !b"\"'`,;()[]{}<>|=".contains(&byte)
						});
						if part.end == start {
							// Take at least one character.
							part.end += rest[start..].chars().next().map_or(0, char::len_utf8);
						}
						part
					};
					let parts = [part(&rest_a), part(&rest_b)];
					explanation.left.get_or_insert_with(|| {
						let shown = excerpts(
							&rest_a.as_bytes()[parts[0].clone()],
							&rest_b.as_bytes()[parts[1].clone()],
						);
						shown.map(|part| part.replace("\\u{1}", ""))
					});
					parts
				}
			};
			shift_a += part_a.len() as isize - 1;
			shift_b += part_b.len() as isize - 1;
			rest_a.replace_range(part_a, DONE);
			rest_b.replace_range(part_b, DONE);
		}
		if rest_a != rest_b && explanation.left.is_none() {
			let (start, end_a, end_b) = differing(rest_a.as_bytes(), rest_b.as_bytes());
			explanation.left = Some(excerpts(
				&rest_a.as_bytes()[start..end_a],
				&rest_b.as_bytes()[start..end_b],
			));
		}
		explanation
	}

	/// The first directory of builds or temporary files in `path`.
	fn build_directory(&self, path: &str) -> Option<Range<usize>> {
		["/tmp", "/var/tmp"]
			.into_iter()
			.chain(self.builds.build_dirs.iter().map(String::as_str))
			.filter_map(|directory| {
				let directory = format!("{}/", directory.trim_end_matches('/'));
				let at = path.find(&directory)?;
				(at == 0 || !path.as_bytes()[at - 1].is_ascii_alphanumeric())
					.then_some(at..at + directory.len())
			})
			.min_by_key(|range| (range.start, usize::MAX - range.end))
	}

	/// Why two texts differ at `start`, the first place where they do, if there
	/// is evidence.
	fn cause_at(&self, a: &str, b: &str, start: usize) -> Option<Explained> {
		let tokens = |test: fn(u8) -> bool| {
			let (range_a, range_b) = (
				token(a.as_bytes(), start, test),
				token(b.as_bytes(), start, test),
			);
			(
				a.get(range_a.clone()).unwrap_or_default(),
				b.get(range_b.clone()).unwrap_or_default(),
				[range_a, range_b],
			)
		};

		// A whole number that is a time, in seconds or a finer unit.
		let (number_a, number_b, parts) = tokens(|byte| byte.is_ascii_digit() || byte == b'.');
		let time = |text: &str| -> Option<i64> {
			let text = text.trim_matches('.');
			let (whole, fraction) = text.split_once('.').unwrap_or((text, "0"));
			number(fraction)?;
			let unit = match whole.len() {
				10 => 1,
				13 => 1000,
				16 => 1_000_000,
				19 => 1_000_000_000,
				_ => return None,
			};
			Some(number(whole)? / unit).filter(|time| (315_532_800..7_258_118_400).contains(time))
		};
		if let (Some(time_a), Some(time_b)) = (time(number_a), time(number_b))
			&& let Some((certainty, why)) = self.times(time_a, time_b, 0)
		{
			return Some(Explained {
				cause: Cause::Timestamp,
				certainty,
				why: format!("seconds since 1970: {why}"),
				parts,
			});
		}

		// Paths, before their digits are taken for dates. Only the name the
		// build got for its directory is explained, not one of a file below it.
		let (path_a, path_b, parts) = tokens(|byte| {
			byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-' | b'+')
		});
		if let (Some(below_a), Some(below_b)) =
			(self.build_directory(path_a), self.build_directory(path_b))
			&& below_a.start == below_b.start
			&& start >= parts[0].start + below_a.start
		{
			let name = |path: &str, from: usize| -> Range<usize> {
				from..path[from..].find('/').map_or(path.len(), |end| from + end)
			};
			let (name_a, name_b) = (name(path_a, below_a.end), name(path_b, below_b.end));
			let same = path_a[below_a.clone()] == path_b[below_b.clone()];
			let named = temporary_names(&path_a[name_a.clone()], &path_b[name_b.clone()]);
			let place = |part: &Range<usize>, ends: usize| part.start..part.start + ends;
			if same
				&& start <= parts[0].start + name_a.end
				&& let Some(certainty) = named
			{
				return Some(Explained {
					cause: Cause::BuildPath,
					certainty,
					why: "a temporary name in a directory for builds or temporary files".into(),
					parts: [place(&parts[0], name_a.end), place(&parts[1], name_b.end)],
				});
			}
			if !same {
				let made_for =
					[&path_a[name_a.clone()], &path_b[name_b.clone()]].map(names_a_build);
				let another = matches!(made_for, [Some(Some(a)), Some(Some(b))] if a != b);
				let end = |path: &str, below: Range<usize>, name: Range<usize>| {
					if named.is_some() {
						name.end
					} else if names_a_build(&path[name.clone()]).is_some() && !another {
						// With the slash after it, if there is one.
						(name.end + 1).min(path.len())
					} else {
						below.end
					}
				};
				let (end_a, end_b) = (end(path_a, below_a, name_a), end(path_b, below_b, name_b));
				return Some(Explained {
					cause: Cause::BuildPath,
					certainty: Certainty::Certain,
					why: "a path in another directory for builds or temporary files".into(),
					parts: [place(&parts[0], end_a), place(&parts[1], end_b)],
				});
			}
		}

		let moment = |text: &str| {
			moments(text)
				.into_iter()
				.find(|(_, range)| range.start <= start && start <= range.end)
		};
		if let (Some((moment_a, range_a)), Some((moment_b, range_b))) = (moment(a), moment(b)) {
			let parts = [range_a, range_b];
			match (moment_a, moment_b) {
				(Moment::At(a, length), Moment::At(b, _)) => {
					if let Some((certainty, why)) = self.times(a, b, length) {
						return Some(Explained {
							cause: Cause::EmbeddedDate,
							certainty,
							why: format!("a date: {why}"),
							parts,
						});
					}
				}
				(Moment::OfDay(a), Moment::OfDay(b)) => {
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
							why: if first.is_some() && second.is_some() {
								"a time of day that fits the builds"
							} else {
								"a time of day; when the builds ran is not known for both"
							}
							.into(),
							parts,
						});
					}
				}
				_ => {}
			}
		}

		let (id_a, id_b, parts) = tokens(|byte| byte.is_ascii_hexdigit() || byte == b'-');
		if let (Some(random_a), Some(random_b)) = (uuid(id_a), uuid(id_b)) {
			// One that is written in the sources is also of some version.
			let why = if random_a && random_b {
				"a UUID of the random version (4)"
			} else {
				"a UUID that is not of the random version"
			};
			return Some(Explained {
				cause: Cause::Randomness,
				certainty: Certainty::Likely,
				why: why.into(),
				parts,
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
		// The end of the last string that was compared as a whole.
		let mut compared = 0;
		for (start, end_a, end_b) in regions.iter().take(PER_FILE).copied() {
			if end_a <= compared {
				continue;
			}
			let printable = |byte: u8| (32..127).contains(&byte);
			let (range_a, range_b) = (
				widen(a, start, end_a, printable),
				widen(b, start, end_b, printable),
			);
			let (string_a, string_b) = (&a[range_a.clone()], &b[range_b.clone()]);
			let place = format!("offset {start:#x}");
			if string_a.len().min(string_b.len()) >= 4
				&& string_a.iter().chain(string_b).all(|byte| printable(*byte))
			{
				let explanation = self.explain(string_a, string_b);
				if !explanation.causes.is_empty() {
					self.explained(path, &place, string_a, string_b, explanation);
					if a.len() == b.len() && range_a == range_b {
						compared = range_a.end;
					}
					continue;
				}
			}
			// A 32-bit number near the difference that is the build's time.
			// Without the builds' times anything could be one.
			let stamp = (start.saturating_sub(3)..=start)
				.filter(|at| {
					self.builds.periods.iter().all(Option::is_some)
						&& end_a == end_b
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
				// What differs right after it is another thing.
				if end_a > at + 4 {
					self.unexplained(
						path,
						format!("the bytes after that time differ too, up to offset {end_a:#x}"),
						&hex(&a[at + 4..end_a]),
						&hex(&b[at + 4..end_b]),
					);
				}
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

/// Where the compressed data of a gzip file begins.
fn gzip_body(data: &[u8]) -> Option<usize> {
	let flags = *data.get(3)?;
	let mut at = 10;
	if flags & 4 != 0 {
		at += 2 + usize::from(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?));
	}
	for flag in [8, 16] {
		if flags & flag != 0 {
			at += data.get(at..)?.iter().position(|byte| *byte == 0)? + 1;
		}
	}
	if flags & 2 != 0 {
		at += 2;
	}
	(at <= data.len()).then_some(at)
}

/// Excerpts of two pieces of data from where they differ.
fn shown(a: &[u8], b: &[u8]) -> [String; 2] {
	let (start, _, _) = differing(a, b);
	let mut shown = excerpts(&a[start..], &b[start..]);
	for (shown, data) in shown.iter_mut().zip([a, b]) {
		if start == data.len() {
			*shown = "nothing".into();
		}
	}
	shown
}

/// `header` without the bytes in `ranges`, which are compared by their meaning.
fn blank(header: &[u8], ranges: &[Range<usize>]) -> Vec<u8> {
	let mut header = header.to_vec();
	for range in ranges {
		header[range.clone()].fill(0);
	}
	header
}

fn tar_archive(data: &[u8]) -> Option<Archive> {
	const BLOCK: usize = 512;
	let mut members = Vec::new();
	let mut end = 0;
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
		// Headers before the one of the member hold long names and exact times.
		let at = usize::try_from(entry.raw_header_position()).ok()?;
		let extended = data.get(end..at).unwrap_or_default().to_vec();
		let start = usize::try_from(entry.raw_file_position()).ok()?;
		let stop = start.checked_add(usize::try_from(header.entry_size().ok()?).ok()?)?;
		end = stop.next_multiple_of(BLOCK);
		let mut padding = data.get(stop..end).unwrap_or_default().to_vec();
		if padding.iter().all(|byte| *byte == 0) {
			padding.clear();
		}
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
			raw: vec![
				("extended header (such as exact times)", extended),
				(
					"rest of the header",
					// The mode, owner, size, time, checksum, type, link and names.
					blank(header.as_bytes(), &[100..257, 265..329]),
				),
				("padding", padding),
			],
			data: contents,
			stored: Vec::new(),
		});
	}
	Some(Archive {
		members,
		outside: vec![("the end", data.get(end..).unwrap_or_default().to_vec())],
	})
}

fn ar_archive(data: &[u8]) -> Option<Archive> {
	let mut members = Vec::new();
	let mut names: &[u8] = b"";
	let mut at = 8;
	while at + 60 <= data.len() {
		let header = &data[at..at + 60];
		let field = |range: Range<usize>| String::from_utf8_lossy(&header[range]).trim().to_owned();
		let size: usize = field(48..58).parse().ok()?;
		let start = at + 60;
		let contents = data.get(start..start.checked_add(size)?)?;
		at = start + size + size % 2;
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
		let time = field(16..28);
		members.push(Member {
			name,
			time: time.parse().ok(),
			fields: vec![
				("owner", field(28..34)),
				("group", field(34..40)),
				("mode", field(40..48)),
				(
					"time field",
					if time.parse::<i64>().is_ok() {
						String::new()
					} else {
						time
					},
				),
			],
			raw: vec![
				("end of the header", header[58..].to_vec()),
				(
					"padding",
					data.get(start + size..at).unwrap_or_default().to_vec(),
				),
			],
			data: contents.to_vec(),
			stored: Vec::new(),
		});
	}
	Some(Archive {
		members,
		outside: vec![("the end", data.get(at..).unwrap_or_default().to_vec())],
	})
}

fn zip_archive(data: &[u8]) -> Option<Archive> {
	let short = |at: usize| Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?));
	let long = |at: usize| Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?));
	// The end record is followed by a comment of at most 64 KiB.
	let end = (data.len().saturating_sub(22 + 65535)..=data.len().checked_sub(22)?)
		.rev()
		.find(|at| data[*at..].starts_with(b"PK\x05\x06"))?;
	let directory = long(end + 16)? as usize;
	let count = short(end + 10)?;
	let mut at = directory;
	// Where each member begins, to know where the one before it ends.
	let mut begins = BTreeSet::from([directory]);
	for _ in 0..count {
		if long(at)? != 0x0201_4b50 {
			return None;
		}
		begins.insert(long(at + 42)? as usize);
		at += 46
			+ [28, 30, 32]
				.into_iter()
				.map(|length| Some(usize::from(short(at + length)?)))
				.sum::<Option<usize>>()?;
	}
	let mut members = Vec::new();
	at = directory;
	for _ in 0..count {
		let (method, time, date) = (short(at + 10)?, short(at + 12)?, short(at + 14)?);
		let size = long(at + 20)? as usize;
		let lengths = [short(at + 28)?, short(at + 30)?, short(at + 32)?].map(usize::from);
		let local = long(at + 42)? as usize;
		let next = at + 46 + lengths.iter().sum::<usize>();
		let name = data.get(at + 46..at + 46 + lengths[0])?;
		let extra = data.get(at + 46 + lengths[0]..next)?;
		let start = local + 30 + usize::from(short(local + 26)?) + usize::from(short(local + 28)?);
		let stored = data.get(start..start.checked_add(size)?)?;
		let contents = match method {
			0 => stored.to_vec(),
			8 => {
				let mut contents = Vec::new();
				flate2::read::DeflateDecoder::new(stored)
					.take(LIMIT + 1)
					.read_to_end(&mut contents)
					.ok()?;
				if contents.len() as u64 > LIMIT {
					return None;
				}
				contents
			}
			_ => return None,
		};
		let after = begins
			.range(start + size..)
			.next()
			.copied()
			.unwrap_or(start + size);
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
			],
			raw: vec![
				(
					"extra field or comment (such as exact times or owners)",
					extra.to_vec(),
				),
				(
					"extra field before the contents (such as exact times or owners)",
					data.get(local + 30..start)?.to_vec(),
				),
				(
					"rest of the header",
					// Without the time, the checksum, the sizes, the mode, the
					// place, and what else has its own field.
					[
						blank(data.get(at..at + 46)?, &[4..6, 10..28, 30..34, 40..46]),
						blank(data.get(local..local + 30)?, &[8..26, 28..30]),
					]
					.concat(),
				),
			],
			data: contents,
			stored: data.get(start..after)?.to_vec(),
		});
		at = next;
	}
	let first = begins.first().copied().unwrap_or(0);
	Some(Archive {
		members,
		outside: vec![
			(
				"what is before the first member",
				data.get(..first)?.to_vec(),
			),
			(
				"what is between the directory and the end record",
				data.get(at..end).unwrap_or_default().to_vec(),
			),
			("the comment", data.get(end + 20..)?.to_vec()),
		],
	})
}

/// The sections of an ELF file that have contents, in the order of their
/// table.
fn elf_sections(data: &[u8]) -> Option<Vec<Section>> {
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
		let range = offset..offset.checked_add(size)?;
		data.get(range.clone())?;
		sections.push(Section {
			name: String::from_utf8_lossy(&name[..end]).into_owned(),
			range,
		});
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
		let moment = |text: &str| moments(text).first().map(|(moment, _)| *moment);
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
			one("in /build/tmp.aB3dE5 now", "in /build/tmp.Zx9wV7 now"),
			[(BuildPath, Likely)]
		);
		assert_eq!(
			one("/tmp/nix-12-0/x.c", "/tmp/nix-build-a.drv-1/x.c"),
			[(BuildPath, Likely)]
		);
		assert_eq!(
			one("/tmp/nix-build-a.drv-0/x.c", "/tmp/nix-build-a.drv-1/x.c"),
			[(BuildPath, Certain)]
		);
		// The directory is another one, and so is the derivation.
		assert_eq!(
			one("/tmp/nix-build-a.drv-0/x", "/var/tmp/nix-build-b.drv-0/x"),
			[(BuildPath, Certain), (Unexplained, Certain)]
		);
		assert_eq!(
			one("/tmp/nix-build-a.drv-0/x", "/var/tmp/nix-build-a.drv-0/x"),
			[(BuildPath, Certain)]
		);
		// The directory is the same, and the file in it is another one.
		for (a, b) in [
			("in /build/src/a.o now", "in /build/src/b.o now"),
			("in /build/one now", "in /build/two now"),
			("in /tmp/nix-config-1 now", "in /tmp/nix-config-2 now"),
			// Names with a number are not random ones.
			("cat /build/tmp.part01 x", "cat /build/tmp.part02 x"),
			("in /build/tmp.version1/x", "in /build/tmp.version2/x"),
			("in /build/tmp.versionA1/x", "in /build/tmp.releaseB2/x"),
			("in /build/part01/x", "in /build/part02/x"),
			// Another derivation, whatever the number says.
			("/tmp/nix-build-a.drv-0/x", "/tmp/nix-build-b.drv-1/x"),
			("/tmp/nix-build-a-1.drv-0/x", "/tmp/nix-build-a-2.drv-0/x"),
		] {
			assert_eq!(one(a, b), [(Unexplained, Certain)], "{a}");
		}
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
			[(Randomness, Likely)]
		);
		assert_eq!(one("n 7", "n 9"), [(Unexplained, Certain)]);
		// The same words between other separators are in the same order.
		assert_eq!(one("a b", "a,b"), [(Unexplained, Certain)]);
	}

	#[test]
	fn what_a_cause_leaves_over_is_reported() {
		use Cause::*;
		let details = |a: &str, b: &str| -> Vec<(Cause, String, String)> {
			let builds = builds();
			let mut comparison = Comparison {
				builds: &builds,
				findings: Vec::new(),
			};
			comparison.contents("file", a.as_bytes(), b.as_bytes(), 0);
			comparison
				.findings
				.into_iter()
				.map(|finding| (finding.cause, finding.first, finding.second))
				.collect()
		};
		let causes = |a: &str, b: &str| -> Vec<Cause> {
			details(a, b).into_iter().map(|found| found.0).collect()
		};
		let (first, second) = (utc(FIRST), utc(SECOND));
		assert_eq!(
			causes(
				&format!("{first} build 81723"),
				&format!("{second} build 5521")
			),
			[EmbeddedDate, Unexplained]
		);
		// The status after a date is not a part of it.
		assert_eq!(
			causes(&format!("{first} OK"), &format!("{second} FAILED")),
			[EmbeddedDate, Unexplained]
		);
		// The weekday, the zone and the fraction are.
		assert_eq!(
			causes(
				"Mon Sep 21 14:13:20.123 CEST 2026",
				"Mon Dec 21 16:21:30.4 UTC 2026"
			),
			[EmbeddedDate]
		);
		assert_eq!(
			causes(
				&format!("{FIRST} /build/tmp.aB3dE5/x-1f"),
				&format!("{SECOND} /build/tmp.Zx9wV7/x-2e")
			),
			[Timestamp, BuildPath, Unexplained]
		);
		let left = details("/build/tmp.aB3dE5/one end", "/build/tmp.Zx9wV7/other end");
		assert_eq!(left.len(), 2, "{left:?}");
		assert_eq!((left[1].1.as_str(), left[1].2.as_str()), ("/one", "/other"));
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
		// The header and the contents of one compressed file.
		let gzip = |level: u8, body: &str| {
			use std::io::Write;
			let mut writer =
				flate2::GzBuilder::new().write(Vec::new(), flate2::Compression::new(level.into()));
			writer.write_all(body.as_bytes()).unwrap();
			writer.finish().unwrap()
		};
		assert_eq!(
			causes("a.gz", &gzip(1, "n 7"), &gzip(9, "n 9")),
			[
				(Cause::ArchiveMetadata, Certainty::Certain),
				(Cause::Unexplained, Certainty::Certain)
			]
		);
		// A part of a tar header that no name is given to, beside a time.
		let tar = |time: u64, device: u32| {
			let mut header = tar::Header::new_ustar();
			header.set_path("file").unwrap();
			header.set_size(4);
			header.set_mode(0o644);
			header.set_mtime(time);
			header.set_device_major(device).unwrap();
			header.set_cksum();
			let mut archive = tar::Builder::new(Vec::new());
			archive.append(&header, &b"same"[..]).unwrap();
			archive.into_inner().unwrap()
		};
		assert_eq!(
			causes("a.tar", &tar(FIRST as u64, 0), &tar(SECOND as u64, 1)),
			[
				(Cause::Timestamp, Certainty::Certain),
				(Cause::ArchiveMetadata, Certainty::Certain)
			]
		);
		// A damaged archive is data, not an error.
		assert_eq!(
			causes("a.zip", b"PK\x03\x04\0abcdef", b"PK\x03\x04\0abcxyz"),
			[(Cause::Unexplained, Certainty::Certain)]
		);
	}
}
