//! This module implements the serialisation of derivations into the
//! [ATerm][] format used by C++ Nix.
//!
//! [ATerm]: http://program-transformation.org/Tools/ATermFormat.html

use crate::aterm::write_escaped;
use crate::derivation::{DerivationBuilder, OutputName, Outputs, OutputsBuilder};
use crate::nixbase32;
use crate::nixhash::{Sha256, Sha256Digester};
use crate::store_path::{StorePath, StorePathRef, store_dir_with_slash};
use bstr::BString;
use data_encoding::HEXLOWER;

use std::{
	collections::{BTreeMap, BTreeSet},
	io,
	io::Error,
	io::Write,
};

pub const DERIVATION_PREFIX: &str = "Derive";
pub const PAREN_OPEN: char = '(';
pub const PAREN_CLOSE: char = ')';
pub const BRACKET_OPEN: char = '[';
pub const BRACKET_CLOSE: char = ']';
pub const COMMA: char = ',';
pub const QUOTE: char = '"';

/// Something that can be written as ATerm.
///
/// Note that we mostly use explicit `write_*` calls
/// instead since the serialization of the items depends on
/// the context a lot.
pub(super) trait AtermWriteable {
	fn aterm_write(&self, writer: &mut impl io::Write) -> std::io::Result<()>;
}
impl<F: AtermWriteable> AtermWriteable for &F {
	fn aterm_write(&self, writer: &mut impl io::Write) -> std::io::Result<()> {
		(**self).aterm_write(writer)
	}
}

impl<'a> AtermWriteable for StorePathRef<'a> {
	fn aterm_write(&self, writer: &mut impl Write) -> std::io::Result<()> {
		write_char(writer, QUOTE)?;
		writer.write_all(store_dir_with_slash().as_bytes())?;
		writer.write_all(nixbase32::encode(self.digest()).as_bytes())?;
		write_char(writer, '-')?;
		writer.write_all(self.name().as_bytes())?;
		write_char(writer, QUOTE)
	}
}

impl AtermWriteable for StorePath {
	fn aterm_write(&self, writer: &mut impl Write) -> std::io::Result<()> {
		self.as_ref().aterm_write(writer)
	}
}

impl AtermWriteable for String {
	fn aterm_write(&self, writer: &mut impl Write) -> std::io::Result<()> {
		write_field(writer, self, true)
	}
}

impl AtermWriteable for BString {
	fn aterm_write(&self, writer: &mut impl io::Write) -> std::io::Result<()> {
		write_field(writer, self, true)
	}
}

impl AtermWriteable for &str {
	fn aterm_write(&self, writer: &mut impl Write) -> std::io::Result<()> {
		write_field(writer, self, true)
	}
}

impl AtermWriteable for [u8] {
	fn aterm_write(&self, writer: &mut impl Write) -> std::io::Result<()> {
		write_field(writer, HEXLOWER.encode(self), false)
	}
}

impl AtermWriteable for Sha256 {
	fn aterm_write(&self, writer: &mut impl Write) -> std::io::Result<()> {
		let mut digits = [0; 64];
		HEXLOWER.encode_mut(self.as_bytes(), &mut digits);
		write_field(writer, digits, false)
	}
}

impl AtermWriteable for OutputName {
	fn aterm_write(&self, writer: &mut impl io::Write) -> std::io::Result<()> {
		write_field(writer, self.as_bytes(), true)
	}
}

struct QuotedBytes<'a>(&'a [u8]);

impl AtermWriteable for QuotedBytes<'_> {
	fn aterm_write(&self, writer: &mut impl io::Write) -> std::io::Result<()> {
		write_field(writer, self.0, true)
	}
}

impl AtermWriteable for OutputsBuilder {
	fn aterm_write(&self, writer: &mut impl io::Write) -> std::io::Result<()> {
		write_char(writer, BRACKET_OPEN)?;
		match self {
			OutputsBuilder::Fixed(output_hash) => {
				write_char(writer, PAREN_OPEN)?;

				write_array_elements(
					writer,
					[
						QuotedBytes(b"out"),
						QuotedBytes(b""),
						QuotedBytes(output_hash.as_mode_and_algo_str().as_bytes()),
						QuotedBytes(
							data_encoding::HEXLOWER
								.encode(output_hash.hash.digest_as_bytes())
								.as_bytes(),
						),
					],
				)?;

				write_char(writer, PAREN_CLOSE)?;
			}
			OutputsBuilder::InputAddressed(output_names) => {
				for (ii, output_name) in output_names.iter().enumerate() {
					if ii > 0 {
						write_char(writer, COMMA)?;
					}

					write_char(writer, PAREN_OPEN)?;
					write_array_elements(
						writer,
						[
							QuotedBytes(output_name.as_bytes()),
							QuotedBytes(b""),
							QuotedBytes(b""),
							QuotedBytes(b""),
						],
					)?;
					write_char(writer, PAREN_CLOSE)?;
				}
			}
		}
		write_char(writer, BRACKET_CLOSE)?;

		Ok(())
	}
}

impl AtermWriteable for Outputs {
	fn aterm_write(&self, writer: &mut impl io::Write) -> std::io::Result<()> {
		write_char(writer, BRACKET_OPEN)?;
		if let Some((output_hash, store_path)) = self.as_fixed_output() {
			let path_str = store_path.to_absolute_path();
			let output_name = self.names().next().expect("fixed output has a name");

			write_char(writer, PAREN_OPEN)?;
			write_array_elements(
				writer,
				[
					QuotedBytes(output_name.as_bytes()),
					QuotedBytes(path_str.as_bytes()),
					QuotedBytes(output_hash.as_mode_and_algo_str().as_bytes()),
					QuotedBytes(
						data_encoding::HEXLOWER
							.encode(output_hash.hash.digest_as_bytes())
							.as_bytes(),
					),
				],
			)?;
			write_char(writer, PAREN_CLOSE)?;
		} else if self.is_deferred() {
			for (ii, output_name) in self.names().enumerate() {
				if ii > 0 {
					write_char(writer, COMMA)?;
				}

				write_char(writer, PAREN_OPEN)?;
				write_array_elements(
					writer,
					[
						QuotedBytes(output_name.as_bytes()),
						QuotedBytes(b""),
						QuotedBytes(b""),
						QuotedBytes(b""),
					],
				)?;
				write_char(writer, PAREN_CLOSE)?;
			}
		} else {
			for (ii, (output_name, store_path)) in self.iter().enumerate() {
				let path_str = store_path.to_absolute_path();
				if ii > 0 {
					write_char(writer, COMMA)?;
				}

				write_char(writer, PAREN_OPEN)?;
				write_array_elements(
					writer,
					[
						QuotedBytes(output_name.as_bytes()),
						QuotedBytes(path_str.as_bytes()),
						QuotedBytes(b""),
						QuotedBytes(b""),
					],
				)?;
				write_char(writer, PAREN_CLOSE)?;
			}
		}
		write_char(writer, BRACKET_CLOSE)?;

		Ok(())
	}
}

impl DerivationBuilder {
	/// Like `serialize`, but allows replacing the environment, outputs and input_derivations for hash calculations.
	///
	/// This is used to render the ATerm representation of a Derivation "modulo
	/// fixed-output derivations".
	///
	/// The passed environment, outputs and input_derivations MUST be sorted.
	pub(super) fn serialize_with_replacements<'a, E, EK, EV, O, I, ID>(
		&self,
		writer: &mut impl std::io::Write,
		environment: E,
		outputs: O,
		input_derivations_sorted: I,
	) -> Result<(), io::Error>
	where
		E: IntoIterator<Item = (EK, EV)>,
		EK: AsRef<[u8]>,
		EV: AsRef<[u8]>,
		O: AtermWriteable,
		I: Iterator<Item = (ID, &'a BTreeSet<OutputName>)>,
		ID: AtermWriteable,
	{
		writer.write_all(DERIVATION_PREFIX.as_bytes())?;
		write_char(writer, PAREN_OPEN)?;

		outputs.aterm_write(writer)?;
		write_char(writer, COMMA)?;

		write_input_derivations(writer, input_derivations_sorted)?;
		self.write_before_environment(writer)?;
		write_environment(writer, environment)?;
		write_char(writer, PAREN_CLOSE)
	}

	/// The part of the serialization between the input derivations and the
	/// environment.
	fn write_before_environment(&self, writer: &mut impl std::io::Write) -> Result<(), io::Error> {
		write_char(writer, COMMA)?;

		write_input_sources(writer, &self.input_sources)?;
		write_char(writer, COMMA)?;

		write_system(writer, &self.system)?;
		write_char(writer, COMMA)?;

		write_builder(writer, &self.command)?;
		write_char(writer, COMMA)?;

		write_arguments(writer, &self.arguments)?;
		write_char(writer, COMMA)
	}
}

/// The serialization of a derivation in the parts that its hashes share. An
/// input-addressed derivation is hashed three times: with blank outputs for
/// its output paths, then with those paths for its hash modulo and for its own
/// path. Only the outputs, their environment variables and the form of the
/// input derivations differ between them.
pub(super) struct SharedParts {
	/// The input derivations by their hashes.
	inputs: Vec<u8>,
	/// Everything after the input derivations, with blank outputs.
	tail: Vec<u8>,
	/// Where the value of each output's variable belongs in `tail`, in order.
	blanks: Vec<(usize, OutputName)>,
}

const INFALLIBLE: &str = "writing to memory succeeds";

impl SharedParts {
	/// Every output gets an environment variable, which hides one of the same
	/// name in `builder`.
	pub(super) fn new<'a>(
		builder: &DerivationBuilder,
		output_names: &BTreeSet<OutputName>,
		hashed_inputs: impl Iterator<Item = (&'a Sha256, &'a BTreeSet<OutputName>)>,
	) -> Self {
		let mut inputs = Vec::new();
		write_input_derivations(&mut inputs, hashed_inputs).expect(INFALLIBLE);

		let environment = shadow(
			(builder.environment.iter()).map(|(k, v)| (k.as_slice(), Variable::Given(v))),
			(output_names.iter()).map(|name| (name.as_bytes(), Variable::Output(name))),
		);
		let mut tail = Vec::with_capacity(1024);
		let mut blanks = Vec::with_capacity(output_names.len());
		(|| {
			builder.write_before_environment(&mut tail)?;
			write_char(&mut tail, BRACKET_OPEN)?;
			for (index, (key, value)) in environment.enumerate() {
				if index > 0 {
					write_char(&mut tail, COMMA)?;
				}
				write_char(&mut tail, PAREN_OPEN)?;
				write_field(&mut tail, key, false)?;
				write_char(&mut tail, COMMA)?;
				match value {
					Variable::Given(value) => write_field(&mut tail, value, true)?,
					Variable::Output(name) => {
						write_char(&mut tail, QUOTE)?;
						blanks.push((tail.len(), name.clone()));
						write_char(&mut tail, QUOTE)?;
					}
				}
				write_char(&mut tail, PAREN_CLOSE)?;
			}
			write_char(&mut tail, BRACKET_CLOSE)?;
			write_char(&mut tail, PAREN_CLOSE)
		})()
		.expect(INFALLIBLE);
		Self {
			inputs,
			tail,
			blanks,
		}
	}

	fn head(outputs: &impl AtermWriteable) -> Vec<u8> {
		let mut head = Vec::with_capacity(256);
		head.extend_from_slice(DERIVATION_PREFIX.as_bytes());
		write_char(&mut head, PAREN_OPEN)
			.and_then(|()| outputs.aterm_write(&mut head))
			.and_then(|()| write_char(&mut head, COMMA))
			.expect(INFALLIBLE);
		head
	}

	/// The hash that the output paths are computed from.
	pub(super) fn masked_hash(&self, outputs: &OutputsBuilder) -> Sha256 {
		let mut hasher = Sha256Digester::new();
		hasher.update(Self::head(outputs));
		hasher.update(&self.inputs);
		hasher.update(&self.tail);
		hasher.finalize()
	}

	/// The hash modulo with the output paths filled in, and the hash of the
	/// whole serialization, which has `input_derivations` by their paths.
	pub(super) fn filled_hashes(
		&self,
		outputs: &Outputs,
		input_derivations: &BTreeMap<StorePath, BTreeSet<OutputName>>,
	) -> (Sha256, Sha256) {
		let head = Self::head(outputs);
		let mut paths = Vec::with_capacity(input_derivations.len() * 96 + 2);
		write_input_derivations(&mut paths, input_derivations.iter()).expect(INFALLIBLE);
		let mut tail = Vec::with_capacity(self.tail.len() + self.blanks.len() * 128);
		let mut written = 0;
		for (at, name) in &self.blanks {
			tail.extend_from_slice(&self.tail[written..*at]);
			let path = outputs.get(name).expect("every output has a path");
			tail.extend_from_slice(path.to_absolute_path().as_bytes());
			written = *at;
		}
		tail.extend_from_slice(&self.tail[written..]);

		let [modulo, whole] = [&self.inputs, &paths].map(|inputs| {
			let mut hasher = Sha256Digester::new();
			hasher.update(&head);
			hasher.update(inputs);
			hasher.update(&tail);
			hasher.finalize()
		});
		(modulo, whole)
	}
}

/// The value of an environment variable in [`SharedParts`].
enum Variable<'a> {
	Given(&'a BString),
	Output(&'a OutputName),
}

/// Writes a character to the writer.
pub(crate) fn write_char(writer: &mut impl Write, c: char) -> io::Result<()> {
	let mut buf = [0; 4];
	let b = c.encode_utf8(&mut buf).as_bytes();
	writer.write_all(b)
}

/// Write a string `s` as a quoted field to the writer.
/// The `escape` argument controls whether escaping will be skipped.
/// This is the case if `s` is known to only contain characters that need no
/// escaping.
pub(crate) fn write_field<S: AsRef<[u8]>>(
	writer: &mut impl Write,
	s: S,
	escape: bool,
) -> io::Result<()> {
	write_char(writer, QUOTE)?;

	if !escape {
		writer.write_all(s.as_ref())?;
	} else {
		write_escaped(s, writer)?;
	}

	write_char(writer, QUOTE)?;

	Ok(())
}

fn write_array_elements<S>(
	writer: &mut impl Write,
	elements: impl IntoIterator<Item = S>,
) -> Result<(), io::Error>
where
	S: AtermWriteable,
{
	for (index, element) in elements.into_iter().enumerate() {
		if index > 0 {
			write_char(writer, COMMA)?;
		}

		element.aterm_write(writer)?;
	}

	Ok(())
}

fn write_input_derivations<'a, I, K>(
	writer: &mut impl Write,
	input_derivations_sorted: I,
) -> Result<(), io::Error>
where
	I: Iterator<Item = (K, &'a BTreeSet<OutputName>)>,
	K: AtermWriteable,
{
	write_char(writer, BRACKET_OPEN)?;

	for (ii, (k, output_names)) in input_derivations_sorted.enumerate() {
		if ii > 0 {
			write_char(writer, COMMA)?;
		}

		write_char(writer, PAREN_OPEN)?;
		k.aterm_write(writer)?;
		write_char(writer, COMMA)?;

		write_char(writer, BRACKET_OPEN)?;
		write_array_elements(writer, output_names)?;
		write_char(writer, BRACKET_CLOSE)?;

		write_char(writer, PAREN_CLOSE)?;
	}

	write_char(writer, BRACKET_CLOSE)?;

	Ok(())
}

fn write_input_sources(
	writer: &mut impl Write,
	input_sources: &BTreeSet<StorePath>,
) -> Result<(), io::Error> {
	write_char(writer, BRACKET_OPEN)?;
	write_array_elements(writer, input_sources)?;
	write_char(writer, BRACKET_CLOSE)?;

	Ok(())
}

fn write_system(writer: &mut impl Write, platform: &[u8]) -> Result<(), Error> {
	write_field(writer, platform, true)?;
	Ok(())
}

fn write_builder(writer: &mut impl Write, builder: &[u8]) -> Result<(), Error> {
	write_field(writer, builder, true)?;
	Ok(())
}

fn write_arguments(writer: &mut impl Write, arguments: &[BString]) -> Result<(), io::Error> {
	write_char(writer, BRACKET_OPEN)?;
	write_array_elements(writer, arguments)?;
	write_char(writer, BRACKET_CLOSE)?;

	Ok(())
}

fn write_environment<E, K, V>(writer: &mut impl Write, environment: E) -> Result<(), io::Error>
where
	E: IntoIterator<Item = (K, V)>,
	K: AsRef<[u8]>,
	V: AsRef<[u8]>,
{
	write_char(writer, BRACKET_OPEN)?;

	for (i, (k, v)) in environment.into_iter().enumerate() {
		if i > 0 {
			write_char(writer, COMMA)?;
		}

		write_char(writer, PAREN_OPEN)?;
		write_field(writer, k, false)?;
		write_char(writer, COMMA)?;
		write_field(writer, v, true)?;
		write_char(writer, PAREN_CLOSE)?;
	}

	write_char(writer, BRACKET_CLOSE)?;

	Ok(())
}

/// Returns an iterator combining two other iterators (sorted by K).
///
/// If K is found in the shadow iterator (B), the element will be yielded from B,
/// else from A.
///
/// This allows computing environment variables without having to clone and
/// mutate the entire environment variables struct (see [DerivationBuilder::hash_derivation_modulo]).
pub(super) fn shadow<A, B, K, V>(main: A, shadow: B) -> ShadowIter<A::IntoIter, B::IntoIter>
where
	K: Ord,
	A: IntoIterator<Item = (K, V)>,
	B: IntoIterator<Item = (K, V)>,
{
	ShadowIter {
		main: main.into_iter().peekable(),
		shadow: shadow.into_iter().peekable(),
	}
}

/// Iterator for the [shadow] function.
pub(super) struct ShadowIter<A: Iterator, B: Iterator> {
	main: std::iter::Peekable<A>,
	shadow: std::iter::Peekable<B>,
}

impl<A, B, K, V> Iterator for ShadowIter<A, B>
where
	K: Ord,
	A: Iterator<Item = (K, V)>,
	B: Iterator<Item = (K, V)>,
{
	type Item = (K, V);

	fn next(&mut self) -> Option<Self::Item> {
		match (self.main.peek(), self.shadow.peek()) {
			(Some((main_k, _)), Some((shadow_k, _))) if main_k < shadow_k => self.main.next(),
			(Some((main_k, _)), Some((shadow_k, _))) if main_k == shadow_k => {
				self.main.next();
				self.shadow.next()
			}
			(_, Some(_)) => self.shadow.next(),
			(Some(_), None) => self.main.next(),
			(None, None) => None,
		}
	}
}
