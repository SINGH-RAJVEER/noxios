use bstr::B;

use super::*;

#[test]
fn test_empty_attrs() {
	let attrs = NixAttrs::construct(0, vec![], &[])
		.expect("empty attr construction should succeed")
		.unwrap();

	assert!(
		matches!(attrs.0.as_ref(), AttrsRep::Empty),
		"empty attribute set should use optimised representation"
	);
}

#[test]
fn test_simple_attrs() {
	let attrs = NixAttrs::construct(1, vec![Value::from("key"), Value::from("value")], &[])
		.expect("simple attr construction should succeed")
		.unwrap();

	assert!(
		matches!(attrs.0.as_ref(), AttrsRep::Map { .. }),
		"simple attribute set should use map representation",
	)
}

#[test]
fn test_kv_attrs() {
	let name_val = Value::from("name");
	let value_val = Value::from("value");
	let meaning_val = Value::from("meaning");
	let forty_two_val = Value::Integer(42);

	let kv_attrs = NixAttrs::construct(
		2,
		vec![
			value_val,
			forty_two_val.clone(),
			name_val,
			meaning_val.clone(),
		],
		&[],
	)
	.expect("constructing K/V pair attrs should succeed")
	.unwrap();

	match kv_attrs.0.as_ref() {
		AttrsRep::KV { name, value }
			if name.to_str().unwrap() == meaning_val.to_str().unwrap()
				|| value.to_str().unwrap() == forty_two_val.to_str().unwrap() => {}

		_ => panic!("K/V attribute set should use optimised representation, but got {kv_attrs:?}"),
	}
}

#[test]
fn test_empty_attrs_iter() {
	let attrs = NixAttrs::construct(0, vec![], &[]).unwrap().unwrap();
	assert!(attrs.iter().next().is_none());
}

#[test]
fn test_kv_attrs_iter() {
	let name_val = Value::from("name");
	let value_val = Value::from("value");
	let meaning_val = Value::from("meaning");
	let forty_two_val = Value::Integer(42);

	let kv_attrs = NixAttrs::construct(
		2,
		vec![
			value_val,
			forty_two_val.clone(),
			name_val,
			meaning_val.clone(),
		],
		&[],
	)
	.expect("constructing K/V pair attrs should succeed")
	.unwrap();

	let mut iter = kv_attrs.iter().collect::<Vec<_>>().into_iter();
	let (k, v) = iter.next().unwrap();
	assert!(k == name_key());
	assert!(v.to_str().unwrap() == meaning_val.to_str().unwrap());
	let (k, v) = iter.next().unwrap();
	assert!(k == value_key());
	assert!(v.as_int().unwrap() == forty_two_val.as_int().unwrap());
	assert!(iter.next().is_none());
}

#[test]
fn test_map_attrs_iter() {
	let attrs = NixAttrs::construct(1, vec![Value::from("key"), Value::from("value")], &[])
		.expect("simple attr construction should succeed")
		.unwrap();

	let mut iter = attrs.iter().collect::<Vec<_>>().into_iter();
	let (k, v) = iter.next().unwrap();
	assert!(k == &NixString::from("key"));
	assert_eq!(v.to_str().unwrap(), B("value"));
	assert!(iter.next().is_none());
}

#[test]
fn dropping_deep_attribute_chains_uses_bounded_stack() {
	std::thread::Builder::new()
		.stack_size(64 * 1024)
		.spawn(|| {
			let mut attrs = NixAttrs::empty();
			for _ in 0..10_000 {
				attrs = NixAttrs::from_iter([("tail", Value::Attrs(attrs))]);
			}
			drop(attrs);
		})
		.unwrap()
		.join()
		.unwrap();
}

#[test]
fn cached_literals_validate_names_and_positions_before_reusing_layout() {
	let mut source = codemap::CodeMap::new();
	let span = source.add_file("attrs.nix".into(), "z a".into()).span;
	let spans = [span.subspan(0, 1), span.subspan(2, 3)];
	let cache = OnceCell::new();
	let make = |keys: [&str; 2], values: [i64; 2], spans: &[Span]| {
		NixAttrs::construct_with_positions(
			2,
			vec![
				keys[0].into(),
				values[0].into(),
				keys[1].into(),
				values[1].into(),
			],
			spans,
			Some(&cache),
		)
	};
	make(["z", "a"], [1, 2], &spans).unwrap().unwrap();
	let second = make(["z", "a"], [3, 4], &spans).unwrap().unwrap();
	assert_eq!(second.select("z").unwrap().as_int().unwrap(), 3);
	assert_eq!(second.select("a").unwrap().as_int().unwrap(), 4);
	assert_eq!(second.get_attr_pos("z"), Some(spans[0]));
	let merged = second.update(NixAttrs::from_iter([("extra", 0)]));
	assert_eq!(merged.get_attr_pos("z"), Some(spans[0]));
	assert_eq!(merged.get_attr_pos("a"), Some(spans[1]));
	assert!(matches!(
		make(["z", "z"], [5, 6], &spans),
		Err(ErrorKind::DuplicateDefinition { .. })
	));
	let swapped = [spans[1], spans[0]];
	let third = make(["z", "a"], [7, 8], &swapped).unwrap().unwrap();
	assert_eq!(third.get_attr_pos("z"), Some(swapped[0]));
	let omitted = NixAttrs::construct_with_positions(
		2,
		vec!["z".into(), 9.into(), Value::Null, 10.into()],
		&spans,
		Some(&cache),
	)
	.unwrap()
	.unwrap();
	assert_eq!(omitted.len(), 1);
	assert_eq!(omitted.select("z").unwrap().as_int().unwrap(), 9);
	let key = NixString::new_context_from(
		crate::value::NixContextElement::Plain("/nix/store/source".into()).into(),
		"z",
	);
	let contextual = NixAttrs::construct_with_positions(
		2,
		vec![key.into(), 11.into(), "a".into(), 12.into()],
		&spans,
		Some(&cache),
	)
	.unwrap()
	.unwrap();
	assert!(
		contextual
			.keys()
			.find(|key| key.as_bytes() == b"z")
			.unwrap()
			.has_context()
	);
}

#[test]
fn wide_binding_lookups_survive_shared_owned_iteration() {
	let attrs = NixAttrs::from_iter((0..128).map(|index| (format!("{index:03}"), index as i64)));
	assert_eq!(attrs.select("063").unwrap().as_int().unwrap(), 63);
	assert_eq!(
		attrs
			.clone()
			.into_iter()
			.map(|(_, value)| value.as_int().unwrap())
			.sum::<i64>(),
		8128
	);
	assert_eq!(attrs.select("127").unwrap().as_int().unwrap(), 127);
	assert!(attrs.select("absent").is_none());
}

#[test]
fn cached_indexes_follow_names_when_literal_input_order_changes() {
	let mut source = codemap::CodeMap::new();
	let span = source.add_file("attrs.nix".into(), "b d a c".into()).span;
	let spans = [
		span.subspan(0, 1),
		span.subspan(2, 3),
		span.subspan(4, 5),
		span.subspan(6, 7),
	];
	let cache = OnceCell::new();
	let make = |keys: [&str; 4], start: i64, spans: &[Span]| {
		let values = keys
			.into_iter()
			.enumerate()
			.flat_map(|(index, key)| [key.into(), (start + index as i64).into()])
			.collect();
		NixAttrs::construct_with_positions(4, values, spans, Some(&cache))
			.unwrap()
			.unwrap()
	};
	let first = make(["b", "d", "a", "c"], 1, &spans);
	assert_eq!(first.select("a").unwrap().as_int().unwrap(), 3);
	let second = make(["b", "d", "a", "c"], 5, &spans);
	assert_eq!(second.select("a").unwrap().as_int().unwrap(), 7);
	let reordered = [spans[2], spans[3], spans[0], spans[1]];
	let third = make(["a", "c", "b", "d"], 9, &reordered);
	assert_eq!(third.select("a").unwrap().as_int().unwrap(), 9);
	assert_eq!(third.select("b").unwrap().as_int().unwrap(), 11);
	let changed = make(["b", "d", "a", "x"], 13, &spans);
	assert_eq!(changed.select("x").unwrap().as_int().unwrap(), 16);
	assert!(changed.select("c").is_none());
}

#[test]
fn uneven_updates_match_right_biased_map_collection() {
	let wide = NixAttrs::from_iter(
		(0..256)
			.map(|index| (format!("{index:03}"), index as i64))
			.chain([("name".into(), 500), ("value".into(), 600)]),
	);
	let small = NixAttrs::from_iter([("000", -1), ("127", -2), ("999", -3)]);
	let kv = NixAttrs::from_kv(700.into(), 800.into());
	for (left, right) in [
		(wide.clone(), small.clone()),
		(small, wide.clone()),
		(wide.clone(), kv.clone()),
		(kv, wide),
	] {
		let expected: BTreeMap<_, _> = left
			.iter()
			.chain(right.iter())
			.map(|(key, value)| (key.to_str_lossy().into_owned(), value.as_int().unwrap()))
			.collect();
		let actual: BTreeMap<_, _> = left
			.update(right)
			.into_iter()
			.map(|(key, value)| (key.to_str_lossy().into_owned(), value.as_int().unwrap()))
			.collect();
		assert_eq!(actual, expected);
	}
}

#[test]
fn updates_preserve_binding_positions_across_merge_strategies() {
	let mut source = codemap::CodeMap::new();
	let span = source.add_file("attrs.nix".into(), "a b c d".into()).span;
	let make = |count: usize, shift: usize| {
		NixAttrs::from_iter_with_pos((0..count).map(|index| {
			(
				format!("a{:03}", index + shift).into(),
				(index as i64).into(),
				(index % 3 != 0).then_some(span.subspan(shift as u64, shift as u64 + 1)),
			)
		}))
	};
	let wide = make(128, 0);
	let small = make(3, 1);
	let equal = make(128, 1);
	let kv = NixAttrs::from_kv(7.into(), 8.into());
	for (left, right) in [
		(wide.clone(), small.clone()),
		(small, wide.clone()),
		(wide.clone(), equal),
		(wide.clone(), kv.clone()),
		(kv, wide),
	] {
		let expected = left
			.iter()
			.chain(right.iter())
			.map(|(key, _)| {
				let side = if right.contains(key.as_bstr()) {
					&right
				} else {
					&left
				};
				(key.clone(), side.get_attr_pos(key))
			})
			.collect::<BTreeMap<_, _>>();
		let merged = left.update(right);
		// A second merge also exercises positions already indexed by offset.
		let chained = merged.clone().update(NixAttrs::from_iter([("extra", 9)]));
		for (key, position) in expected {
			assert_eq!(merged.get_attr_pos(&key), position, "{key}");
			assert_eq!(chained.get_attr_pos(&key), position, "{key}");
		}
	}
}

#[test]
fn repeated_binding_lookups_agree_before_and_after_indexing() {
	let attrs = NixAttrs::from_iter((0..128).map(|i| (format!("a{i:03}"), i as i64)));
	for _ in 0..3 {
		assert_eq!(attrs.select("a000").unwrap().as_int().unwrap(), 0);
		assert!(attrs.select("a064x").is_none());
		assert_eq!(attrs.select("a064").unwrap().as_int().unwrap(), 64);
		assert_eq!(attrs.select("a127").unwrap().as_int().unwrap(), 127);
		assert!(attrs.select("a128").is_none());
	}
}

#[test]
fn positioned_duplicate_bindings_keep_last_value_and_last_present_span() {
	let mut source = codemap::CodeMap::new();
	let span = source.add_file("attrs.nix".into(), "a b".into()).span;
	let attrs = NixAttrs::from_iter_with_pos([
		("a".into(), 1.into(), Some(span.subspan(0, 1))),
		("a".into(), 2.into(), Some(span.subspan(2, 3))),
		("a".into(), 3.into(), None),
	]);
	assert_eq!(attrs.select("a").unwrap().as_int().unwrap(), 3);
	assert_eq!(attrs.get_attr_pos("a"), Some(span.subspan(2, 3)));
}

#[test]
fn owned_bindings_keep_the_last_duplicate() {
	let attrs = NixAttrs::from_iter([("z", 1), ("a", 2), ("z", 3), ("z", 4)]);
	assert_eq!(attrs.len(), 2);
	assert_eq!(attrs.select("z").unwrap().as_int().unwrap(), 4);
	assert_eq!(
		attrs
			.keys_sorted()
			.map(|key| key.to_str_lossy().into_owned())
			.collect::<Vec<_>>(),
		["a", "z"]
	);
}

#[test]
fn updates_preserve_right_values_with_shared_inputs() {
	let left = NixAttrs::from_iter([("a", 1), ("c", 3), ("e", 5)]);
	let right = NixAttrs::from_iter([("b", 2), ("c", 4), ("f", 6)]);
	let merged = left.clone().update(right.clone());
	assert_eq!(left.select("c").unwrap().as_int().unwrap(), 3);
	assert_eq!(merged.select("c").unwrap().as_int().unwrap(), 4);
	assert_eq!(merged.len(), 5);
	let intersection = left.intersect(&right);
	assert_eq!(intersection.len(), 1);
	assert_eq!(intersection.select("c").unwrap().as_int().unwrap(), 4);
}

#[test]
fn attribute_iterators_track_remaining_length() {
	for attrs in [
		NixAttrs::from_kv(1.into(), 2.into()),
		NixAttrs::from_iter([("a", 1), ("b", 2)]),
	] {
		let mut keys = attrs.keys();
		let mut values = attrs.iter();
		for expected in (0..=2).rev() {
			assert_eq!(keys.len(), expected);
			assert_eq!(values.len(), expected);
			assert_eq!(keys.size_hint(), (expected, Some(expected)));
			assert_eq!(values.size_hint(), (expected, Some(expected)));
			keys.next();
			values.next();
		}
	}
}

#[test]
fn layered_updates_match_flat_merges() {
	let entries = |names: &[usize], value: i64| {
		NixAttrs::from_iter(names.iter().map(|name| (format!("a{name:03}"), value)))
	};
	let wide = entries(&(0..100).collect::<Vec<_>>(), 0);
	let layers = [
		entries(&[0, 50, 150], 1),
		entries(&[50, 99, 200], 2),
		NixAttrs::from_kv(3.into(), 4.into()),
		entries(&(100..130).collect::<Vec<_>>(), 5),
	];
	let (mut layered, mut flat) = (wide.clone(), wide);
	for layer in layers {
		layered = layered.update(layer.clone());
		flat = flat.update_flat(layer);
		let actual: Vec<_> = layered
			.iter()
			.map(|(k, v)| (k.clone(), v.as_int().unwrap()))
			.collect();
		let expected: Vec<_> = flat
			.iter()
			.map(|(k, v)| (k.clone(), v.as_int().unwrap()))
			.collect();
		assert_eq!(actual, expected);
		assert_eq!(layered.len(), flat.len());
		assert_eq!(layered.keys().len(), flat.len());
		assert!(layered.keys().eq(flat.keys()));
		for (key, value) in &expected {
			assert_eq!(layered.select(key).unwrap().as_int().unwrap(), *value);
		}
		assert!(layered.select("missing").is_none());
		let owned: Vec<_> = layered.clone().into_iter().map(|(k, _)| k).collect();
		assert!(owned.iter().eq(flat.keys()));
	}
	assert!(matches!(
		entries(&(0..100).collect::<Vec<_>>(), 0)
			.update(entries(&[1], 1))
			.0
			.as_ref(),
		AttrsRep::Layered { .. }
	));
	// A layered right operand is flattened before merging.
	let both = entries(&[0, 1], 7).update(layered.clone());
	assert_eq!(both.len(), layered.len());
	assert_eq!(both.select("a000").unwrap().as_int().unwrap(), 1);
}

/// A span of `len` bytes from `start` in a source of 2,000 bytes.
fn spans_of_a_long_source() -> impl Fn(u64, u64) -> Span {
	let mut source = CodeMap::new();
	let span = source.add_file("attrs.nix".into(), " ".repeat(2000)).span;
	move |start, len| span.subspan(start, start + len)
}

fn positioned(bindings: &[(&str, Option<Span>)]) -> NixAttrs {
	NixAttrs::from_iter_with_pos(
		bindings
			.iter()
			.map(|(name, span)| ((*name).into(), 0.into(), *span)),
	)
}

#[test]
#[cfg(target_pointer_width = "64")]
fn positions_do_not_enlarge_sets() {
	assert_eq!(size_of::<PackedSpan>(), 5);
	assert!(size_of::<Option<SetPositions>>() <= 24);
	assert!(size_of::<AttrsRep>() <= 48);
}

#[test]
fn positions_of_any_length_survive_every_derived_set() {
	let at = spans_of_a_long_source();
	let names = ["a", "b", "c", "d", "e", "f"];
	let lengths = [Some(0), Some(1), Some(254), None, Some(255), Some(1000)];
	// Each prefix ends in a longer position; the last two cannot be packed.
	for count in 1..=names.len() {
		let bindings: Vec<_> = names[..count]
			.iter()
			.zip(lengths)
			.enumerate()
			.map(|(index, (name, len))| (*name, len.map(|len| at(index as u64 * 7, len))))
			.collect();
		let set = positioned(&bindings);
		assert_eq!(
			matches!(set.0.positions(), Some(SetPositions::Wide(_))),
			count > 4
		);
		let other = positioned(&[("Z", Some(at(1500, 3))), ("z", None)]);
		let same = NixAttrs::from_iter(names.map(|name| (name, 1)));
		for derived in [
			set.clone(),
			set.clone().update_flat(other.clone()),
			other.clone().update_flat(set.clone()),
			other
				.update_flat(set.clone())
				.update_flat(NixAttrs::from_kv(1.into(), 2.into())),
			set.filter_names(|_| true),
			same.intersect(&set),
		] {
			for (name, span) in &bindings {
				assert_eq!(derived.get_attr_pos(*name), *span, "{name} of {count}");
			}
		}
	}
}

#[test]
fn positions_pack_again_once_the_long_one_is_overridden() {
	let at = spans_of_a_long_source();
	let long = positioned(&[("a", Some(at(0, 300))), ("b", Some(at(400, 1)))]);
	let short = positioned(&[("a", Some(at(500, 1))), ("c", None)]);
	let merged = long.clone().update_flat(short.clone());
	assert!(matches!(
		merged.0.positions(),
		Some(SetPositions::Packed(_))
	));
	assert_eq!(merged.get_attr_pos("a"), Some(at(500, 1)));
	assert_eq!(merged.get_attr_pos("b"), Some(at(400, 1)));
	assert_eq!(merged.get_attr_pos("c"), None);
	let reversed = short.update_flat(long);
	assert!(matches!(
		reversed.0.positions(),
		Some(SetPositions::Wide(_))
	));
	assert_eq!(reversed.get_attr_pos("a"), Some(at(0, 300)));
	assert_eq!(reversed.get_attr_pos("c"), None);
}

#[test]
fn packed_positions_reach_files_in_any_order() {
	let mut source = CodeMap::new();
	let files: Vec<_> = (0..3)
		.map(|index| {
			source
				.add_file(format!("{index}.nix"), " ".repeat(100))
				.span
		})
		.collect();
	let mut merged = NixAttrs::from_iter([("none", 0)]);
	for index in [2, 0, 1] {
		let name = index.to_string();
		merged = merged.update_flat(positioned(&[(&name, Some(files[index].subspan(90, 100)))]));
	}
	for (index, file) in files.iter().enumerate() {
		let name = index.to_string();
		assert_eq!(
			merged.get_attr_pos(name.as_str()),
			Some(file.subspan(90, 100))
		);
	}
	assert_eq!(merged.get_attr_pos("none"), None);
}

#[test]
fn an_absent_position_on_the_right_hides_the_left_one() {
	let at = spans_of_a_long_source();
	let left = positioned(&[("a", Some(at(0, 1))), ("b", Some(at(2, 1)))]);
	let right = NixAttrs::from_iter([("a", 1)]);
	let merged = left.clone().update_flat(right.clone());
	assert_eq!(merged.get_attr_pos("a"), None);
	assert_eq!(merged.get_attr_pos("b"), Some(at(2, 1)));
	// The right operand covers every name, and has no positions at all.
	let covered = left.update_flat(NixAttrs::from_iter([("a", 1), ("b", 2)]));
	assert!(covered.0.positions().is_none());

	let names: Vec<_> = (0..32).map(|index| format!("a{index:02}")).collect();
	let wide: Vec<_> = names
		.iter()
		.map(|name| (name.as_str(), Some(at(4, 1))))
		.collect();
	let layered = positioned(&wide).update(NixAttrs::from_iter([("a03", 1)]));
	assert!(matches!(layered.0.as_ref(), AttrsRep::Layered { .. }));
	for set in [layered.clone(), layered.flatten()] {
		assert_eq!(set.get_attr_pos("a03"), None);
		assert_eq!(set.get_attr_pos("a04"), Some(at(4, 1)));
	}
}

#[test]
fn updates_that_add_no_names_share_positions_and_indexes() {
	let at = spans_of_a_long_source();
	let names: Vec<_> = (0..8).map(|index| format!("a{index}")).collect();
	let make = |count: usize, start: u64| {
		NixAttrs::from_iter_with_pos(names[..count].iter().enumerate().map(|(index, name)| {
			(
				name.as_str().into(),
				(start as i64).into(),
				Some(at(start + index as u64, 1)),
			)
		}))
	};
	let names_of = |set: &NixAttrs| match set.0.as_ref() {
		AttrsRep::Map { names, .. } => names.clone(),
		_ => panic!("a flat set"),
	};
	let index_of = |set: &NixAttrs| {
		for _ in 0..5 {
			assert!(set.select("a1").is_some());
		}
		assert!(names_of(set).index.get().is_some());
		names_of(set)
	};

	let (left, right) = (make(4, 0), make(8, 100));
	let index = index_of(&right);
	let covered = left.update(right.clone());
	assert!(!covered.ptr_eq(&right));
	assert!(Rc::ptr_eq(&names_of(&covered), &index));
	let (Some(SetPositions::Packed(ours)), Some(SetPositions::Packed(theirs))) =
		(covered.0.positions(), right.0.positions())
	else {
		panic!("positions of single bytes should be packed");
	};
	assert!(Rc::ptr_eq(ours, theirs));

	let (left, right) = (make(8, 0), make(4, 100));
	let index = index_of(&left);
	let overridden = left.update(right);
	assert!(Rc::ptr_eq(&names_of(&overridden), &index));
	for (offset, name) in names.iter().enumerate() {
		let start = if offset < 4 { 100 } else { 0 };
		let name = name.as_str();
		assert_eq!(
			overridden.select(name).unwrap().as_int().unwrap(),
			start as i64
		);
		assert_eq!(
			overridden.get_attr_pos(name),
			Some(at(start + offset as u64, 1))
		);
	}
}

#[test]
fn literals_that_miss_the_cached_layout_keep_their_positions() {
	let at = spans_of_a_long_source();
	let spans = [at(10, 1), at(20, 300), at(30, 1)];
	let cache = OnceCell::new();
	let make = |keys: [Value; 3], spans: &[Span], cache| {
		let values = keys.into_iter().flat_map(|key| [key, 0.into()]).collect();
		NixAttrs::construct_with_positions(3, values, spans, cache)
			.unwrap()
			.unwrap()
	};
	make(["z".into(), "y".into(), "x".into()], &spans, Some(&cache));
	// Dynamic names differ between sets from one literal.
	for cache in [Some(&cache), None] {
		let other = make(["c".into(), "b".into(), "a".into()], &spans, cache);
		assert!(matches!(other.0.positions(), Some(SetPositions::Wide(_))));
		for (name, span) in ["c", "b", "a"].into_iter().zip(spans) {
			assert_eq!(other.get_attr_pos(name), Some(span));
		}
		let omitted = make(["c".into(), Value::Null, "a".into()], &spans, cache);
		assert!(matches!(
			omitted.0.positions(),
			Some(SetPositions::Packed(_))
		));
		assert_eq!(omitted.get_attr_pos("c"), Some(spans[0]));
		assert_eq!(omitted.get_attr_pos("a"), Some(spans[2]));
		// Only the last names have positions when there are fewer than names.
		let partial = make(["c".into(), "b".into(), "a".into()], &spans[..1], cache);
		assert_eq!(partial.get_attr_pos("a"), Some(spans[0]));
		assert_eq!(partial.get_attr_pos("b"), None);
	}
}

#[test]
fn repeated_merges_move_or_copy_each_value_once() {
	// Every probe is owned by the sets it is in, so its count shows leaks and
	// double releases.
	let probe = NixAttrs::from_iter([("probe", 1i64)]);
	let owners = || Rc::strong_count(&probe.0);
	let make = |step: usize, count: usize| {
		NixAttrs::from_iter(
			(0..count).map(|index| (format!("m{:03}", index * step), Value::attrs(probe.clone()))),
		)
	};
	let shapes = [(1, 1), (1, 9), (2, 9), (3, 5), (7, 12), (1, 80), (5, 70)];
	for (left_shape, right_shape) in shapes
		.iter()
		.flat_map(|left| shapes.iter().map(move |right| (left, right)))
	{
		// The first merge of two lists of names finds the order, and the later
		// ones reuse it, with operands to move from and to copy from.
		for shared in [(false, false), (false, true), (true, false), (true, true)] {
			let (left, right) = (
				make(left_shape.0, left_shape.1),
				make(right_shape.0, right_shape.1),
			);
			let expected: std::collections::BTreeSet<_> =
				left.keys().chain(right.keys()).cloned().collect();
			let _left = shared.0.then(|| left.clone());
			let _right = shared.1.then(|| right.clone());
			let kept = [(&_left, left_shape.1), (&_right, right_shape.1)]
				.iter()
				.filter_map(|(set, len)| set.is_some().then_some(*len))
				.sum::<usize>();
			let merged = left.update_flat(right);
			assert!(merged.keys().eq(expected.iter()));
			assert_eq!(owners(), 1 + kept + expected.len());
			drop(merged);
			assert_eq!(owners(), 1 + kept);
		}
		assert_eq!(owners(), 1);
	}
}
