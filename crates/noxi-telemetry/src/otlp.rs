//! The part of OTLP noxi needs, as one message tree that encodes both as
//! binary and as JSON protobuf.

use serde_json::{Map, Value as Json};

pub(crate) enum Val {
	/// An enum or `uint32`.
	Uint(u64),
	Int64(i64),
	Bool(bool),
	Fixed64(u64),
	Sfixed64(i64),
	Double(f64),
	Str(String),
	/// A trace or span id: bytes, written in hex in JSON.
	Id(Vec<u8>),
	Msg(Msg),
	/// A repeated field.
	List(Vec<Val>),
	PackedFixed64(Vec<u64>),
	PackedDouble(Vec<f64>),
}

/// Fields by their protobuf number and JSON name.
#[derive(Default)]
pub(crate) struct Msg(Vec<(u32, &'static str, Val)>);

impl Msg {
	pub fn new() -> Self {
		Self::default()
	}

	pub fn with(mut self, number: u32, name: &'static str, value: Val) -> Self {
		self.0.push((number, name, value));
		self
	}

	pub fn protobuf(&self) -> Vec<u8> {
		let mut out = Vec::new();
		for (number, _, value) in &self.0 {
			field(&mut out, *number, value);
		}
		out
	}

	pub fn json(&self) -> Json {
		Json::Object(
			self.0
				.iter()
				.map(|(_, name, value)| ((*name).to_owned(), json(value)))
				.collect::<Map<_, _>>(),
		)
	}
}

fn varint(out: &mut Vec<u8>, mut value: u64) {
	while value >= 0x80 {
		out.push(value as u8 | 0x80);
		value >>= 7;
	}
	out.push(value as u8);
}

fn tag(out: &mut Vec<u8>, number: u32, wire: u64) {
	varint(out, u64::from(number) << 3 | wire);
}

fn bytes(out: &mut Vec<u8>, number: u32, value: &[u8]) {
	tag(out, number, 2);
	varint(out, value.len() as u64);
	out.extend_from_slice(value);
}

fn field(out: &mut Vec<u8>, number: u32, value: &Val) {
	match value {
		Val::Uint(value) => {
			tag(out, number, 0);
			varint(out, *value);
		}
		Val::Int64(value) => {
			tag(out, number, 0);
			varint(out, *value as u64);
		}
		Val::Bool(value) => {
			tag(out, number, 0);
			varint(out, u64::from(*value));
		}
		Val::Fixed64(value) => {
			tag(out, number, 1);
			out.extend_from_slice(&value.to_le_bytes());
		}
		Val::Sfixed64(value) => {
			tag(out, number, 1);
			out.extend_from_slice(&value.to_le_bytes());
		}
		Val::Double(value) => {
			tag(out, number, 1);
			out.extend_from_slice(&value.to_le_bytes());
		}
		Val::Str(value) => bytes(out, number, value.as_bytes()),
		Val::Id(value) => bytes(out, number, value),
		Val::Msg(value) => bytes(out, number, &value.protobuf()),
		Val::List(values) => values.iter().for_each(|value| field(out, number, value)),
		Val::PackedFixed64(values) => {
			let packed: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
			bytes(out, number, &packed);
		}
		Val::PackedDouble(values) => {
			let packed: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
			bytes(out, number, &packed);
		}
	}
}

fn json(value: &Val) -> Json {
	match value {
		Val::Uint(value) => (*value).into(),
		// 64-bit integers are strings in protobuf's JSON mapping.
		Val::Int64(value) | Val::Sfixed64(value) => value.to_string().into(),
		Val::Fixed64(value) => value.to_string().into(),
		Val::Bool(value) => (*value).into(),
		Val::Double(value) => (*value).into(),
		Val::Str(value) => value.clone().into(),
		Val::Id(value) => value
			.iter()
			.map(|byte| format!("{byte:02x}"))
			.collect::<String>()
			.into(),
		Val::Msg(value) => value.json(),
		Val::List(values) => values.iter().map(json).collect(),
		Val::PackedFixed64(values) => values.iter().map(|v| Json::from(v.to_string())).collect(),
		Val::PackedDouble(values) => values.iter().copied().map(Json::from).collect(),
	}
}

/// An attribute or log value.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Any {
	Str(String),
	Bool(bool),
	Int(i64),
}

impl Any {
	fn msg(&self) -> Msg {
		match self {
			Self::Str(value) => Msg::new().with(1, "stringValue", Val::Str(value.clone())),
			Self::Bool(value) => Msg::new().with(2, "boolValue", Val::Bool(*value)),
			Self::Int(value) => Msg::new().with(3, "intValue", Val::Int64(*value)),
		}
	}
}

pub(crate) type Attributes = Vec<(String, Any)>;

pub(crate) fn key_values(attributes: &[(String, Any)]) -> Val {
	Val::List(
		attributes
			.iter()
			.map(|(key, value)| {
				Val::Msg(Msg::new().with(1, "key", Val::Str(key.clone())).with(
					2,
					"value",
					Val::Msg(value.msg()),
				))
			})
			.collect(),
	)
}

/// The envelope every signal shares: one resource and one scope.
pub(crate) fn request(
	signal: [&'static str; 3],
	resource: &[(String, Any)],
	items: Vec<Val>,
) -> Msg {
	let [resources, scopes, list] = signal;
	let scope = Msg::new()
		.with(1, "name", Val::Str("noxi".to_owned()))
		.with(2, "version", Val::Str(env!("CARGO_PKG_VERSION").to_owned()));
	let scoped = Msg::new()
		.with(1, "scope", Val::Msg(scope))
		.with(2, list, Val::List(items));
	let resourced = Msg::new()
		.with(
			1,
			"resource",
			Val::Msg(Msg::new().with(1, "attributes", key_values(resource))),
		)
		.with(2, scopes, Val::List(vec![Val::Msg(scoped)]));
	Msg::new().with(1, resources, Val::List(vec![Val::Msg(resourced)]))
}

pub(crate) const TRACES: [&str; 3] = ["resourceSpans", "scopeSpans", "spans"];
pub(crate) const METRICS: [&str; 3] = ["resourceMetrics", "scopeMetrics", "metrics"];
pub(crate) const LOGS: [&str; 3] = ["resourceLogs", "scopeLogs", "logRecords"];

/// A delta, monotonic integer sum of `(attributes, start, end, value)`.
pub(crate) fn sum(name: &str, points: Vec<(Attributes, u64, u64, i64)>) -> Val {
	let points = points
		.into_iter()
		.map(|(attributes, start, end, value)| {
			Val::Msg(
				Msg::new()
					.with(7, "attributes", key_values(&attributes))
					.with(2, "startTimeUnixNano", Val::Fixed64(start))
					.with(3, "timeUnixNano", Val::Fixed64(end))
					.with(6, "asInt", Val::Sfixed64(value)),
			)
		})
		.collect();
	let sum = Msg::new()
		.with(1, "dataPoints", Val::List(points))
		.with(2, "aggregationTemporality", Val::Uint(1))
		.with(3, "isMonotonic", Val::Bool(true));
	Val::Msg(
		Msg::new()
			.with(1, "name", Val::Str(name.to_owned()))
			.with(7, "sum", Val::Msg(sum)),
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn encodes_the_protobuf_wire_format() {
		let message = Msg::new()
			.with(1, "key", Val::Str("a".into()))
			.with(3, "intValue", Val::Int64(300))
			.with(7, "start", Val::Fixed64(1));
		assert_eq!(
			message.protobuf(),
			[0x0a, 1, b'a', 0x18, 0xac, 2, 0x39, 1, 0, 0, 0, 0, 0, 0, 0]
		);
		assert_eq!(
			message.json(),
			serde_json::json!({"key": "a", "intValue": "300", "start": "1"})
		);
	}
}
