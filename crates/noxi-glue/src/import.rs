//! `builtins.path`, `builtins.filterSource`, `builtins.toFile` and
//! `builtins.storePath`, with optional diverted local-store registration.

use std::collections::{BTreeSet, HashSet};
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use bstr::ByteSlice;
use nix_compat::nixhash::{HashAlgo, NixHash};
use nix_compat::store_path::StorePath;
use noxi_eval::AddContext;
use noxi_eval::ambient::Seen;
use noxi_eval::builtin_macros::builtins;
use noxi_eval::generators::{self, GenCo};
use noxi_eval::{
	CatchableErrorKind, ErrorKind, NixContextElement, NixString, Value, try_cek_to_value,
};

use crate::errors::ImportError;
use crate::nar::EntryType;
use crate::store::{ReadOnlyStore, import_name};

fn io_error(path: &Path, error: std::io::Error) -> ErrorKind {
	ErrorKind::IO {
		path: Some(path.to_owned()),
		error: Rc::new(error),
	}
}

fn entry_type(path: &Path) -> Result<EntryType, ErrorKind> {
	let file_type = fs::symlink_metadata(path)
		.map_err(|e| io_error(path, e))?
		.file_type();
	if file_type.is_symlink() {
		Ok(EntryType::Symlink)
	} else if file_type.is_dir() {
		Ok(EntryType::Directory)
	} else if file_type.is_file() {
		Ok(EntryType::Regular)
	} else {
		Err(ImportError::UnsupportedFileType(path.to_owned()).into())
	}
}

/// Call the Nix `filter` on every entry below `root`, depth first in name
/// order as CppNix's `dumpPath` does, and return the entries it keeps.
async fn filtered_entries(
	state: &ReadOnlyStore,
	co: &GenCo,
	root: &Path,
	filter: &Value,
) -> Result<Result<HashSet<PathBuf>, CatchableErrorKind>, ErrorKind> {
	let mut included = HashSet::new();
	if entry_type(root)? != EntryType::Directory {
		return Ok(Ok(included));
	}

	let read_sorted = |dir: &Path| -> Result<std::vec::IntoIter<OsString>, ErrorKind> {
		let mut names = fs::read_dir(dir)
			.and_then(|entries| {
				entries
					.map(|entry| entry.map(|entry| entry.file_name()))
					.collect::<std::io::Result<Vec<_>>>()
			})
			.map_err(|e| io_error(dir, e))?;
		names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
		Ok(names.into_iter())
	};

	let mut stack = vec![(root.to_path_buf(), read_sorted(root)?)];
	while let Some((dir, names)) = stack.last_mut() {
		let Some(name) = names.next() else {
			stack.pop();
			continue;
		};
		let child = dir.join(name);
		// An entry the allow list hides is not listed, so the filter never sees it.
		if !state.walk_visible(&child) {
			continue;
		}
		let ty = entry_type(&child)?;
		let keep = generators::request_call_with(
			co,
			filter.clone(),
			[
				Value::from(state.logical_path(&child).as_os_str().as_bytes()),
				Value::from(ty.as_nix_str()),
			],
		)
		.await;
		let keep = generators::request_force(co, keep).await;
		if let Value::Catchable(cek) = keep {
			return Ok(Err(*cek));
		}
		if keep.as_bool().trace(
			None,
			"while evaluating the return value of the path filter function",
		)? {
			included.insert(child.clone());
			if ty == EntryType::Directory {
				let names = read_sorted(&child)?;
				stack.push((child, names));
			}
		}
	}
	Ok(Ok(included))
}

/// Shared by `builtins.path` and `builtins.filterSource`: CppNix's `addPath`.
async fn add_path(
	state: &ReadOnlyStore,
	co: &GenCo,
	name: &str,
	path: &Path,
	has_context: bool,
	filter: Option<Value>,
	recursive: bool,
	expected: Option<NixHash>,
) -> Result<Value, ErrorKind> {
	let pinned = expected.is_some();
	if filter.is_some() {
		noxi_eval::ambient::begins("filter", || Some(path.to_owned()));
	}
	let result = copy_path(
		state,
		co,
		name,
		path,
		has_context,
		filter,
		recursive,
		expected,
	)
	.await;
	if noxi_eval::ambient::observer().is_some() {
		let copied = match &result {
			Ok(Value::String(copy)) => copy
				.to_path()
				.map(Path::to_owned)
				.map_err(std::io::Error::other),
			Err(ErrorKind::IO { error, .. }) => Err(error.kind().into()),
			_ => Err(std::io::Error::other("nothing was copied")),
		};
		// A hash in the code says what the contents are.
		if !(pinned && copied.is_ok()) {
			state.note_file(
				"copy",
				&noxi_eval::canon_path(path.to_owned()),
				&copied,
				|copy| Seen::Copied(copy),
			);
		}
	}
	result
}

async fn copy_path(
	state: &ReadOnlyStore,
	co: &GenCo,
	name: &str,
	path: &Path,
	has_context: bool,
	filter: Option<Value>,
	recursive: bool,
	expected: Option<NixHash>,
) -> Result<Value, ErrorKind> {
	let normalized = noxi_eval::canon_path(path.to_owned());
	let path = normalized.as_path();
	generators::request_builtin_context(
		co,
		vec![noxi_eval::Trace::new(
			None,
			format!("while adding path '{}'", path.display()),
		)],
	)
	.await;
	state
		.check_visible(path)
		.map_err(|error| io_error(path, error))?;
	let references = if has_context {
		state.contextual_path_references(path)
	} else {
		BTreeSet::new()
	};
	// `addPath` follows every symlink in the path, including the last.
	let resolved = fs::canonicalize(state.physical_path(path)).map_err(|e| io_error(path, e))?;
	let included = match &filter {
		Some(filter) => match filtered_entries(state, co, &resolved, filter).await? {
			Ok(included) => Some(included),
			Err(cek) => return Ok(Value::Catchable(Box::new(cek))),
		},
		None => None,
	};

	let mut keep = |p: &Path, _| {
		Ok(included.as_ref().is_none_or(|set| set.contains(p)) && state.walk_visible(p))
	};
	let store_path = if expected.is_some() || !references.is_empty() {
		let captured = state
			.capture_import(&resolved, name, recursive, Some(&mut keep))
			.map_err(|e| io_error(path, e))?;
		state.import_captured_with_references(captured, expected.as_ref(), &references)
	} else if recursive {
		state.import_nar(&resolved, name, Some(&mut keep))
	} else {
		state.import_flat(&resolved, name)
	}
	.map_err(|e| io_error(path, e))?;
	state.allow_store_path(&store_path);

	Ok(store_path_string(&store_path))
}

fn store_path_string(path: &StorePath) -> Value {
	let absolute = path.to_absolute_path();
	Value::String(NixString::new_context_from(
		NixContextElement::Plain(absolute.clone()).into(),
		absolute,
	))
}

#[builtins(state = "Rc<ReadOnlyStore>")]
pub(crate) mod import_builtins {
	use super::*;
	use noxi_eval::generators::Gen;

	#[builtin("filterSource")]
	async fn builtin_filter_source(
		state: Rc<ReadOnlyStore>,
		co: GenCo,
		#[lazy] filter: Value,
		path: Value,
	) -> Result<Value, ErrorKind> {
		generators::request_builtin_context(
			&co,
			vec![noxi_eval::Trace::new(
				None,
				"while evaluating the second argument (the path to filter) passed to 'builtins.filterSource'",
			)],
		)
		.await;
		let (path, has_context) = try_cek_to_value!(
			noxi_eval::builtins::realise_value_to_path_with_context(&co, path).await?
		);
		generators::request_builtin_context(
			&co,
			vec![noxi_eval::Trace::new(
				None,
				"while evaluating the first argument passed to builtins.filterSource",
			)],
		)
		.await;
		let filter = generators::request_force(&co, filter).await;
		if filter.is_catchable() {
			return Ok(filter);
		}
		generators::request_builtin_context(&co, Vec::new()).await;
		if !filter.is_catchable()
			&& !matches!(&filter, Value::Closure(_) | Value::Builtin(_))
			&& !matches!(&filter, Value::Attrs(a) if a.select("__functor").is_some())
		{
			return Err(ErrorKind::TypeError {
				expected: "lambda",
				actual: filter.type_of(),
				value: Some(Box::new(filter)),
			})
			.trace(
				None,
				"while evaluating the first argument passed to builtins.filterSource",
			);
		}
		if filter.is_catchable() {
			return Ok(filter);
		}
		let name = import_name(&path)
			.map_err(|e| io_error(&path, e))?
			.to_owned();
		add_path(
			&state,
			&co,
			&name,
			&path,
			has_context,
			Some(filter),
			true,
			None,
		)
		.await
	}

	#[builtin("path")]
	async fn builtin_path(
		state: Rc<ReadOnlyStore>,
		co: GenCo,
		args: Value,
	) -> Result<Value, ErrorKind> {
		let args = args.to_attrs()?;
		let mut path = None;
		let mut name = None;
		let mut filter = None;
		let mut recursive = true;
		let mut expected = None;

		for (key, value) in args.iter_sorted() {
			match key.to_str()? {
				"path" => {
					path = Some(try_cek_to_value!(
						noxi_eval::builtins::realise_value_to_path_with_context(&co, value.clone())
							.await?
					));
				}
				"name" => {
					let value = generators::request_force(&co, value.clone()).await;
					if value.is_catchable() {
						return Ok(value);
					}
					name = Some(value.to_str()?.to_str()?.to_owned());
				}
				"filter" => {
					let value = generators::request_force(&co, value.clone()).await;
					if value.is_catchable() {
						return Ok(value);
					}
					filter = Some(value);
				}
				"recursive" => {
					let value = generators::request_force(&co, value.clone()).await;
					if value.is_catchable() {
						return Ok(value);
					}
					recursive = value.as_bool()?;
				}
				"sha256" => {
					let value = generators::request_force(&co, value.clone()).await;
					if value.is_catchable() {
						return Ok(value);
					}
					let hash = value.to_str()?;
					let hash = hash.to_str()?;
					// An empty hash means none, as in CppNix's `newHashAllowEmpty`.
					if !hash.is_empty() {
						expected = Some(
							NixHash::from_str(hash, Some(HashAlgo::Sha256))
								.map_err(|e| ErrorKind::NoxiError(Arc::new(e)))?,
						);
					}
				}
				other => {
					return Err(ErrorKind::EvalError(format!(
						"unsupported argument '{other}' to 'builtins.path'"
					)));
				}
			}
		}

		let Some((path, has_context)) = path else {
			return Err(ErrorKind::EvalError(
				"missing required 'path' attribute in the first argument to 'builtins.path'".into(),
			));
		};
		let name = match name.filter(|n| !n.is_empty()) {
			Some(name) => name,
			None => import_name(&path)
				.map_err(|e| io_error(&path, e))?
				.to_owned(),
		};
		add_path(
			&state,
			&co,
			&name,
			&path,
			has_context,
			filter,
			recursive,
			expected,
		)
		.await
	}

	#[builtin("toFile")]
	async fn builtin_to_file(
		state: Rc<ReadOnlyStore>,
		co: GenCo,
		name: Value,
		contents: Value,
	) -> Result<Value, ErrorKind> {
		if name.is_catchable() {
			return Ok(name);
		}
		if contents.is_catchable() {
			return Ok(contents);
		}
		let name = name.to_str()?;
		let name = name.to_str()?.to_owned();
		let contents = contents.to_contextful_str()?;

		let mut references = BTreeSet::new();
		for element in contents.iter_context().flat_map(|context| context.iter()) {
			match element {
				NixContextElement::Plain(path) => {
					references.insert(
						StorePath::from_absolute_path(path.as_bytes())
							.map_err(|e| ErrorKind::NoxiError(Arc::new(e)))?,
					);
				}
				_ => return Err(ImportError::ToFileOutputReference(name).into()),
			}
		}

		let path = state
			.add_text(&name, contents.as_bytes(), &references)
			.map_err(|e| ErrorKind::NoxiError(Arc::new(e)))?;
		state.known_paths().add_text(path.clone(), references);
		state.allow_store_path(&path);
		Ok(store_path_string(&path))
	}

	#[builtin("storePath")]
	async fn builtin_store_path(
		state: Rc<ReadOnlyStore>,
		co: GenCo,
		#[lazy] path: Value,
	) -> Result<Value, ErrorKind> {
		if state.pure_eval() {
			return Err(ErrorKind::EvalError(
				"'builtins.storePath' is not allowed in pure evaluation mode".into(),
			));
		}
		generators::request_builtin_context(
			&co,
			vec![noxi_eval::Trace::new(
				None,
				"while evaluating the first argument passed to 'builtins.storePath'",
			)],
		)
		.await;
		let value = generators::request_force(&co, path).await;
		let string = match generators::request_string_coerce(
			&co,
			value,
			noxi_eval::CoercionKind {
				strong: false,
				import_paths: false,
			},
		)
		.await
		{
			Ok(string) => string,
			Err(catchable) => return Ok(Value::Catchable(Box::new(catchable))),
		};
		let mut context = noxi_eval::NixContext::new();
		context.extend(
			string
				.iter_context()
				.flat_map(|context| context.iter())
				.cloned(),
		);
		generators::request_builtin_context(&co, Vec::new()).await;
		let path = string.to_path()?.to_owned();
		if !path.is_absolute() {
			return Err(ErrorKind::NotAnAbsolutePath(path));
		}
		let absolute = path.as_os_str().as_bytes();
		let (store_path, _rest) = StorePath::from_absolute_path_full(&path).map_err(|_| {
			ErrorKind::EvalError(format!("path '{}' is not in the Nix store", path.display()))
		})?;
		// Read-only mode records the dependency without checking validity.
		if let Some(local) = state.store() {
			if !local
				.is_valid_path(&store_path)
				.map_err(|e| ErrorKind::NoxiError(Arc::new(e)))?
			{
				return Err(ErrorKind::EvalError(format!(
					"path '{}' is not valid",
					store_path.to_absolute_path()
				)));
			}
			local
				.add_temp_root(&store_path)
				.map_err(|e| ErrorKind::NoxiError(Arc::new(e)))?;
		}
		noxi_store::trace::used(&store_path);
		context.extend([NixContextElement::Plain(store_path.to_absolute_path())]);
		Ok(Value::String(NixString::new_context_from(
			context, absolute,
		)))
	}
}
