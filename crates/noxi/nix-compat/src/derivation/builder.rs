use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use bstr::BString;
use tracing::warn;

use crate::derivation::outputs::OutputsBuilder;
use crate::derivation::write::{AtermWriteable, SharedParts, shadow};
use crate::derivation::{Derivation, UnverifiedDerivation};
use crate::derivation::{
	DerivationError, DrvHashModulo, HashDerivationModuloLookup, OutputHashMode, OutputName,
	Outputs, outputs::OutputsError,
};
use crate::nixhash::Sha256;
use crate::store_path::{self, StorePath};

/// Builder for [`Derivation`] and [`UnverifiedDerivation`].
///
/// This helps to build either a `Derivation` or a `UnverifiedDerivation` from
/// its component fields.
///
/// Since both `Derivation` and `UnverifiedDerivation` are immutable
/// this builder is needed to construct them from scratch.
///
/// The fields are public so that they can be mutated without any getters and setters.
/// The fields don't know about output paths for a derivation, only output names
/// and whether it's a FOD.
///
/// Once the fields are populated:
///  - [`build`] returns a fully validated [`Derivation`].
///    It takes the derivation name and the HDM lookup function, calculating output paths on its own.
///  - [`build_unverified`] returns a [`UnverifiedDerivation`]
///    It takes [Outputs], which can be constructed using the constructors there.
///
/// ## Validation
///
/// When building a [`Derivation`] or an [`UnverifiedDerivation`] from a builder the following things
/// are checked. Parsing ATerm skips these checks, as CppNix 2.35.2 does:
/// - [`StorePath`] of input derivations end in `.drv`.
/// - `system` is not empty.
/// - `builder` is not empty.
/// - no environment variable name is empty.
///
/// In addition, if producing a [Derivation], all of its invariants are checked as well.
///
/// [`StorePath`]: nix_compat::store_path::StorePath
/// [`build`]: Self::build
/// [`build_unverified`]: Self::build_unverified
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize))]
pub struct DerivationBuilder {
	/// Command line arguments to builder
	#[cfg_attr(feature = "serde", serde(rename = "args"))]
	pub arguments: Vec<BString>,

	/// Command to execute. This is usually a path to `bash`.
	///
	/// **NOTE:** This is called `builder` in cppnix and in Nix code.
	pub command: BString,

	/// Environment variables to include in build environmennt.
	#[cfg_attr(feature = "serde", serde(rename = "env"))]
	pub environment: BTreeMap<BString, BString>,

	/// Map from drv path to output names used from this derivation.
	#[cfg_attr(feature = "serde", serde(rename = "inputDrvs"))]
	pub input_derivations: BTreeMap<StorePath, BTreeSet<OutputName>>,

	/// Plain store paths of additional inputs.
	#[cfg_attr(feature = "serde", serde(rename = "inputSrcs"))]
	pub input_sources: BTreeSet<StorePath>,

	/// Builder for the outputs of this derivation.
	pub outputs: OutputsBuilder,

	/// System used to build this derivation.
	pub system: BString,
}

impl DerivationBuilder {
	/// Calculate HDM with provided environment variable and output replacements.
	pub(super) fn hash_derivation_modulo_with_outputs<O, L, E, EK, EV>(
		&self,
		environment: E,
		outputs: &O,
		lookup: L,
	) -> Result<Sha256, DerivationError>
	where
		E: IntoIterator<Item = (EK, EV)>,
		EK: AsRef<[u8]>,
		EV: AsRef<[u8]>,
		O: AtermWriteable,
		L: HashDerivationModuloLookup,
	{
		let fixed_names = BTreeSet::from([OutputName::out()]);
		let replacements = self.hashed_inputs(lookup, &fixed_names)?;
		let mut content = Vec::new();
		let _ = self.serialize_with_replacements(
			&mut content,
			environment,
			outputs,
			replacements.iter().map(|(hdm, names)| (hdm, *names)),
		);
		Ok(Sha256::digest_bytes(content))
	}

	/// The input derivations by their hash derivation modulo. An output of a
	/// fixed-output derivation has a hash of its own and `fixed_names`, which
	/// is `out`, for its output names.
	fn hashed_inputs<'a, L>(
		&'a self,
		lookup: L,
		fixed_names: &'a BTreeSet<OutputName>,
	) -> Result<BTreeMap<Sha256, &'a BTreeSet<OutputName>>, DerivationError>
	where
		L: HashDerivationModuloLookup,
	{
		// For each input_derivation, look up the hash derivation modulo,
		// and replace the derivation path with the hash_derivation_modulo.
		//
		// Like CppNix 2.35.2's `insert_or_assign`, when two inputs have the same
		// hash, the output names of the later one in path order replace those of
		// the earlier one instead of being merged with them.
		let mut replacements = BTreeMap::<Sha256, &BTreeSet<OutputName>>::new();
		for (drv_path, output_names) in &self.input_derivations {
			let hdm = lookup
				.lookup_hdm(&drv_path.as_ref())
				.ok_or_else(|| DerivationError::MissingInputDerivation(drv_path.clone()))?;
			match hdm {
				DrvHashModulo::Regular(hash) => {
					replacements.insert(hash, output_names);
				}
				DrvHashModulo::Fixed(output_hashes) => {
					for output_name in output_names {
						let hash = output_hashes.get(output_name).ok_or_else(|| {
							DerivationError::MissingFixedInputOutput(
								drv_path.clone(),
								output_name.clone(),
							)
						})?;
						replacements.insert(*hash, fixed_names);
					}
				}
			}
		}

		Ok(replacements)
	}

	/// The masked hash that input-addressed output paths are computed from.
	///
	/// `mask` decides which environment variables named after outputs are
	/// blanked. When constructing a derivation every output gets one, as
	/// `derivationStrict` sets them before computing paths. When validating an
	/// existing derivation, CppNix's `maskOutputs` only blanks those present.
	fn masked_hash<L>(&self, lookup: L, mask: OutputEnvMask) -> Result<Sha256, DerivationError>
	where
		L: HashDerivationModuloLookup,
	{
		// In order to generate the correct ATerm, the environment variables that
		// correspond to each output need to be blank, but since `environment` is
		// a public field we can't gurantee this. So instead make a special
		// iterator where the blank entries hide the actual contents in
		// `environment`.
		let environment = shadow(
			self.environment
				.iter()
				.map(|(k, v)| (k.as_slice(), v.as_slice())),
			self.outputs
				.names()
				.filter(|name| {
					mask == OutputEnvMask::AllOutputs
						|| self.environment.contains_key(name.as_bytes())
				})
				.map(|name| (name.as_bytes(), &b""[..])),
		);
		self.hash_derivation_modulo_with_outputs(environment, &self.outputs, lookup)
	}

	/// Calculate and return [`Outputs`] for this `DerivationBuilder`.
	///
	/// This will also ensure that the [`OutputsBuilder`] is valid, and that
	/// the provided `name` can be combined with the name of the output to
	/// produce a valid [`StorePath`].
	///
	/// To calculate the outputs paths for input addressed outputs we
	/// need to lookup the [hash derivation modulo] of all input
	/// derivations, which is done using the provided
	/// [`HashDerivationModuloLookup`].
	///
	/// Internally this calls [`store_path::build_ca_path`] or
	/// [`store_path::build_output_path`], depending on output type, to actually
	/// make the [`StorePath`].
	///
	/// [hash derivation modulo]: nix_compat::derivation#hash-derivation-modulo
	pub fn calculate_outputs<L>(&self, name: &str, lookup: L) -> Result<Outputs, DerivationError>
	where
		L: HashDerivationModuloLookup,
	{
		self.calculate_outputs_masked(name, lookup, OutputEnvMask::AllOutputs)
	}

	pub(super) fn calculate_outputs_masked<L>(
		&self,
		name: &str,
		lookup: L,
		mask: OutputEnvMask,
	) -> Result<Outputs, DerivationError>
	where
		L: HashDerivationModuloLookup,
	{
		match &self.outputs {
			OutputsBuilder::Fixed(output_hash) => {
				// For fixed output derivation we use [build_ca_path], otherwise we
				// use [build_output_path] with [hash_derivation_modulo].
				let store_path = store_path::build_ca_path(
					name,
					output_hash.mode == OutputHashMode::Recursive,
					&output_hash.hash,
					[],
					false,
				)
				.map_err(|e| OutputsError::InvalidOutputDerivationPath(name.to_string(), e))?;
				Ok(Outputs::fixed_output(
					output_hash.clone(),
					store_path.to_owned(),
				))
			}
			OutputsBuilder::InputAddressed(output_names) if output_names.is_empty() => {
				Err(OutputsError::NoOutputs().into())
			}
			OutputsBuilder::InputAddressed(output_names) => {
				validate_output_names(output_names)?;
				let hash_derivation_modulo = self.masked_hash(lookup, mask)?;
				input_addressed_outputs(name, output_names, &hash_derivation_modulo)
			}
		}
	}

	/// Consume this builder and return the built [`Derivation`] if possible.
	///
	/// This will build the [validated] and full [`Derivation`] using the data from
	/// this `DerivationBuilder`, the provided `name` and provided
	/// [`HashDerivationModuloLookup`].
	///
	/// [validated]: #validation
	pub fn build<L>(self, name: &str, lookup: L) -> Result<Derivation, DerivationError>
	where
		L: HashDerivationModuloLookup,
	{
		let outputs = self.calculate_outputs(name, lookup)?;

		let inner = self.build_unverified(outputs)?;
		let drv_path = inner.calculate_derivation_path(name)?;
		Ok(Derivation { drv_path, inner })
	}

	/// Like [`Self::build`], and also return the [hash derivation modulo] of the
	/// derivation, as [`UnverifiedDerivation::hash_derivation_modulo`] computes
	/// it. This serializes the derivation and looks up its inputs only once.
	///
	/// [hash derivation modulo]: nix_compat::derivation#hash-derivation-modulo
	pub fn build_with_hash_modulo<L>(
		self,
		name: &str,
		lookup: L,
	) -> Result<(Derivation, DrvHashModulo), DerivationError>
	where
		L: HashDerivationModuloLookup,
	{
		let output_names = match &self.outputs {
			OutputsBuilder::InputAddressed(names) if !names.is_empty() => names,
			_ => {
				let derivation = self.build(name, lookup)?;
				let modulo = derivation
					.fixed_hash_modulo()
					.expect("a built derivation without output names is fixed");
				return Ok((derivation, modulo));
			}
		};
		validate_output_names(output_names)?;
		let fixed_names = BTreeSet::from([OutputName::out()]);
		let hashed_inputs = self.hashed_inputs(lookup, &fixed_names)?;
		let parts = SharedParts::new(
			&self,
			output_names,
			hashed_inputs.iter().map(|(hash, names)| (hash, *names)),
		);
		let masked = parts.masked_hash(&self.outputs);
		let outputs = input_addressed_outputs(name, output_names, &masked)?;

		let inner = self.build_unverified(outputs)?;
		let (modulo, whole) = parts.filled_hashes(inner.outputs(), inner.input_derivations());
		let drv_path = inner.derivation_path_from_hash(name, whole)?;
		Ok((
			Derivation { drv_path, inner },
			DrvHashModulo::Regular(modulo),
		))
	}

	/// Consume this builder and return a [`UnverifiedDerivation`] with the provided `outputs`.
	///
	/// This will [validate] and update environment variables for outputs to their store paths.
	///
	/// [validate]: #validation
	pub fn build_unverified(
		mut self,
		outputs: Outputs,
	) -> Result<UnverifiedDerivation, DerivationError> {
		self.set_output_environment(&outputs)?;
		self.validate()?;
		self.build_unverified_as_parsed(outputs)
	}

	/// Like [`Self::build_unverified`], but skips [validation] of the
	/// platform, builder, environment keys and input derivations.
	///
	/// This is how CppNix 2.35.2's `tryResolve` builds a resolved
	/// derivation from an existing one: it checks nothing the parsed
	/// derivation did not already have to satisfy.
	///
	/// [validation]: #validation
	pub fn build_resolved(
		mut self,
		outputs: Outputs,
	) -> Result<UnverifiedDerivation, DerivationError> {
		self.set_output_environment(&outputs)?;
		self.build_unverified_as_parsed(outputs)
	}

	/// Check the output names and set the environment variable of each
	/// output to its store path.
	fn set_output_environment(&mut self, outputs: &Outputs) -> Result<(), DerivationError> {
		for output_name in outputs.names() {
			output_name.validate().map_err(|_| {
				DerivationError::InvalidOutputs(OutputsError::InvalidOutputName(
					output_name.to_string(),
				))
			})?;
		}
		// Set environment variables corresponding to outputs to the store path of the outputs.
		for (output_name, store_path) in outputs.iter() {
			if self
				.environment
				.insert(
					output_name.as_bytes().into(),
					store_path.to_absolute_path().into(),
				)
				.is_some()
			{
				warn!(output.name = %output_name, "this derivation's environment shadows the output name {output_name}");
			}
		}
		Ok(())
	}

	/// Like [`Self::build_unverified`], but leaves the environment as it is and
	/// skips [validation].
	///
	/// This is how a parsed derivation is built: CppNix's parser does not add
	/// environment variables for outputs, so neither may we, or a derivation
	/// without them would not round-trip. CppNix 2.35.2 also accepts an empty
	/// platform, builder or environment key and input derivations without a
	/// `.drv` name, both when parsing and when checking a derivation's invariants.
	///
	/// [validation]: #validation
	pub(super) fn build_unverified_as_parsed(
		mut self,
		outputs: Outputs,
	) -> Result<UnverifiedDerivation, DerivationError> {
		if self.outputs != outputs {
			self.outputs = outputs.clone().into_builder();
		}
		Ok(UnverifiedDerivation {
			builder: self,
			outputs,
		})
	}

	/// [Validate] the fields of this builder.
	///
	/// [Validate]: #validation
	fn validate(&self) -> Result<(), DerivationError> {
		// Validate all input_derivation paths to end with .drv.
		for (input_derivation_path, output_names) in &self.input_derivations {
			if !input_derivation_path.name().ends_with(".drv") {
				return Err(DerivationError::InvalidInputDerivationPrefix(
					input_derivation_path.to_string(),
				));
			}
			for output_name in output_names {
				output_name.validate().map_err(|_| {
					DerivationError::InvalidInputDerivationOutputName(
						input_derivation_path.to_string(),
						output_name.to_string(),
					)
				})?;
			}
		}

		// validate platform
		if self.system.is_empty() {
			return Err(DerivationError::InvalidPlatform(self.system.to_string()));
		}

		// validate command
		if self.command.is_empty() {
			return Err(DerivationError::InvalidCommand(self.command.to_string()));
		}

		// validate env, none of the keys may be empty.
		for k in self.environment.keys() {
			if k.is_empty() {
				return Err(DerivationError::InvalidEnvironmentKey(k.to_string()));
			}
		}

		Ok(())
	}
}

/// Which environment variables named after outputs are blanked in the masked form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OutputEnvMask {
	/// Every output, as when constructing a derivation.
	AllOutputs,
	/// Only outputs whose variable exists, as when validating one.
	ExistingOnly,
}

fn validate_output_names(output_names: &BTreeSet<OutputName>) -> Result<(), DerivationError> {
	for output_name in output_names {
		output_name.validate().map_err(|_| {
			DerivationError::InvalidOutputs(OutputsError::InvalidOutputName(
				output_name.to_string(),
			))
		})?;
	}
	Ok(())
}

/// The outputs of the input-addressed derivation `name`, given the hash
/// derivation modulo with blank outputs.
fn input_addressed_outputs(
	name: &str,
	output_names: &BTreeSet<OutputName>,
	hash_derivation_modulo: &Sha256,
) -> Result<Outputs, DerivationError> {
	let mut outputs = BTreeMap::new();
	for output_name in output_names.iter() {
		// Assemble the name, which is either the drv-name suffixed `-{output_name}`,
		// except in the `out` case, where it's omitted.
		let name = {
			let mut name = name.to_string();
			if output_name != &OutputName::out() {
				write!(name, "-{output_name}").unwrap();
			}
			name
		};

		// use [build_output_path] with [hash_derivation_modulo].
		let store_path = store_path::build_output_path(&name, hash_derivation_modulo, output_name)
			.map_err(|e| OutputsError::InvalidOutputDerivationPath(name.to_string(), e))?;
		if outputs
			.insert(output_name.clone(), store_path.to_owned())
			.is_some()
		{
			return Err(OutputsError::DuplicateOutputName(output_name.clone()).into());
		}
	}
	Outputs::input_addressed_from_iter(outputs).map_err(From::from)
}
