#[cfg(feature = "serde")]
use crate::derivation::output::OutputHash;
use crate::derivation::{DerivationBuilder, UnverifiedDerivation};
use crate::derivation::{DerivationError, DrvHashModulo};
use crate::derivation::{OutputName, OutputsBuilder, lookup_fn};
#[cfg(test)]
use crate::nixhash::Sha256;
use crate::store_path::{StorePath, StorePathRef};
#[cfg(feature = "serde")]
use bstr::{BStr, BString};
#[cfg(feature = "serde")]
use hex_literal::hex;
#[cfg(feature = "serde")]
use rstest::rstest;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
#[cfg(feature = "serde")]
use std::path::{Path, PathBuf};
use std::str::FromStr;

const RESOURCES_PATHS: &str = "src/derivation/tests/derivation_tests";

#[cfg(feature = "serde")]
#[rstest]
fn check_serialization(
	#[files("src/derivation/tests/derivation_tests/ok/*.drv")]
	#[exclude("(cp1252)|(latin1)")] // skip JSON files known to fail parsing
	path_to_drv_file: PathBuf,
) {
	let json_bytes =
		fs::read(path_to_drv_file.with_extension("drv.json")).expect("unable to read JSON");
	let derivation: UnverifiedDerivation =
		serde_json::from_slice(&json_bytes).expect("JSON was not well-formatted");

	let mut serialized_derivation = Vec::new();
	derivation.serialize(&mut serialized_derivation).unwrap();

	let expected = fs::read(&path_to_drv_file).expect("unable to read .drv");

	assert_eq!(expected, BStr::new(&serialized_derivation));
}

#[cfg(feature = "serde")]
#[rstest]
fn validate(
	#[files("src/derivation/tests/derivation_tests/ok/*.drv")]
	#[exclude("(cp1252)|(latin1)")] // skip JSON files known to fail parsing
	path_to_drv_file: PathBuf,
) {
	let json_bytes =
		fs::read(path_to_drv_file.with_extension("drv.json")).expect("unable to read JSON");
	let derivation: UnverifiedDerivation =
		serde_json::from_slice(&json_bytes).expect("JSON was not well-formatted");

	let (builder, outputs) = derivation.into_parts();
	builder
		.build_unverified(outputs)
		.expect("derivation failed to validate");
}

#[cfg(feature = "serde")]
#[rstest]
fn check_to_aterm_bytes(
	#[files("src/derivation/tests/derivation_tests/ok/*.drv")]
	#[exclude("(cp1252)|(latin1)")] // skip JSON files known to fail parsing
	path_to_drv_file: PathBuf,
) {
	let json_bytes =
		fs::read(path_to_drv_file.with_extension("drv.json")).expect("unable to read JSON");
	let derivation: UnverifiedDerivation =
		serde_json::from_slice(&json_bytes).expect("JSON was not well-formatted");

	let expected = fs::read(&path_to_drv_file).expect("unable to read .drv");

	assert_eq!(expected, BStr::new(&derivation.to_aterm_bytes()));
}

/// Reads in derivations in ATerm representation, parses with that parser,
/// then compares the structs with the ones obtained by parsing the JSON
/// representations.
#[cfg(feature = "serde")]
#[rstest]
fn from_aterm_bytes(
	#[files("src/derivation/tests/derivation_tests/ok/*.drv")] path_to_drv_file: PathBuf,
) {
	// Read in ATerm representation.
	let aterm_bytes = fs::read(&path_to_drv_file).expect("unable to read .drv");
	let parsed_drv = UnverifiedDerivation::from_aterm_bytes(&aterm_bytes).expect("must succeed");

	// For where we're able to load JSON fixtures, parse them and compare the structs.
	// For where we're not, compare the bytes manually.
	if path_to_drv_file.file_name().is_some_and(|s| {
		s.as_encoded_bytes().ends_with(b"cp1252.drv")
			|| s.as_encoded_bytes().ends_with(b"latin1.drv")
	}) {
		assert_eq!(
			&[0xc5, 0xc4, 0xd6][..],
			parsed_drv.environment().get(b"chars".as_slice()).unwrap(),
			"expected bytes to match",
		);
	} else {
		let json_bytes =
			fs::read(path_to_drv_file.with_extension("drv.json")).expect("unable to read JSON");
		let fixture_derivation: UnverifiedDerivation =
			serde_json::from_slice(&json_bytes).expect("JSON was not well-formatted");

		assert_eq!(fixture_derivation, parsed_drv);
	}

	// Finally, write the ATerm serialization to another buffer, ensuring it's
	// stable (and we compare all fields we couldn't compare in the non-utf8
	// derivations)

	assert_eq!(
		&aterm_bytes,
		&BString::new(parsed_drv.to_aterm_bytes()),
		"expected serialized ATerm to match initial input"
	);
}

/// A repeated environment key keeps its last value, as CppNix 2.35.2's
/// `insert_or_assign` does, and serialising again drops the repeat.
#[test]
fn from_aterm_bytes_duplicate_map_key() {
	let buf: Vec<u8> =
		fs::read(format!("{}/{}", RESOURCES_PATHS, "duplicate.drv")).expect("unable to read .drv");

	let drv = UnverifiedDerivation::from_aterm_bytes(&buf).expect("must parse");
	assert_eq!(
		drv.environment()
			.get(b"name".as_slice())
			.map(|v| v.as_slice()),
		Some(&b"bar"[..])
	);

	let canonical = drv.to_aterm_bytes();
	assert_eq!(
		canonical.len(),
		buf.len() - br#",("name","foo")"#.len(),
		"only the replaced pair is dropped"
	);
}

/// CppNix 2.35.2 parses an empty platform, builder and environment key, and
/// input derivations whose name lacks `.drv`; building one from a
/// [`DerivationBuilder`] still rejects them.
#[test]
fn from_aterm_bytes_accepts_what_builders_reject() {
	let aterm = br#"Derive([("out","/nix/store/4q0pg5zpfmznxscq3avycvf9xdvx50n3-bar","","")],[("/nix/store/4q0pg5zpfmznxscq3avycvf9xdvx50n3-bar",["out"])],[],"","",[],[("","x")])"#;

	let drv = UnverifiedDerivation::from_aterm_bytes(aterm).expect("must parse");
	assert_eq!(drv.to_aterm_bytes(), aterm);

	let (builder, outputs) = drv.into_parts();
	builder
		.build_unverified(outputs)
		.expect_err("builders validate their fields");
}

/// Read in a derivation in ATerm, but add some garbage at the end.
/// Ensure the parser detects and fails in this case.
#[test]
fn from_aterm_bytes_trailer() {
	let mut buf: Vec<u8> = fs::read(format!(
		"{}/ok/{}",
		RESOURCES_PATHS, "0hm2f1psjpcwg8fijsmr4wwxrx59s092-bar.drv"
	))
	.expect("unable to read .drv");

	buf.push(0x00);

	UnverifiedDerivation::from_aterm_bytes(&buf).expect_err("must fail");
}

#[cfg(feature = "serde")]
#[rstest]
#[case::fixed_sha256("bar", "0hm2f1psjpcwg8fijsmr4wwxrx59s092-bar.drv")]
#[case::simple_sha256("foo", "4wvvbi4jwn0prsdxb7vs673qa5h9gr7x-foo.drv")]
#[case::fixed_sha1("bar", "ss2p4wmxijn652haqyd7dckxwl4c7hxx-bar.drv")]
#[case::simple_sha1("foo", "ch49594n9avinrf8ip0aslidkc4lxkqv-foo.drv")]
#[case::multiple_outputs("has-multi-out", "h32dahq0bx5rp1krcdx3a53asj21jvhk-has-multi-out.drv")]
#[case::structured_attrs(
	"structured-attrs",
	"9lj1lkjm2ag622mh4h9rpy6j607an8g2-structured-attrs.drv"
)]
#[case::unicode("unicode", "52a9id8hx688hvlnz4d1n25ml1jdykz0-unicode.drv")]
fn derivation_path(#[case] name: &str, #[case] expected_path: &str) {
	let json_bytes = fs::read(format!("{RESOURCES_PATHS}/ok/{expected_path}.json"))
		.expect("unable to read JSON");
	let derivation: UnverifiedDerivation =
		serde_json::from_slice(&json_bytes).expect("JSON was not well-formatted");

	assert_eq!(
		derivation.calculate_derivation_path(name).unwrap(),
		StorePath::from_str(expected_path).unwrap()
	);
}

/// This trims all output paths from a Derivation struct,
/// by setting outputs[$outputName].path and environment[$outputName] to the empty string.
#[cfg(feature = "serde")]
fn derivation_without_output_paths(derivation: &UnverifiedDerivation) -> DerivationBuilder {
	derivation.clone().into_parts().0
	/*
	let mut trimmed_env = derivation.environment.clone();
	let mut trimmed_outputs = derivation.outputs.clone();
	trimmed_outputs.trim_store_paths();

	for output_name in derivation.outputs.keys() {
		trimmed_env.insert(output_name.as_str().to_owned(), "".into());
		assert!(trimmed_outputs.contains_key(output_name));
	}

	// replace environment and outputs with the trimmed variants
	DerivationBuilder {
		environment: trimmed_env,
		outputs: trimmed_outputs,
		..derivation.clone()
	}
	*/
}

#[cfg(feature = "serde")]
#[rstest]
#[case::fixed_sha256("0hm2f1psjpcwg8fijsmr4wwxrx59s092-bar.drv", Sha256::new(hex!("724f3e3634fce4cbbbd3483287b8798588e80280660b9a63fd13a1bc90485b33")))]
#[case::fixed_sha1("ss2p4wmxijn652haqyd7dckxwl4c7hxx-bar.drv", Sha256::new(hex!("c79aebd0ce3269393d4a1fde2cbd1d975d879b40f0bf40a48f550edc107fd5df")))]
fn hash_derivation_modulo_fixed(#[case] drv_path: &str, #[case] expected_digest: Sha256) {
	// read in the fixture
	let json_bytes =
		fs::read(format!("{RESOURCES_PATHS}/ok/{drv_path}.json")).expect("unable to read JSON");
	let drv: UnverifiedDerivation = serde_json::from_slice(&json_bytes).expect("must deserialize");

	let actual = drv
		.hash_derivation_modulo(lookup_fn(|_| panic!("must not be called")))
		.expect("must calculate hdm");
	assert_eq!(
		crate::derivation::DrvHashModulo::Fixed(std::collections::BTreeMap::from([(
			OutputName::out(),
			expected_digest,
		)])),
		actual
	);
}

#[test]
fn fixed_input_with_no_requested_outputs_has_no_masked_input() {
	let input = StorePath::from_str("0hm2f1psjpcwg8fijsmr4wwxrx59s092-bar.drv").unwrap();
	let mut builder = DerivationBuilder {
		command: ":".into(),
		system: ":".into(),
		..Default::default()
	};
	let without_input = builder
		.hash_derivation_modulo_with_outputs(
			&builder.environment,
			&builder.outputs,
			lookup_fn(|_| panic!("no lookup expected")),
		)
		.unwrap();
	builder.input_derivations.insert(input, BTreeSet::new());
	let with_empty_input = builder
		.hash_derivation_modulo_with_outputs(
			&builder.environment,
			&builder.outputs,
			lookup_fn(|_| {
				Some(DrvHashModulo::Fixed(BTreeMap::from([(
					OutputName::out(),
					Sha256::new([1; 32]),
				)])))
			}),
		)
		.unwrap();
	assert_eq!(with_empty_input, without_input);
}

#[test]
fn fixed_input_requires_the_requested_output() {
	let input = StorePath::from_str("0hm2f1psjpcwg8fijsmr4wwxrx59s092-bar.drv").unwrap();
	let missing = OutputName::from_static("missing").unwrap();
	let mut builder = DerivationBuilder {
		command: ":".into(),
		system: ":".into(),
		..Default::default()
	};
	builder
		.input_derivations
		.insert(input.clone(), BTreeSet::from([missing.clone()]));
	let error = builder
		.hash_derivation_modulo_with_outputs(
			&builder.environment,
			&builder.outputs,
			lookup_fn(|_| {
				Some(DrvHashModulo::Fixed(BTreeMap::from([(
					OutputName::out(),
					Sha256::new([1; 32]),
				)])))
			}),
		)
		.unwrap_err();
	assert_eq!(
		error,
		DerivationError::MissingFixedInputOutput(input, missing)
	);
}

/// This reads a Derivation (in A-Term), trims out all fields containing
/// calculated output paths, then triggers the output path calculation and
/// compares the struct to match what was originally read in.
#[cfg(feature = "serde")]
#[rstest]
#[case::fixed_sha256("bar", "0hm2f1psjpcwg8fijsmr4wwxrx59s092-bar.drv")]
#[case::simple_sha256("foo", "4wvvbi4jwn0prsdxb7vs673qa5h9gr7x-foo.drv")]
#[case::fixed_sha1("bar", "ss2p4wmxijn652haqyd7dckxwl4c7hxx-bar.drv")]
#[case::simple_sha1("foo", "ch49594n9avinrf8ip0aslidkc4lxkqv-foo.drv")]
#[case::multiple_outputs("has-multi-out", "h32dahq0bx5rp1krcdx3a53asj21jvhk-has-multi-out.drv")]
#[case::structured_attrs(
	"structured-attrs",
	"9lj1lkjm2ag622mh4h9rpy6j607an8g2-structured-attrs.drv"
)]
#[case::unicode("unicode", "52a9id8hx688hvlnz4d1n25ml1jdykz0-unicode.drv")]
#[case::cp1252("cp1252", "m1vfixn8iprlf0v9abmlrz7mjw1xj8kp-cp1252.drv")]
#[case::latin1("latin1", "x6p0hg79i3wg0kkv7699935f7rrj9jf3-latin1.drv")]
fn output_paths(#[case] name: &str, #[case] drv_path_str: &str) {
	// read in the derivation
	let expected_derivation = UnverifiedDerivation::from_aterm_bytes(
		&fs::read(format!("{RESOURCES_PATHS}/ok/{drv_path_str}")).expect("unable to read .drv"),
	)
	.expect("must succeed");

	// create a version without output paths, simulating we constructed the
	// struct.
	let builder = derivation_without_output_paths(&expected_derivation);
	let derivation = builder
		.build(
			name,
			lookup_fn(|parent_drv_path: &StorePathRef| {
				// 4wvvbi4jwn0prsdxb7vs673qa5h9gr7x-foo.drv may lookup /nix/store/0hm2f1psjpcwg8fijsmr4wwxrx59s092-bar.drv
				// ch49594n9avinrf8ip0aslidkc4lxkqv-foo.drv may lookup /nix/store/ss2p4wmxijn652haqyd7dckxwl4c7hxx-bar.drv
				if name == "foo"
					&& ((drv_path_str == "4wvvbi4jwn0prsdxb7vs673qa5h9gr7x-foo.drv"
						&& parent_drv_path.to_string()
							== "0hm2f1psjpcwg8fijsmr4wwxrx59s092-bar.drv")
						|| (drv_path_str == "ch49594n9avinrf8ip0aslidkc4lxkqv-foo.drv"
							&& parent_drv_path.to_string()
								== "ss2p4wmxijn652haqyd7dckxwl4c7hxx-bar.drv"))
				{
					// do the lookup, by reading in the fixture of the requested
					// drv_name, and calculating its drv replacement (on the non-stripped version)
					// In a real-world scenario you would have already done this during construction.

					let json_bytes = fs::read(format!(
						"{}/ok/{}.json",
						RESOURCES_PATHS,
						Path::new(&parent_drv_path.to_string())
							.file_name()
							.unwrap()
							.to_string_lossy()
					))
					.expect("unable to read JSON");

					let drv: UnverifiedDerivation =
						serde_json::from_slice(&json_bytes).expect("must deserialize");

					// calculate hash_derivation_modulo for each parent.
					// This may not trigger subsequent requests, as both parents are FOD.
					drv.hash_derivation_modulo(lookup_fn(|_| panic!("must not lookup")))
						.ok()
				} else {
					// we only expect this to be called in the "foo" testcase, for the "bar derivations"
					panic!("may only be called for foo testcase on bar derivations");
				}
			}),
		)
		.expect("able to build derivation");

	// The derivation should now look like it was before
	assert_eq!(expected_derivation, derivation);
}

/// Exercises the output path calculation functions like a constructing client
/// (an implementation of builtins.derivation) would do:
///
/// ```nix
/// rec {
///   bar = builtins.derivation {
///     name = "bar";
///     builder = ":";
///     system = ":";
///     outputHash = "08813cbee9903c62be4c5027726a418a300da4500b2d369d3af9286f4815ceba";
///     outputHashAlgo = "sha256";
///     outputHashMode = "recursive";
///   };
///
///   foo = builtins.derivation {
///     name = "foo";
///     builder = ":";
///     system = ":";
///     inherit bar;
///   };
/// }
/// ```
/// It first assembles the bar derivation, does the output path calculation on
/// it, then continues with the foo derivation.
///
/// The code ensures the resulting Derivations match our fixtures.
///
/// This logic is mirrored in `derivation-output-path-construction` case in nix-language-test-suite
#[cfg(feature = "serde")]
#[test]
fn output_path_construction() {
	// create the bar derivation
	let mut bar_drv = DerivationBuilder {
		command: ":".into(),
		system: ":".into(),
		..Default::default()
	};

	// assemble bar env
	let bar_env = &mut bar_drv.environment;
	bar_env.insert("builder".into(), ":".into());
	bar_env.insert("name".into(), "bar".into());
	bar_env.insert("out".into(), "".into()); // will be calculated
	bar_env.insert(
		"outputHash".into(),
		"08813cbee9903c62be4c5027726a418a300da4500b2d369d3af9286f4815ceba".into(),
	);
	bar_env.insert("outputHashAlgo".into(), "sha256".into());
	bar_env.insert("outputHashMode".into(), "recursive".into());
	bar_env.insert("system".into(), ":".into());

	// assemble bar outputs
	bar_drv.outputs = OutputsBuilder::Fixed(
		OutputHash::from_mode_algo_and_digest(
			"r:sha256",
			hex!("08813cbee9903c62be4c5027726a418a300da4500b2d369d3af9286f4815ceba"),
		)
		.expect("valid OutputHash"),
	);

	// calculate bar output paths
	let bar_drv = bar_drv
		.build("bar", lookup_fn(|_| panic!("is FOD, should not lookup")))
		.expect("must be able to build");

	// ensure it matches our bar fixture
	let bar_json_bytes = fs::read(format!(
		"{}/ok/{}.json",
		RESOURCES_PATHS, "0hm2f1psjpcwg8fijsmr4wwxrx59s092-bar.drv"
	))
	.expect("unable to read JSON");
	let bar_drv_expected: UnverifiedDerivation =
		serde_json::from_slice(&bar_json_bytes).expect("must deserialize");
	assert_eq!(bar_drv_expected, bar_drv);

	// now construct foo, which requires bar_drv
	// Note how we refer to the output path, drv name and replacement_str (with calculated output paths) of bar.
	let bar_output_path = bar_drv
		.outputs()
		.get(&OutputName::out())
		.expect("must exist");
	let bar_drv_hash_derivation_modulo = bar_drv
		.hash_derivation_modulo(lookup_fn(|_| panic!("is FOD, should not lookup")))
		.expect("must calculate hdm");

	let bar_drv_path = bar_drv.recalculate_derivation_path().expect("must succeed");

	// create foo derivation
	let mut foo_drv = DerivationBuilder {
		command: ":".into(),
		system: ":".into(),
		..Default::default()
	};

	// assemble foo env
	let foo_env = &mut foo_drv.environment;
	foo_env.insert(
		"bar".into(),
		bar_output_path.to_absolute_path().as_bytes().into(),
	);
	foo_env.insert("builder".into(), ":".into());
	foo_env.insert("name".into(), "foo".into());
	foo_env.insert("out".into(), "".into()); // will be calculated
	foo_env.insert("system".into(), ":".into());

	// assemble foo input_derivations
	foo_drv
		.input_derivations
		.insert(bar_drv_path, BTreeSet::from([OutputName::out()]));

	// calculate foo output paths
	let foo_drv = foo_drv
		.build(
			"foo",
			lookup_fn(|drv_path| {
				if drv_path.to_string() != "0hm2f1psjpcwg8fijsmr4wwxrx59s092-bar.drv" {
					panic!("lookup called with unexpected drv_path: {drv_path}");
				}
				Some(bar_drv_hash_derivation_modulo.clone())
			}),
		)
		.expect("must build derivation");

	// ensure it matches our foo fixture
	let foo_json_bytes = fs::read(format!(
		"{}/ok/{}.json",
		RESOURCES_PATHS, "4wvvbi4jwn0prsdxb7vs673qa5h9gr7x-foo.drv",
	))
	.expect("unable to read JSON");
	let foo_drv_expected: UnverifiedDerivation =
		serde_json::from_slice(&foo_json_bytes).expect("must deserialize");
	assert_eq!(foo_drv_expected, foo_drv);

	assert_eq!(
		StorePath::from_str("4wvvbi4jwn0prsdxb7vs673qa5h9gr7x-foo.drv").expect("must succeed"),
		foo_drv.recalculate_derivation_path().expect("must succeed")
	);
}

/// The shared serialization has to give what separate ones do, with escapes, a
/// variable an output hides and outputs before, between and after others.
#[test]
fn build_with_hash_modulo_matches_separate_hashes() {
	let regular = StorePath::from_str("4wvvbi4jwn0prsdxb7vs673qa5h9gr7x-foo.drv").unwrap();
	let fixed = StorePath::from_str("0hm2f1psjpcwg8fijsmr4wwxrx59s092-bar.drv").unwrap();
	let lookup = |path: &StorePathRef<'_>| {
		Some(if path.name() == "bar.drv" {
			DrvHashModulo::Fixed(BTreeMap::from([(OutputName::out(), Sha256::new([1; 32]))]))
		} else {
			DrvHashModulo::Regular(Sha256::new([2; 32]))
		})
	};
	let names = ["a", "dev", "out", "zz"].map(|name| OutputName::from_static(name).unwrap());
	let env = [
		("builder", ":"),
		("dev", "hidden"),
		("text", "a \"quoted\"\n\tline\\"),
	];
	for outputs in [
		OutputsBuilder::InputAddressed(names.iter().cloned().collect()),
		OutputsBuilder::InputAddressed(BTreeSet::from([OutputName::out()])),
		OutputsBuilder::Fixed(crate::derivation::OutputHash {
			mode: crate::derivation::OutputHashMode::Flat,
			hash: crate::nixhash::NixHash::Sha256([3; 32]),
		}),
	] {
		let builder = DerivationBuilder {
			arguments: vec!["-c".into(), "echo \"$out\"".into()],
			command: ":".into(),
			system: "x86_64-linux".into(),
			environment: env.map(|(k, v)| (k.into(), v.into())).into_iter().collect(),
			input_derivations: BTreeMap::from([
				(regular.clone(), names[1..3].iter().cloned().collect()),
				(fixed.clone(), BTreeSet::from([OutputName::out()])),
			]),
			input_sources: BTreeSet::from([StorePath::from_str(
				"4wvvbi4jwn0prsdxb7vs673qa5h9gr7x-source",
			)
			.unwrap()]),
			outputs,
		};
		let expected = builder.clone().build("name", lookup_fn(lookup)).unwrap();
		let (actual, modulo) = builder
			.build_with_hash_modulo("name", lookup_fn(lookup))
			.unwrap();
		assert_eq!(actual, expected);
		assert_eq!(
			modulo,
			expected.hash_derivation_modulo(lookup_fn(lookup)).unwrap()
		);
	}
}
