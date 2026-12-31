use std::collections::BTreeSet;
use std::rc::Rc;

use bstr::ByteSlice;
use nix_compat::nixcpp::store_reference::{StoreReference, Variant};
use nix_compat::store_path::StorePath;
use noxi_eval::builtin_macros::builtins;
use noxi_eval::generators::{self, Gen, GenCo};
use noxi_eval::{AddContext, ErrorKind, NixContextElement, NixString, Trace, Value};
use noxi_store::binary_cache::BinaryCache;
use noxi_store::closure::{copy_closure, make_content_addressed};

use crate::EvaluatorStore;
use crate::fetch::builtins::{string, string_no_context};

fn error(message: impl ToString) -> ErrorKind {
	ErrorKind::EvalError(message.to_string())
}

async fn path(co: &GenCo, value: Value, trace: Trace) -> Result<StorePath, ErrorKind> {
	let value = string(co, value)
		.await
		.map_err(|err| err.trace(trace.span, trace.hint))?;
	StorePath::from_absolute_path(value.as_bytes()).map_err(error)
}

#[builtins(state = "Rc<EvaluatorStore>")]
pub(crate) mod closure_builtins {
	use super::*;

	#[builtin("fetchClosure")]
	async fn fetch_closure(
		state: Rc<EvaluatorStore>,
		co: GenCo,
		value: Value,
	) -> Result<Value, ErrorKind> {
		noxi_eval::ambient::effect("fetch");
		let store = state;
		let attrs = value.to_attrs().map_err(|err| {
			err.trace(
				None,
				"while evaluating the argument passed to builtins.fetchClosure",
			)
		})?;
		let mut from_path = None;
		let mut from_store = None;
		let mut to_path = None;
		let mut input_addressed = false;
		for (name, value) in attrs.iter_sorted() {
			let name = name.to_str()?;
			let trace = Trace::new(
				None,
				format!("while evaluating the attribute '{name}' passed to builtins.fetchClosure"),
			);
			let value = value.clone();
			match name {
				"fromPath" => from_path = Some(path(&co, value, trace).await?),
				"toPath" => {
					let value = generators::request_force(&co, value).await;
					let expected = if matches!(&value, Value::String(text) if text.as_bytes().is_empty())
					{
						None
					} else {
						Some(path(&co, value, trace).await?)
					};
					to_path = Some(expected);
				}
				"fromStore" => from_store = Some(string_no_context(&co, value, trace).await?),
				"inputAddressed" => {
					let value = generators::request_force(&co, value).await;
					if let Value::Catchable(kind) = value {
						return Err(ErrorKind::CatchableError(*kind));
					}
					input_addressed = value
						.as_bool()
						.map_err(|err| err.trace(trace.span, trace.hint))?;
				}
				_ => {
					return Err(error(format!(
						"attribute '{name}' isn't supported in call to 'fetchClosure'"
					)));
				}
			}
		}
		let missing = |name| {
			error(format!(
				"attribute '{name}' is missing in call to 'fetchClosure'"
			))
		};
		let from_path = from_path.ok_or_else(|| missing("fromPath"))?;
		if input_addressed && to_path.is_some() {
			return Err(error(
				"attribute 'inputAddressed' is set to true, but 'toPath' is also set. Please remove one of them",
			));
		}
		let from_store = from_store.ok_or_else(|| missing("fromStore"))?;
		let uri = from_store.to_str()?;
		let reference = StoreReference::parse(
			uri,
			&Default::default(),
			&store.fetch_config.borrow().cwd,
			&mut Vec::new(),
		)
		.map_err(error)?;
		match reference.variant {
			Variant::Specified { ref scheme, .. }
				if matches!(scheme.as_str(), "http" | "https")
					|| scheme == "file" && std::env::var_os("_NIX_IN_TEST").is_some() => {}
			_ => {
				return Err(error(
					"'fetchClosure' only supports http:// and https:// stores",
				));
			}
		}
		if !reference.params.is_empty() {
			return Err(error(format!(
				"'fetchClosure' does not support URL query parameters (in '{uri}')"
			)));
		}
		noxi_eval::ambient::begins("fetch", || None);
		let source = BinaryCache::open_with(
			&reference.render(true),
			store.fetch_config.borrow().transfer,
		)
		.map_err(error)?;
		let destination = store
			.access_store("store: a closure")
			.map_err(error)?
			.ok_or_else(|| error("fetchClosure requires an evaluation store"))?;
		let roots = BTreeSet::from([from_path.clone()]);
		let print = StorePath::to_absolute_path;
		let rewrite = to_path.is_some();
		// For `noxi offline check`: that the closure cannot be had.
		let absent = |err: noxi_store::Error| {
			noxi_store::trace::source(|| noxi_store::trace::Source {
				name: format!("{} from {}", print(&from_path), source.uri()),
				file: false,
				local: false,
				on_host: uri.starts_with("file:"),
				rejected: false,
				root: Err(err.to_string()),
			});
			error(err)
		};
		let path = if let Some(expected) = to_path {
			if let Some(expected) = &expected {
				destination.add_temp_root(expected).map_err(error)?;
			}
			if expected
				.as_ref()
				.map(|path| destination.is_valid_path(path))
				.transpose()
				.map_err(error)?
				!= Some(true)
			{
				let rewritten = make_content_addressed(&source, destination.as_ref(), &roots)
					.map_err(absent)?;
				let actual = &rewritten[&from_path];
				let message = || {
					format!(
						"rewriting '{}' to content-addressed form yielded '{}'",
						print(&from_path),
						print(actual)
					)
				};
				match &expected {
					Some(expected) if expected != actual => {
						return Err(error(format!(
							"{}, while '{}' was expected",
							message(),
							print(expected)
						)));
					}
					None => {
						return Err(error(format!(
							"{}\nUse this value for the 'toPath' attribute passed to 'fetchClosure'",
							message()
						)));
					}
					_ => {}
				}
			}
			expected.expect("missing toPath reports the rewritten path")
		} else {
			destination.add_temp_root(&from_path).map_err(error)?;
			if !destination.is_valid_path(&from_path).map_err(error)? {
				copy_closure(
					&source,
					destination.as_ref(),
					&roots,
					&format!("from '{}'", source.uri()),
				)
				.map_err(absent)?;
			}
			from_path
		};
		noxi_store::trace::used(&path);
		let info = destination
			.query_path_info(&path)
			.map_err(error)?
			.ok_or_else(|| error(noxi_store::Error::InvalidPath(print(&path))))?;
		let addressed = info.is_content_addressed();
		let printed = print(&path);
		if input_addressed && addressed {
			return Err(error(format!(
				"The store object referred to by 'fromPath' at '{printed}' is not input-addressed, but 'inputAddressed' is set to 'true'.\n\nRemove the 'inputAddressed' attribute (it defaults to 'false') to expect 'fromPath' to be content-addressed"
			)));
		}
		if !input_addressed && !addressed {
			return Err(error(if rewrite {
				format!(
					"The 'toPath' value '{printed}' is input-addressed, so it can't possibly be the result of rewriting to a content-addressed path.\n\nSet 'toPath' to an empty string to make Nix report the correct content-addressed path."
				)
			} else {
				format!(
					"The 'fromPath' value '{printed}' is input-addressed, but 'inputAddressed' is set to 'false' (default).\n\nIf you do intend to fetch an input-addressed store path, add\n\n    inputAddressed = true;\n\nto the 'fetchClosure' arguments.\n\nNote that to ensure authenticity input-addressed store paths, users must configure a trusted binary cache public key on their systems. This is not needed for content-addressed paths."
				)
			}));
		}
		store.allow_closure(&path).map_err(error)?;
		Ok(Value::String(NixString::new_context_from(
			NixContextElement::Plain(printed.clone()).into(),
			printed.as_bytes(),
		)))
	}
}
