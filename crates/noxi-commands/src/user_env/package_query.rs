//! Read package fields in the order used by CppNix PackageInfo.
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use nix_compat::store_path::{StorePath, store_dir_with_slash};
use noxi_eval::CoercionKind;
use noxi_eval::builtin_macros::builtins;
use noxi_eval::generators::{self, GenCo};
use noxi_eval::{AddContext, Error, ErrorKind, NixAttrs, NixContextElement, SourceCode, Value};

#[derive(Clone, Copy)]
pub(crate) enum Metadata {
	None,
	Description,
	All,
}

#[derive(Clone, Copy)]
pub(crate) struct Fields {
	pub paths: bool,
	pub out_path: bool,
	pub drv_path: bool,
	pub meta: Metadata,
	pub install: bool,
}

#[derive(Clone)]
pub(super) struct Query {
	pub fields: Fields,
	pub source: SourceCode,
	pub diagnostics: Rc<RefCell<Diagnostics>>,
}

#[derive(Default)]
pub(super) struct Diagnostics {
	pub query: Option<Error>,
	pub install: BTreeMap<String, Error>,
}

#[builtins(state = "Query")]
pub(super) mod builtins {
	use super::*;
	use noxi_eval::generators::Gen;

	/// The discovery expression supplies (attribute path, derivation) pairs.
	#[builtin("package_query")]
	async fn package_query(state: Query, co: GenCo, items: Value) -> Result<Value, ErrorKind> {
		match state.read(&co, items).await {
			Ok(value) => Ok(value),
			Err(error) => {
				let span = generators::request_span(&co).await;
				state.diagnostics.borrow_mut().query = Some(Error::new(error, span, state.source));
				Ok(Value::Null)
			}
		}
	}
}

impl Query {
	async fn read(&self, co: &GenCo, items: Value) -> Result<Value, ErrorKind> {
		if matches!(items, Value::Null) {
			return Err(ErrorKind::EvalError(
				"expression does not evaluate to a derivation (or a set or list of those)".into(),
			));
		}
		let mut packages = Vec::new();
		for item in items.to_list()? {
			let pair = force(co, item).await?.to_list()?;
			let [path, attrs] = pair.iter().as_slice() else {
				return Err(ErrorKind::EvalError(
					"expected a package discovery pair".into(),
				));
			};
			let path = force(co, path.clone()).await?;
			let attrs = force(co, attrs.clone()).await?.to_attrs()?;
			let name = read_string(
				co,
				&attrs,
				"name",
				None,
				false,
				"while evaluating the 'name' attribute of a derivation",
			)
			.await?;
			packages.push((name, path, attrs));
		}
		if !self.fields.install {
			packages.sort_by(|a, b| {
				a.0.bytes()
					.map(|c| c.to_ascii_uppercase())
					.cmp(b.0.bytes().map(|c| c.to_ascii_uppercase()))
			});
		}
		let mut result = Vec::with_capacity(packages.len());
		for (name, path, attrs) in packages {
			let info = self.read_package(co, &name, path, &attrs).await;
			let info = if self.fields.install {
				info?
			} else {
				info.trace(
					None,
					format!("while querying the derivation named '{name}'"),
				)?
			};
			result.push(info);
		}
		Ok(Value::List(result.into()))
	}

	async fn read_package(
		&self,
		co: &GenCo,
		name: &str,
		attr_path: Value,
		attrs: &NixAttrs,
	) -> Result<Value, ErrorKind> {
		let fields = self.fields;
		let system = read_string(
			co,
			attrs,
			"system",
			Some("unknown"),
			true,
			"while evaluating the 'system' attribute of a derivation",
		)
		.await?;
		let output_name = read_string(
			co,
			attrs,
			"outputName",
			Some(""),
			false,
			"while evaluating the output name of a derivation",
		)
		.await?;
		let dummy = format!(
			"{}00000000000000000000000000000000-query-placeholder",
			store_dir_with_slash()
		);
		let out_path = if fields.out_path || fields.install {
			read_out_path(co, attrs).await?
		} else {
			dummy.clone()
		};
		let mut outputs = BTreeMap::new();
		if let Some(output_names) = attrs.select("outputs") {
			let output_names = force(co, output_names.clone()).await?.to_list().trace(
				attrs.get_attr_pos("outputs"),
				"while evaluating the 'outputs' attribute of a derivation",
			)?;
			for name in output_names {
				let name = contextless(force(co, name).await?).trace(
					attrs.get_attr_pos("outputs"),
					"while evaluating the name of an output of a derivation",
				)?;
				if fields.paths {
					if let Some(output) = attrs.select(name.as_str()) {
						let output = force(co, output.clone()).await?.to_attrs().trace(
							attrs.get_attr_pos("outputs"),
							"while evaluating an output of a derivation",
						)?;
						if output.select("outPath").is_some() {
							outputs.insert(name, read_out_path(co, &output).await?);
						}
					}
				} else {
					outputs.insert(name, dummy.clone());
				}
			}
		} else {
			let path = if fields.paths {
				read_out_path(co, attrs).await?
			} else {
				dummy
			};
			outputs.insert("out".into(), path);
		}
		let drv_path = if fields.drv_path && attrs.select("drvPath").is_some() {
			Value::from(
				read_store_path(
					co,
					attrs,
					"drvPath",
					true,
					"while evaluating the 'drvPath' attribute of a derivation",
				)
				.await?,
			)
		} else {
			Value::Null
		};
		let meta = read_metadata(co, attrs, fields.meta, fields.install).await?;
		let mut install = BTreeMap::new();
		if fields.install {
			match install_outputs(co, attrs, &output_name, &outputs, &meta).await {
				Ok(outputs) => install = outputs,
				Err(error) => {
					let span = generators::request_span(co).await;
					let error = Error::new(error, span, self.source.clone());
					let path = attr_path.to_contextful_str()?.as_bstr().to_string();
					self.diagnostics.borrow_mut().install.insert(path, error);
				}
			}
		}
		Ok(Value::attrs(NixAttrs::from_iter([
			("attrPath", attr_path),
			("name", Value::from(name)),
			("system", Value::from(system)),
			("outputName", Value::from(output_name)),
			("drvPath", drv_path),
			("outPath", Value::from(out_path)),
			("outputs", paths_value(outputs)),
			("install", paths_value(install)),
			("meta", Value::attrs(meta)),
		])))
	}
}

fn paths_value(paths: BTreeMap<String, String>) -> Value {
	Value::attrs(NixAttrs::from_iter(
		paths
			.into_iter()
			.map(|(name, path)| (name, Value::from(path))),
	))
}

async fn force(co: &GenCo, value: Value) -> Result<Value, ErrorKind> {
	match generators::request_force(co, value).await {
		Value::Catchable(error) => Err(ErrorKind::CatchableError(*error)),
		value => Ok(value),
	}
}

fn contextless(value: Value) -> Result<String, ErrorKind> {
	let string = value.to_contextful_str()?;
	if let Some(dependency) = string
		.iter_context()
		.flat_map(|context| context.iter())
		.map(|element| match element {
			NixContextElement::Plain(path) => path.clone(),
			NixContextElement::Derivation(path) => format!("{path} (deep)"),
			NixContextElement::Single { derivation, name } => format!("{derivation}^{name}"),
		})
		.min()
	{
		return Err(ErrorKind::EvalError(format!(
			"the string '{}' is not allowed to refer to a store path (such as '{dependency}')",
			string.as_bstr()
		)));
	}
	Ok(string.as_bstr().to_string())
}

async fn read_string(
	co: &GenCo,
	attrs: &NixAttrs,
	name: &str,
	default: Option<&str>,
	positioned: bool,
	context: &str,
) -> Result<String, ErrorKind> {
	let Some(value) = attrs.select(name) else {
		return default
			.map(str::to_owned)
			.ok_or_else(|| ErrorKind::EvalError("derivation name missing".into()));
	};
	contextless(force(co, value.clone()).await?).trace(
		if positioned {
			attrs.get_attr_pos(name)
		} else {
			None
		},
		context,
	)
}

async fn read_store_path(
	co: &GenCo,
	attrs: &NixAttrs,
	name: &str,
	drv: bool,
	context: &str,
) -> Result<String, ErrorKind> {
	let value = attrs.select(name).ok_or_else(|| {
		ErrorKind::EvalError(format!("derivation does not have attribute '{name}'"))
	})?;
	let span = attrs.get_attr_pos(name);
	let position = match span {
		Some(span) => span,
		None => generators::request_span(co).await,
	};
	let string = value
		.clone()
		.coerce_to_string_(
			co,
			CoercionKind {
				strong: false,
				import_paths: false,
			},
			position,
		)
		.await
		.trace(span, context)?;
	let path = string.to_contextful_str()?.as_bstr().to_string();
	let parsed = StorePath::from_absolute_path(path.as_bytes())
		.map_err(|_| ErrorKind::EvalError(format!("path '{path}' is not in the Nix store")))
		.trace(span, context)?;
	if drv && !parsed.name().ends_with(".drv") {
		return Err(ErrorKind::EvalError(format!(
			"store path '{parsed}' is not a valid derivation path"
		)))
		.trace(span, context);
	}
	Ok(path)
}

async fn read_out_path(co: &GenCo, attrs: &NixAttrs) -> Result<String, ErrorKind> {
	read_store_path(
		co,
		attrs,
		"outPath",
		false,
		"while evaluating the output path of a derivation",
	)
	.await
}

async fn read_metadata(
	co: &GenCo,
	attrs: &NixAttrs,
	mode: Metadata,
	install: bool,
) -> Result<NixAttrs, ErrorKind> {
	if matches!(mode, Metadata::None) {
		return Ok(NixAttrs::empty());
	}
	let Some(meta) = attrs.select("meta") else {
		return Ok(NixAttrs::empty());
	};
	let meta = force(co, meta.clone()).await?.to_attrs().trace(
		attrs.get_attr_pos("meta"),
		"while evaluating the 'meta' attribute of a derivation",
	)?;
	let mut selected = Vec::new();
	for (name, value) in meta.iter_sorted() {
		if matches!(mode, Metadata::Description) && name.as_bytes() != b"description" {
			continue;
		}
		if valid_metadata(co, value.clone()).await? {
			selected.push((name.clone(), value.clone()));
		} else if !install && matches!(mode, Metadata::All) {
			selected.push((name.clone(), Value::Null));
		}
	}
	Ok(NixAttrs::from_iter(selected))
}

/// PackageInfo accepts simple values, lists and sets without an outPath.
/// A recursive set may contain itself without any of its thunks blackholing.
async fn valid_metadata(co: &GenCo, value: Value) -> Result<bool, ErrorKind> {
	let budget = generators::request_recursion_budget(co).await;
	let mut pending = vec![(value, 0, None)];
	while let Some((value, depth, parent_span)) = pending.pop() {
		let declared = match &value {
			Value::Thunk(thunk) => thunk.determining_span(),
			_ => None,
		}
		.or(parent_span);
		if depth >= budget {
			let span = match declared {
				Some(span) => span,
				None => generators::request_span(co).await,
			};
			return Err(ErrorKind::At {
				message: "stack overflow; max-call-depth exceeded".into(),
				span,
			});
		}
		match force(co, value).await? {
			Value::Integer(_) | Value::Float(_) | Value::Bool(_) | Value::String(_) => {}
			Value::List(list) => pending.extend(
				list.iter()
					.rev()
					.map(|value| (value.clone(), depth + 1, declared)),
			),
			Value::Attrs(attrs) if attrs.select("outPath").is_none() => {
				let members: Vec<_> = attrs
					.iter_sorted()
					.map(|(_, value)| value.clone())
					.collect();
				pending.extend(
					members
						.into_iter()
						.rev()
						.map(|value| (value, depth + 1, declared)),
				);
			}
			_ => return Ok(false),
		}
	}
	Ok(true)
}

async fn install_outputs(
	co: &GenCo,
	attrs: &NixAttrs,
	output_name: &str,
	outputs: &BTreeMap<String, String>,
	meta: &NixAttrs,
) -> Result<BTreeMap<String, String>, ErrorKind> {
	if let Some(value) = attrs.select("outputSpecified") {
		let value = force(co, value.clone()).await?;
		let span = attrs.get_attr_pos("outputSpecified");
		let specified = match value {
			Value::Bool(specified) => Ok(specified),
			value => {
				let message = format!(
					"expected a Boolean but found {}: {value}",
					noxi_eval::diagnostics::show_type(&value)
				);
				Err(match span {
					Some(span) => ErrorKind::At { message, span },
					None => ErrorKind::EvalError(message),
				})
			}
		}
		.trace(
			span,
			"while evaluating the 'outputSpecified' attribute of a derivation",
		)?;
		if specified {
			let path = outputs.get(output_name).ok_or_else(|| {
				ErrorKind::EvalError(format!("derivation does not have output '{output_name}'"))
			})?;
			return Ok(BTreeMap::from([(output_name.to_owned(), path.clone())]));
		}
	}
	let Some(selected) = meta.select("outputsToInstall") else {
		return Ok(outputs.clone());
	};
	let bad = || ErrorKind::EvalError("this derivation has bad 'meta.outputsToInstall'".into());
	let mut install = BTreeMap::new();
	for item in force(co, selected.clone())
		.await?
		.to_list()
		.map_err(|_| bad())?
	{
		let name = force(co, item)
			.await?
			.to_contextful_str()
			.map_err(|_| bad())?
			.as_bstr()
			.to_string();
		install.insert(name.clone(), outputs.get(&name).ok_or_else(bad)?.clone());
	}
	Ok(install)
}
