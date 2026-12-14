//! `nix repl`, following CppNix 2.35.2 `libcmd/repl.cc`, `repl-interacter.cc`,
//! `nix/repl.cc` and `libexpr/print.cc`.
//!
//! The session is a stack of `let` layers in front of each new line. Every
//! line the user typed is its own `«string»` source fragment, so diagnostics
//! name the positions CppNix names. Values are printed by a builtin that
//! forces them lazily inside the evaluation, as CppNix's printer does.
//! Interactive line editing is not provided: on a terminal the prompt is
//! printed and lines are read as typed.
use std::collections::HashSet;
use std::future::Future;
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;
use std::pin::Pin;
use std::process::ExitCode;

use bstr::ByteSlice;
use noxi_eval::{
	AddContext, CatchableErrorKind, CoercionKind, ErrorKind, NixAttrs, NixString, PrintOptions,
	Value,
	generators::{self, GenCo},
};

use super::Parsed;
use crate::cli::Failure;
use crate::instantiate::{self, Options, nix_string_literal};

const CYAN: &str = "\x1b[36;1m";
const MAGENTA: &str = "\x1b[35;1m";
const GREEN: &str = "\x1b[32;1m";
const BLUE: &str = "\x1b[34;1m";
const RED: &str = "\x1b[31;1m";
const NORMAL: &str = "\x1b[0m";

type LocalFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ErrorKind>> + 'a>>;

thread_local! {
	/// The `max-call-depth` setting, which also bounds how deeply CppNix's
	/// printer descends into a value.
	static MAX_PRINT_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(10000) };
}

/// Bound the printer's depth by the evaluation's `max-call-depth`.
pub(crate) fn set_max_print_depth(depth: usize) {
	MAX_PRINT_DEPTH.with(|cell| cell.set(depth));
}

fn notice(message: &str) {
	if nix_compat::log::log_enabled(nix_compat::log::VerbosityLevel::Notice) {
		eprintln!("{message}");
	}
}

fn print_error(message: &str) {
	if nix_compat::log::log_enabled(nix_compat::log::VerbosityLevel::Error) {
		eprintln!("error: {message}");
	}
}

/// `logger->cout(trim(renderMarkdownToTerminal(markdown)))`. The Markdown
/// source is printed as it is, as CppNix prints it with
/// `_NIX_TEST_RAW_MARKDOWN=1`; noxi has no terminal renderer.
fn print_markdown(markdown: &str) {
	println!("{}", markdown.trim_matches([' ', '\n', '\r', '\t']));
}

/// For `:doc E.a.b`, the code of the set `E.a` and an expression for the
/// name `b`, as `evalExceptFinalSelect` splits a selection without a
/// default.
fn selection(code: &str) -> Option<(String, String)> {
	use rnix::ast::{Attr, Expr};
	use rowan::ast::AstNode;

	let mut expr = rnix::Root::parse(code).ok().ok()?.expr()?;
	while let Expr::Paren(paren) = expr {
		expr = paren.expr()?;
	}
	let Expr::Select(select) = expr else {
		return None;
	};
	if select.or_token().is_some() {
		return None;
	}
	let attrs: Vec<Attr> = select.attrpath()?.attrs().collect();
	let end = match attrs.as_slice() {
		[.., before, _] => before.syntax().text_range().end(),
		_ => select.expr()?.syntax().text_range().end(),
	};
	let set = code[select.syntax().text_range().start().into()..end.into()].to_owned();
	let name = match attrs.last()? {
		Attr::Ident(ident) => nix_string_literal(&ident.syntax().text().to_string()),
		Attr::Str(name) => name.syntax().text().to_string(),
		Attr::Dynamic(name) => format!("({})", name.expr()?.syntax().text()),
	};
	Some((set, name))
}

/// `isVarName`: printed without quotes.
fn is_var_name(name: &str) -> bool {
	let mut chars = name.chars();
	let first_ok = chars
		.next()
		.is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
	first_ok
		&& chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '\''))
		&& !matches!(
			name,
			"if" | "then" | "else" | "assert" | "with" | "let" | "in" | "rec" | "inherit"
		)
}

/// `printLiteralString`.
fn literal(s: &str, colors: bool) -> String {
	let mut out = String::new();
	if colors {
		out.push_str(MAGENTA);
	}
	out.push('"');
	let mut chars = s.chars().peekable();
	while let Some(c) = chars.next() {
		match c {
			'"' | '\\' => {
				out.push('\\');
				out.push(c);
			}
			'\n' => out.push_str("\\n"),
			'\r' => out.push_str("\\r"),
			'\t' => out.push_str("\\t"),
			'$' if chars.peek() == Some(&'{') => out.push_str("\\$"),
			c => out.push(c),
		}
	}
	out.push('"');
	if colors {
		out.push_str(NORMAL);
	}
	out
}

/// `printAttributeName`.
fn attribute_name(name: &str) -> String {
	if is_var_name(name) {
		name.to_owned()
	} else {
		literal(name, false)
	}
}

fn caught_message(caught: &CatchableErrorKind) -> String {
	match caught.untraced() {
		CatchableErrorKind::Throw(message) => message.to_str_lossy().into_owned(),
		other => other.to_string(),
	}
}

/// Standard output written as it is produced, as CppNix's printer streams
/// to `std::cout`: a value that fails part-way leaves its prefix printed.
struct Out {
	/// Collected output instead of standard output, for `nix eval`.
	buffer: Option<String>,
	/// Without colours, as `nix eval` prints.
	plain: bool,
}
impl Out {
	fn push(&mut self, c: char) {
		self.push_str(c.encode_utf8(&mut [0; 4]));
	}
	fn push_str(&mut self, s: &str) {
		let text = if self.plain {
			String::from_utf8(nix_compat::log::filter_ansi_escapes(s.as_bytes(), true))
				.unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
		} else {
			s.to_owned()
		};
		match &mut self.buffer {
			Some(buffer) => buffer.push_str(&text),
			None => print!("{text}"),
		}
	}
}

struct Printer {
	out: Out,
	seen_attrs: HashSet<*const ()>,
	seen_lists: HashSet<*const ()>,
	indent: String,
	max_depth: usize,
	/// Multi-line sets and lists, as the REPL prints them.
	pretty: bool,
	/// A failing top-level value is an error rather than `«error: ...»`.
	throw_top: bool,
}

impl Printer {
	fn space(&mut self, pretty: bool) {
		if pretty {
			self.out.push('\n');
			let indent = self.indent.clone();
			self.out.push_str(&indent);
		} else {
			self.out.push(' ');
		}
	}

	/// Whether a one-element set or list is printed over several lines.
	async fn nested(co: &GenCo, value: Value) -> Result<Result<bool, Value>, ErrorKind> {
		let value = generators::request_force(co, value).await;
		if value.is_catchable() {
			return Ok(Err(value));
		}
		Ok(Ok(matches!(value, Value::List(_) | Value::Attrs(_))))
	}

	async fn derivation(co: &GenCo, attrs: &NixAttrs) -> Result<Result<bool, Value>, ErrorKind> {
		let Some(kind) = attrs.select("type") else {
			return Ok(Ok(false));
		};
		let kind = generators::request_force(co, kind.clone()).await;
		if kind.is_catchable() {
			return Ok(Err(kind));
		}
		Ok(Ok(
			matches!(&kind, Value::String(s) if s.as_bytes() == b"derivation"),
		))
	}

	fn print<'a>(
		&'a mut self,
		co: &'a GenCo,
		cell: &'a Value,
		depth: usize,
	) -> LocalFuture<'a, Result<(), Value>> {
		Box::pin(async move {
			// Respect the configured print depth for lazily generated values.
			if depth > MAX_PRINT_DEPTH.with(std::cell::Cell::get) {
				return Err(ErrorKind::EvalError(
					"stack overflow; max-call-depth exceeded".into(),
				));
			}
			let value = generators::request_force(co, cell.clone()).await;
			if let Value::Catchable(caught) = &value {
				if depth == 0 && self.throw_top {
					return Ok(Err(value));
				}
				let message = caught_message(caught);
				self.out
					.push_str(&format!("{RED}«error: {message}»{NORMAL}"));
				return Ok(Ok(()));
			}
			// CppNix tracks sets by shared storage and nonempty lists by
			// value cell. Keep the original cells borrowed while we descend.
			// Record repeats even when the display depth would elide them.
			let repeated = match &value {
				Value::Attrs(attrs) => !self.seen_attrs.insert(attrs.as_ptr()),
				Value::List(list) if depth > 0 && !list.is_empty() => {
					let identity = match cell {
						Value::Thunk(thunk) => thunk.as_ptr(),
						_ => std::ptr::from_ref(cell).cast(),
					};
					!self.seen_lists.insert(identity)
				}
				_ => false,
			};
			if repeated {
				self.out.push_str(&format!("{MAGENTA}«repeated»{NORMAL}"));
				return Ok(Ok(()));
			}
			match self.print_forced(co, value, depth).await? {
				Err(caught) if depth > 0 || !self.throw_top => {
					let Value::Catchable(inner) = &caught else {
						unreachable!("caught values are catchable")
					};
					let message = caught_message(inner);
					self.out
						.push_str(&format!("{RED}«error: {message}»{NORMAL}"));
					Ok(Ok(()))
				}
				result => Ok(result),
			}
		})
	}

	async fn print_forced(
		&mut self,
		co: &GenCo,
		value: Value,
		depth: usize,
	) -> Result<Result<(), Value>, ErrorKind> {
		match &value {
			Value::Integer(i) => self.out.push_str(&format!("{CYAN}{i}{NORMAL}")),
			Value::Float(_) => {
				let text =
					generators::request_print(co, value.clone(), PrintOptions::UNLIMITED).await;
				self.out
					.push_str(&format!("{CYAN}{}{NORMAL}", text.to_str_lossy()));
			}
			Value::Bool(b) => self.out.push_str(&format!("{CYAN}{b}{NORMAL}")),
			Value::Null => self.out.push_str(&format!("{CYAN}null{NORMAL}")),
			Value::String(s) => self.out.push_str(&literal(&s.to_str_lossy(), true)),
			Value::Path(p) => self
				.out
				.push_str(&format!("{GREEN}{}{NORMAL}", p.display())),
			Value::Attrs(attrs) => {
				match Self::derivation(co, attrs).await? {
					Err(caught) => return Ok(Err(caught)),
					Ok(true) => {
						let mut text = format!("{GREEN}«derivation");
						if let Some(path) = attrs.select("drvPath") {
							let path = generators::request_force(co, path.clone()).await;
							if path.is_catchable() {
								return Ok(Err(path));
							}
							text.push(' ');
							text.push_str(&path.to_contextful_str()?.to_str_lossy());
						}
						text.push_str(&format!("»{NORMAL}"));
						self.out.push_str(&text);
						return Ok(Ok(()));
					}
					Ok(false) => {}
				}
				if depth >= self.max_depth {
					self.out.push_str("{ ... }");
					return Ok(Ok(()));
				}
				self.indent.push_str("  ");
				self.out.push('{');
				let items: Vec<_> = attrs.iter_sorted().collect();
				let pretty = self.pretty
					&& match items.as_slice() {
						[] => false,
						[(_, only)] => match Self::nested(co, (*only).clone()).await? {
							Ok(nested) => nested,
							Err(caught) => return Ok(Err(caught)),
						},
						_ => true,
					};
				for (name, child) in items {
					self.space(pretty);
					self.out.push_str(&attribute_name(&name.to_str_lossy()));
					self.out.push_str(" = ");
					if let Err(caught) = self.print(co, child, depth + 1).await? {
						return Ok(Err(caught));
					}
					self.out.push(';');
				}
				self.indent.truncate(self.indent.len() - 2);
				self.space(pretty);
				self.out.push('}');
			}
			Value::List(list) => {
				if depth >= self.max_depth {
					self.out.push_str("[ ... ]");
					return Ok(Ok(()));
				}
				self.indent.push_str("  ");
				self.out.push('[');
				let items = list.iter().as_slice();
				let pretty = self.pretty
					&& match items {
						[] => false,
						[only] => match Self::nested(co, only.clone()).await? {
							Ok(nested) => nested,
							Err(caught) => return Ok(Err(caught)),
						},
						_ => true,
					};
				for child in items {
					self.space(pretty);
					if let Err(caught) = self.print(co, child, depth + 1).await? {
						return Ok(Err(caught));
					}
				}
				self.indent.truncate(self.indent.len() - 2);
				self.space(pretty);
				self.out.push(']');
			}
			Value::Closure(_) | Value::Builtin(_) => {
				let text =
					generators::request_print(co, value.clone(), PrintOptions::UNLIMITED).await;
				self.out
					.push_str(&format!("{BLUE}{}{NORMAL}", text.to_str_lossy()));
			}
			_ => self.out.push_str(&format!("{RED}«unknown»{NORMAL}")),
		}
		Ok(Ok(()))
	}
}

/// `printValue` with the REPL's options: colours, forcing, derivation paths,
/// two-space pretty printing and errors thrown only at the top level.
pub async fn print_builtin(co: GenCo, value: Value, depth: Value) -> Result<Value, ErrorKind> {
	let max_depth = match depth {
		Value::Integer(depth) if depth >= 0 => depth as usize,
		_ => usize::MAX,
	};
	let value = generators::request_force(&co, value).await;
	// `:p` prints a string without quoting or escaping.
	if max_depth == usize::MAX {
		if let Value::String(s) = &value {
			print!("{}", s.to_str_lossy());
			return Ok(Value::Null);
		}
	}
	let mut printer = Printer {
		seen_attrs: HashSet::new(),
		seen_lists: HashSet::new(),
		out: Out {
			buffer: None,
			plain: false,
		},
		indent: String::new(),
		max_depth,
		pretty: true,
		throw_top: true,
	};
	match printer.print(&co, &value, 0).await? {
		Err(caught) => Ok(caught),
		Ok(()) => Ok(Value::Null),
	}
}

/// `showType`.
pub async fn type_builtin(co: GenCo, value: Value) -> Result<Value, ErrorKind> {
	let value = generators::request_force(&co, value).await;
	let text = match &value {
		Value::Catchable(_) => return Ok(value),
		Value::Integer(_) => "an integer".to_owned(),
		Value::Bool(_) => "a Boolean".to_owned(),
		Value::String(s) if s.has_context() => "a string with context".to_owned(),
		Value::String(_) => "a string".to_owned(),
		Value::Path(_) => "a path".to_owned(),
		Value::Null => "null".to_owned(),
		Value::Attrs(_) => "a set".to_owned(),
		Value::List(_) => "a list".to_owned(),
		Value::Float(_) => "a float".to_owned(),
		Value::Closure(_) => "a function".to_owned(),
		Value::Builtin(builtin) => {
			let shown =
				generators::request_print(&co, value.clone(), PrintOptions::UNLIMITED).await;
			if shown.to_str_lossy().starts_with("«partially applied") {
				format!(
					"the partially applied built-in function '{}'",
					builtin.name()
				)
			} else {
				format!("the built-in function '{}'", builtin.name())
			}
		}
		_ => "a thunk".to_owned(),
	};
	Ok(Value::from(text))
}

/// A position as CppNix prints a `Pos`, or `None` for a missing one.
fn shown_position(shown: NixString) -> Option<String> {
	let shown = shown.to_str_lossy();
	(shown != "«none»:0").then(|| shown.into_owned())
}

/// What `EvalState::getDoc` finds for a value.
enum Doc {
	Text(String),
	/// CppNix documents its primops from its own sources, which noxi lacks.
	Builtin,
	None,
}

/// `EvalState::getDoc` for a forced value. A functor is applied to itself
/// first, so the documentation of what it returns is shown.
async fn get_doc(co: &GenCo, mut value: Value) -> Result<Result<Doc, Value>, ErrorKind> {
	let mut levels = 0;
	loop {
		let functor = match &value {
			Value::Closure(closure) => {
				let lambda = closure.lambda();
				let (pos, doc) = match lambda.span() {
					Some(span) => (
						shown_position(generators::request_position(co, span).await),
						generators::request_doc_comment(co, span, true)
							.await
							.map(|doc| doc.to_str_lossy().into_owned())
							.unwrap_or_default(),
					),
					None => (None, String::new()),
				};
				let mut text = String::new();
				match lambda.name() {
					None | Some("") => text.push_str("Function "),
					Some(name) => {
						text.push_str(&format!("Function `{name}`"));
						text.push_str(if pos.is_some() { "\\\n  … " } else { "\\\n" });
					}
				}
				if let Some(pos) = pos {
					text.push_str(&format!("defined at {pos}"));
				}
				if !doc.is_empty() {
					text.push_str("\n\n");
				}
				text.push_str(&doc);
				return Ok(Ok(Doc::Text(text)));
			}
			Value::Attrs(attrs) => match attrs.select("__functor") {
				Some(functor) => functor.clone(),
				None => return Ok(Ok(Doc::None)),
			},
			Value::Builtin(_) => return Ok(Ok(Doc::Builtin)),
			_ => return Ok(Ok(Doc::None)),
		};
		// A failure gets a frame for each functor level it passes.
		levels += 1;
		generators::request_builtin_context_repeated(
			co,
			"while partially calling '__functor' to retrieve documentation",
			levels,
		)
		.await;
		// The first argument is not the user's, so the documentation is that
		// of the partially applied functor.
		let applied = generators::request_call_with(co, functor, [value]).await;
		value = generators::request_force(co, applied).await;
		if value.is_catchable() {
			return Ok(Err(value));
		}
		// Like CppNix, each level holds a call, so a functor that returns a
		// new functor each time stops at `max-call-depth`.
		generators::request_add_call_depth(co).await;
	}
}

/// The documentation `:doc` prints for a value, as `{ doc; }`,
/// `{ builtin = true; }` for a builtin noxi has none for, or `{ }` when it
/// has none.
pub async fn doc_builtin(co: GenCo, value: Value) -> Result<Value, ErrorKind> {
	let value = generators::request_force(&co, value).await;
	if value.is_catchable() {
		return Ok(value);
	}
	Ok(match get_doc(&co, value).await? {
		Ok(Doc::Text(doc)) => Value::attrs(NixAttrs::from_iter([("doc", Value::from(doc))])),
		Ok(Doc::Builtin) => Value::attrs(NixAttrs::from_iter([("builtin", Value::Bool(true))])),
		Ok(Doc::None) => Value::attrs(NixAttrs::empty()),
		Err(caught) => caught,
	})
}

/// Where `:doc` finds attribute `name` of `set` defined, as
/// `{ name; pos; doc; }` with `doc` null when no doc comment precedes it,
/// or `{ }` when the attribute has no position.
pub async fn attr_doc_builtin(co: GenCo, set: Value, name: Value) -> Result<Value, ErrorKind> {
	let set = generators::request_force(&co, set).await;
	if set.is_catchable() {
		return Ok(set);
	}
	let attrs = set.to_attrs()?;
	let name = name.to_str()?;
	let Some(span) = attrs.get_attr_pos(name.as_bstr()) else {
		return Ok(Value::attrs(NixAttrs::empty()));
	};
	let Some(pos) = shown_position(generators::request_position(&co, span).await) else {
		return Ok(Value::attrs(NixAttrs::empty()));
	};
	let doc = generators::request_doc_comment(&co, span, false).await;
	Ok(Value::attrs(NixAttrs::from_iter([
		("name", Value::String(name)),
		("pos", Value::from(pos)),
		("doc", doc.map_or(Value::Null, Value::String)),
	])))
}

/// The file and line `:edit` opens for a value, as `{ file; line; }`, or
/// `{ error; }` for a function without a file and `{ missing = true; }` for
/// a package without `meta.position`.
pub async fn edit_target_builtin(co: GenCo, value: Value) -> Result<Value, ErrorKind> {
	fn target(file: String, line: i64) -> Value {
		Value::attrs(NixAttrs::from_iter([
			("file", Value::from(file)),
			("line", Value::Integer(line)),
		]))
	}
	/// `coerceToPath`, with `frame` as its error context.
	async fn coerce_path(
		co: &GenCo,
		value: Value,
		frame: &'static str,
	) -> Result<Result<String, Value>, ErrorKind> {
		let text = match value {
			Value::Path(p) => return Ok(Ok(p.to_string_lossy().into_owned())),
			value => match generators::request_string_coerce_in(
				co,
				value,
				CoercionKind {
					strong: false,
					import_paths: false,
				},
				Some(frame),
			)
			.await
			{
				Ok(s) => s.to_str_lossy().into_owned(),
				Err(caught) => return Ok(Err(Value::Catchable(Box::new(caught)))),
			},
		};
		if text.starts_with('/') {
			Ok(Ok(text))
		} else {
			Err(ErrorKind::NotAnAbsolutePath(text.into()).trace(None, frame))
		}
	}
	let value = generators::request_force(&co, value).await;
	match value {
		Value::Catchable(_) => Ok(value),
		Value::Path(_) | Value::String(_) => Ok(
			match coerce_path(&co, value, "while evaluating the filename to edit").await? {
				Ok(file) => target(file, 0),
				Err(caught) => caught,
			},
		),
		Value::Closure(closure) => {
			let span = closure.lambda().span();
			match span {
				Some(span) => match generators::request_span_pos(&co, span).await {
					Value::Attrs(pos) => {
						let file = pos.select("file").map(Session::text).unwrap_or_default();
						let line = match pos.select("line") {
							Some(Value::Integer(line)) => *line,
							_ => 0,
						};
						Ok(target(file, line))
					}
					_ => {
						let shown = generators::request_position(&co, span).await;
						Ok(Value::attrs(NixAttrs::from_iter([(
							"error",
							Value::from(format!(
								"'{}' cannot be shown in an editor",
								shown.to_str_lossy()
							)),
						)])))
					}
				},
				None => Ok(Value::attrs(NixAttrs::from_iter([(
					"error",
					Value::from("'«none»:0' cannot be shown in an editor"),
				)]))),
			}
		}
		// `findPackageFilename`: `meta.position` as `<file>:<line>`; a failed
		// lookup reports the package as having no position.
		value => {
			let missing = || Value::attrs(NixAttrs::from_iter([("missing", Value::Bool(true))]));
			let Value::Attrs(attrs) = value else {
				return Ok(missing());
			};
			let Some(meta) = attrs.select("meta") else {
				return Ok(missing());
			};
			let Value::Attrs(meta) = generators::request_force(&co, meta.clone()).await else {
				return Ok(missing());
			};
			let Some(position) = meta.select("position") else {
				return Ok(missing());
			};
			let position = generators::request_force(&co, position.clone()).await;
			if position.is_catchable() {
				return Ok(missing());
			}
			let text = match coerce_path(
				&co,
				position,
				"while evaluating the 'meta.position' attribute of a derivation",
			)
			.await?
			{
				Ok(text) => text,
				Err(caught) => return Ok(caught),
			};
			let parsed = text
				.rsplit_once(':')
				.and_then(|(file, line)| Some((file, line.parse::<u32>().ok()?)));
			Ok(match parsed {
				Some((file, line)) => target(file.to_owned(), line.into()),
				None => Value::attrs(NixAttrs::from_iter([(
					"error",
					Value::from(format!("cannot parse 'meta.position' attribute '{text}'")),
				)])),
			})
		}
	}
}

/// Run `$EDITOR` on `file` as `editorFor` and `runProgram2` do; a file
/// without a physical path is opened as a read-only temporary copy. Returns
/// whether a physical file was opened, after which the REPL reloads.
fn open_in_editor(file: &str, line: i64) -> Result<bool, String> {
	let editor = std::env::var("EDITOR")
		.ok()
		.filter(|e| !e.is_empty())
		.unwrap_or_else(|| "cat".into());
	let mut args: Vec<String> = editor
		.split([' ', '\t', '\n', '\r'])
		.filter(|s| !s.is_empty())
		.map(str::to_owned)
		.collect();
	if line > 0
		&& ["emacs", "nano", "vim", "kak"]
			.iter()
			.any(|e| editor.contains(e))
	{
		args.push(format!("+{line}"));
	}
	if args.is_empty() {
		return Err("no editor given in EDITOR".into());
	}
	// CppNix serves these from in-memory accessors.
	let contents = if let Some(name) = file.strip_prefix("«nix-internal»/") {
		(name == "derivation-internal.nix").then(noxi_glue::derivation_source)
	} else {
		noxi_glue::store::corepkg_source(Path::new(file))
	};
	let copy = match contents {
		Some(contents) => {
			let dir = tempfile::Builder::new()
				.prefix("nix-edit")
				.tempdir()
				.map_err(|e| e.to_string())?;
			let base = Path::new(file)
				.file_name()
				.map(|n| n.to_owned())
				.unwrap_or_else(|| "nix-edit".into());
			let path = dir.path().join(base);
			std::fs::write(&path, contents).map_err(|e| e.to_string())?;
			std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o400))
				.map_err(|e| e.to_string())?;
			Some((dir, path))
		}
		None => None,
	};
	let program = args.remove(0);
	let target = copy
		.as_ref()
		.map_or_else(|| Path::new(file).to_owned(), |(_, path)| path.clone());
	let _ = std::io::stdout().flush();
	// `runProgram2`'s status is not checked.
	if let Err(e) = std::process::Command::new(&program)
		.args(&args)
		.arg(&target)
		.status()
	{
		return Err(format!("executing '{program}': {e}"));
	}
	Ok(copy.is_none())
}

/// The names of a set added to the scope, in the order `:ll` lists them.
/// CppNix orders a set by symbol, that is by when each name was first
/// created; names noxi never interned follow in lexicographic order.
pub async fn names_builtin(co: GenCo, value: Value) -> Result<Value, ErrorKind> {
	let value = generators::request_force(&co, value).await;
	if value.is_catchable() {
		return Ok(value);
	}
	let attrs = value.to_attrs()?;
	let mut names: Vec<_> = attrs
		.iter_sorted()
		.map(|(name, _)| {
			let order = NixString::intern_order(name.as_bytes()).unwrap_or(u32::MAX);
			(order, name.to_str_lossy().into_owned())
		})
		.collect();
	// The sort is stable, so uninterned names keep their lexicographic order.
	names.sort_by_key(|(order, _)| *order);
	let names: Vec<Value> = names
		.into_iter()
		.map(|(_, name)| Value::from(name))
		.collect();
	Ok(Value::List(names.into()))
}

/// The REPL's scope: hidden `let` layers over the user's fragments.
struct Session {
	options: Options,
	layers: Vec<String>,
	installables: Vec<(String, String)>,
	files: Vec<String>,
	flakes: Vec<String>,
	last_loaded: Option<Vec<String>>,
	/// Fragments of the base options (the installables' own sources).
	base_fragments: usize,
}

enum Outcome {
	Value(Value),
	Failed,
}

impl Session {
	fn derivation_command(&mut self, command: &str, arg: &str) -> Result<(), Failure> {
		let fragment = self.fragment(arg);
		let cwd = std::env::current_dir()?;
		let mut options = self.options.clone();
		options.strict = true;
		options.inputs = vec![format!(
			"{} (let d = {fragment}; in if builtins.isAttrs d && (d.type or null) == \"derivation\" then d.drvPath else null)",
			self.layers.join(" ")
		)];
		let Ok(evaluated) = instantiate::evaluate(&options, &cwd) else {
			return Ok(());
		};
		let Some(Value::String(path)) = evaluated.results.first() else {
			return Err(Failure::Error(
				"expression does not evaluate to a derivation, so I can't build it".into(),
			));
		};
		let store = evaluated
			.store
			.ok_or_else(|| Failure::Error("a writable store is required".into()))?;
		let drv = nix_compat::store_path::StorePath::from_absolute_path(path.as_bytes())
			.map_err(|e| e.to_string())?;
		if command == ":log" {
			let uri = crate::store::store_uri(options.store.as_deref(), &options.settings);
			super::inspection::write_build_log(
				store.as_ref(),
				&drv,
				&drv.to_absolute_path(),
				&uri,
				&options.settings,
			)?;
			println!();
			return Ok(());
		}
		let target = noxi_store::DerivedPath::Built {
			drv,
			outputs: Default::default(),
		};
		store.build_paths(std::slice::from_ref(&target))?;
		let outputs = super::expression::outputs(store.as_ref(), &target)?;
		println!("\nThis derivation produced the following outputs:");
		for (name, path) in outputs {
			let label = if command == ":bl" {
				let label = format!("./repl-result-{name}");
				store.add_perm_root(&path, &cwd.join(&label))?;
				label
			} else {
				name
			};
			println!("  {label} -> {}", path.to_absolute_path());
		}
		Ok(())
	}

	fn fragment(&mut self, text: &str) -> String {
		self.options.fragments.push(text.to_owned());
		format!("@@noxi-frag-{}@@", self.options.fragments.len() - 1)
	}

	fn evaluate(&self, body: &str) -> Result<Outcome, Failure> {
		let mut options = self.options.clone();
		options.inputs = vec![format!("{} ({body})", self.layers.join(" "))];
		match instantiate::evaluate(&options, &std::env::current_dir()?) {
			Ok(evaluated) => Ok(Outcome::Value(
				evaluated.results.into_iter().next().unwrap_or(Value::Null),
			)),
			Err(_) => Ok(Outcome::Failed),
		}
	}

	fn text(value: &Value) -> String {
		match value {
			Value::String(s) => s.to_str_lossy().into_owned(),
			_ => String::new(),
		}
	}

	/// `addAttrsToScope` for the hidden code `code`.
	fn add_attrs(&mut self, code: &str) -> Result<bool, Failure> {
		let Outcome::Value(Value::List(names)) =
			self.evaluate(&format!("__noxi_repl_names ({code})"))?
		else {
			return Ok(false);
		};
		let names: Vec<String> = names.iter().map(Self::text).collect();
		self.bind_attrs(code, names);
		Ok(true)
	}

	fn bind_attrs(&mut self, code: &str, names: Vec<String>) {
		let index = self.layers.len();
		let mut layer = format!("let __noxi_repl_{index} = ({code}); in let");
		let mut bound = false;
		for name in &names {
			if is_var_name(name) {
				layer.push_str(&format!(
					" {name} = __noxi_repl_get __noxi_repl_{index} \"{name}\";"
				));
				bound = true;
			}
		}
		if bound {
			layer.push_str(" in");
		} else {
			layer = format!("let __noxi_repl_{index} = ({code}); in");
		}
		self.layers.push(layer);
		notice(&format!("Added {} variables.", names.len()));
		// `lexicographicOrder`, while `:ll` keeps the set's own order.
		let mut sorted: Vec<&String> = names.iter().collect();
		sorted.sort();
		let shown: Vec<String> = sorted.iter().take(20).map(|n| attribute_name(n)).collect();
		notice(&shown.join(", "));
		if names.len() > 20 {
			notice(&format!("... and {} more; view with :ll", names.len() - 20));
		}
		self.last_loaded = Some(names);
	}

	fn load_file(&mut self, path: &str) -> Result<bool, Failure> {
		let target = if instantiate::is_lookup_path(path) {
			path.to_owned()
		} else {
			nix_string_literal(
				&instantiate::absolute_path(&std::env::current_dir()?, Path::new(path))
					.to_string_lossy(),
			)
		};
		self.add_attrs(&format!("__noxi_autoCall (import {target})"))
	}

	fn load_flake(&mut self, reference: &str) -> Result<bool, Failure> {
		if reference.is_empty() {
			print_error(
				"cannot use ':load-flake' without a path specified. (Use '.' for the current working directory.)",
			);
			return Ok(false);
		}
		self.add_attrs(&format!("__noxi_flake {}", nix_string_literal(reference)))
	}

	/// `loadFiles` and `loadFlakes` after `initEnv`.
	fn reload(&mut self, startup: bool) -> Result<bool, Failure> {
		self.layers.clear();
		self.options.fragments.truncate(self.base_fragments);
		for file in std::mem::take(&mut self.files) {
			notice(&format!(
				"Loading {}...",
				super::flake_init::quoted(Path::new(&file))
			));
			let _ = self.load_file(&file)?;
			self.files.push(file);
		}
		for (code, what) in self.installables.clone() {
			let Outcome::Value(value) = self.evaluate(&code)? else {
				if startup {
					return Ok(false);
				}
				continue;
			};
			notice(&format!("Loading installable '{what}'..."));
			if let Value::Attrs(attrs) = value {
				let names = attrs
					.iter_sorted()
					.map(|(name, _)| name.to_str_lossy().into_owned())
					.collect();
				self.bind_attrs(&code, names);
			} else {
				self.add_attrs(&code)?;
			}
		}
		if !startup {
			for flake in std::mem::take(&mut self.flakes) {
				notice(&format!("Loading flake '{flake}'..."));
				let _ = self.load_flake(&flake)?;
				self.flakes.push(flake);
			}
		}
		Ok(true)
	}
}

/// Whether rnix reports only a premature end of input, including inside a string.
fn incomplete(code: &str) -> bool {
	use rnix::SyntaxKind::{TOKEN_ERROR, TOKEN_STRING_CONTENT};

	let parsed = rnix::Root::parse(code);
	!parsed.errors().is_empty()
		&& parsed.errors().iter().all(|error| match error {
			rnix::ParseError::UnexpectedEOF | rnix::ParseError::UnexpectedEOFWanted(_) => true,
			// rnix lexes the unfinished tail of a string as TOKEN_ERROR.
			rnix::ParseError::UnexpectedWanted(TOKEN_ERROR, range, expected) => {
				usize::from(range.end()) == code.len() && expected.contains(&TOKEN_STRING_CONTENT)
			}
			_ => false,
		})
}

fn parses(code: &str) -> bool {
	rnix::Root::parse(code).errors().is_empty()
}

const HELP: &str = "The following commands are available:

  <expr>                       Evaluate and print expression
  <x> = <expr>                 Bind expression to variable
  :a, :add <expr>              Add attributes from resulting set to scope
  :b <expr>                    Build a derivation
  :bl <expr>                   Build a derivation, creating GC roots in the
                               working directory
  :e, :edit <expr>             Open package or function in $EDITOR
  :i <expr>                    Build derivation, then install result into
                               current profile
  :l, :load <path>             Load Nix expression and add it to scope
  :lf, :load-flake <ref>       Load Nix flake and add it to scope
  :ll, :last-loaded            Show most recently loaded variables added to scope
  :p, :print <expr>            Evaluate and print expression recursively
                               Strings are printed directly, without escaping.
  :q, :quit                    Exit nix-repl
  :r, :reload                  Reload all files
  :sh <expr>                   Build dependencies of derivation, then start
                               nix-shell
  :t <expr>                    Describe result of evaluation
  :u <expr>                    Build derivation, then start nix-shell
  :doc <expr>                  Show documentation of a builtin function
  :log <expr>                  Show logs for a derivation
  :te, :trace-enable [bool]    Enable, disable or toggle showing traces for
                               errors
  :?, :help                    Brings up this help menu
";

enum Line {
	Prompt,
	Incomplete,
	Quit,
}

fn process(session: &mut Session, input: &str) -> Result<Line, Failure> {
	let line = input.trim();
	if line.is_empty() {
		return Ok(Line::Prompt);
	}
	let (command, arg) = if line.starts_with(':') {
		match line.find([' ', '\n', '\r', '\t']) {
			Some(p) => (&line[..p], line[p..].trim()),
			None => (line, ""),
		}
	} else {
		("", line)
	};
	let evaluating = matches!(
		command,
		"" | ":a" | ":add" | ":t" | ":p" | ":print" | ":b" | ":bl" | ":log" | ":doc"
	);
	if evaluating && incomplete(arg) {
		return Ok(Line::Incomplete);
	}
	match command {
		":?" | ":help" => print!("{HELP}"),
		":q" | ":quit" => return Ok(Line::Quit),
		":a" | ":add" => {
			let fragment = session.fragment(arg);
			session.add_attrs(&fragment)?;
		}
		":l" | ":load" => {
			if session.load_file(arg)? {
				session.files.retain(|f| f != arg);
				session.files.push(arg.to_owned());
			}
		}
		":lf" | ":load-flake" => {
			if session.load_flake(arg)? {
				session.flakes.retain(|f| f != arg);
				session.flakes.push(arg.to_owned());
			}
		}
		":ll" | ":last-loaded" => match &session.last_loaded {
			Some(names) => {
				for name in names {
					println!("{name}");
				}
			}
			None => print_error("nothing has been loaded yet"),
		},
		":r" | ":reload" => {
			session.reload(false)?;
		}
		":t" => {
			let fragment = session.fragment(arg);
			if let Outcome::Value(value) =
				session.evaluate(&format!("__noxi_repl_type {fragment}"))?
			{
				println!("{}", Session::text(&value));
			}
		}
		":p" | ":print" => {
			let fragment = session.fragment(arg);
			if let Outcome::Value(value) =
				session.evaluate(&format!("__noxi_repl_print {fragment} (-1)"))?
			{
				let _ = value;
				println!();
			}
		}
		":te" | ":trace-enable" => {
			let showing = session.options.settings.get_bool("show-trace", false);
			let enable = match arg {
				"false" => false,
				"true" => true,
				"" => !showing,
				_ => {
					print_error(&format!("unexpected argument '{arg}' to {command}"));
					return Ok(Line::Prompt);
				}
			};
			println!(
				"{}",
				if enable {
					"showing error traces"
				} else {
					"not showing error traces"
				}
			);
			let _ = session
				.options
				.settings
				.set("show-trace", if enable { "true" } else { "false" });
		}
		":b" | ":bl" | ":log" => {
			if let Err(
				Failure::Usage(message) | Failure::Error(message) | Failure::Exit(_, message),
			) = session.derivation_command(command, arg)
			{
				print_error(&message);
			}
		}
		":e" | ":edit" => {
			let fragment = session.fragment(arg);
			let Outcome::Value(Value::Attrs(target)) =
				session.evaluate(&format!("__noxi_repl_edit {fragment}"))?
			else {
				return Ok(Line::Prompt);
			};
			if let Some(message) = target.select("error") {
				print_error(&Session::text(message));
			} else if target.select("missing").is_some() {
				print_error(&format!(
					"package '{arg}' has no source location information"
				));
			} else {
				let file = target.select("file").map(Session::text).unwrap_or_default();
				let line = match target.select("line") {
					Some(Value::Integer(line)) => *line,
					_ => 0,
				};
				match open_in_editor(&file, line) {
					// Files may have changed: `resetFileCache` and
					// `reloadFilesAndFlakes`.
					Ok(true) => {
						session.reload(false)?;
					}
					Ok(false) => {}
					Err(message) => print_error(&message),
				}
			}
		}
		":doc" => {
			let fragment = session.fragment(arg);
			let Outcome::Value(Value::Attrs(found)) =
				session.evaluate(&format!("__noxi_repl_doc {fragment}"))?
			else {
				return Ok(Line::Prompt);
			};
			if let Some(doc) = found.select("doc") {
				print_markdown(&noxi_eval::strip_indentation(&Session::text(doc)));
				return Ok(Line::Prompt);
			}
			if found.select("builtin").is_some() {
				print_error("the noxi repl does not have the documentation of builtins");
				return Ok(Line::Prompt);
			}
			// The value succeeded, so the set it was selected from does too.
			let fallback = match selection(arg) {
				Some((set, name)) => {
					let set = session.fragment(&set);
					match session.evaluate(&format!("__noxi_repl_attr_doc {set} {name}"))? {
						Outcome::Value(Value::Attrs(found)) => Some(found),
						_ => return Ok(Line::Prompt),
					}
				}
				None => None,
			};
			match fallback.as_ref().and_then(|found| {
				Some((
					found.select("name")?,
					found.select("pos")?,
					found.select("doc")?,
				))
			}) {
				Some((name, pos, doc)) => {
					let mut markdown = format!(
						"Attribute `{}`\n\n  … defined at {}\n\n",
						Session::text(name),
						Session::text(pos)
					);
					match doc {
						Value::String(doc) => markdown.push_str(&doc.to_str_lossy()),
						_ => markdown.push_str("No documentation found.\n\n"),
					}
					print_markdown(&markdown);
				}
				None => print_error("value does not have documentation"),
			}
		}
		":i" | ":sh" | ":u" => {
			print_error(&format!("the noxi repl does not support '{command}' yet"));
		}
		"" => {
			// `parseReplBindings`: bindings, or bindings with a final `;`.
			let bindings = if parses(&format!("{{ {line}\n}}")) {
				Some("")
			} else if parses(&format!("{{ {line}\n; }}")) {
				Some(";")
			} else {
				None
			};
			match bindings {
				Some(suffix) => {
					let fragment = session
						.fragment(line)
						.replace("@@noxi-frag-", "@@noxi-frag-raw-");
					let set = format!("{{ {fragment}{suffix} }}");
					let Outcome::Value(Value::List(names)) =
						session.evaluate(&format!("__noxi_repl_names {set}"))?
					else {
						return Ok(Line::Prompt);
					};
					let index = session.layers.len();
					let mut layer = format!("let __noxi_repl_{index} = {set}; in let");
					for name in names.iter().map(Session::text) {
						if is_var_name(&name) {
							layer.push_str(&format!(
								" {name} = __noxi_repl_get __noxi_repl_{index} \"{name}\";"
							));
						}
					}
					layer.push_str(" __noxi_repl_bound_{index} = null; in");
					session
						.layers
						.push(layer.replace("{index}", &index.to_string()));
				}
				None => {
					// Probe the binding grammar without a closing brace so it
					// can reach EOF inside an unfinished binding.
					if incomplete(&format!("{{ {line};")) {
						return Ok(Line::Incomplete);
					}
					let fragment = session.fragment(line);
					if let Outcome::Value(value) =
						session.evaluate(&format!("__noxi_repl_print {fragment} 1"))?
					{
						let _ = value;
						println!();
					}
				}
			}
		}
		command => print_error(&format!("unknown command '{command}'")),
	}
	Ok(Line::Prompt)
}

pub(super) fn run(mut parsed: Parsed) -> Result<ExitCode, Failure> {
	// The REPL owns the terminal; `repl.cc` suspends the logger while it
	// reads input, and noxi stops it for the whole session.
	nix_compat::log::logger::stop();
	let expr = parsed.value("expr").map(str::to_owned);
	let file = parsed.value("file").map(str::to_owned);
	let mut operands = std::mem::take(&mut parsed.operands);
	if operands.is_empty() && (expr.is_some() || file.is_some()) {
		operands.push(".".into());
	}
	parsed.flags.remove("expr");
	parsed.flags.remove("file");
	// The installables are composed below; a placeholder keeps the shared
	// option handling off its flake path, which needs the `flakes` feature.
	parsed
		.flags
		.insert("expr".into(), vec![vec!["null".into()]]);
	// `forceImpureByDefault`.
	if parsed.settings.get("pure-eval").is_none() {
		parsed
			.settings
			.set("pure-eval", "false")
			.map_err(|e| e.to_string())?;
	}
	let mut options = super::expression::options(&parsed, true)?;
	options.strict = false;
	options.json = false;
	options.read_write_mode = true;
	options.inputs.clear();
	options.fragments.clear();
	options.flake = Some(super::flakes::Request {
		operation: "outputs".into(),
		no_write: true,
		..Default::default()
	});
	let mut session = Session {
		options,
		layers: Vec::new(),
		installables: Vec::new(),
		files: Vec::new(),
		flakes: Vec::new(),
		last_loaded: None,
		base_fragments: 0,
	};
	for operand in &operands {
		let (root, what) = if let Some(expression) = &expr {
			let fragment = session.fragment(expression);
			let attr = if operand == "." { "" } else { operand.as_str() };
			let mut code = format!("({fragment})");
			for name in instantiate::parse_attr_path(attr).map_err(Failure::Usage)? {
				code = format!("({code}).{}", nix_string_literal(&name));
			}
			(code, attr.to_owned())
		} else if let Some(file) = &file {
			let attr = if operand == "." { "" } else { operand.as_str() };
			let target = if instantiate::is_lookup_path(file) {
				file.clone()
			} else {
				nix_string_literal(
					&instantiate::absolute_path(&std::env::current_dir()?, Path::new(file))
						.to_string_lossy(),
				)
			};
			let mut code = format!("(import {target})");
			for name in instantiate::parse_attr_path(attr).map_err(Failure::Usage)? {
				code = format!("(__noxi_select {code} {})", nix_string_literal(&name));
			}
			(format!("__noxi_autoCall {code}"), attr.to_owned())
		} else {
			let (reference, fragment) = operand.split_once('#').unwrap_or((operand, ""));
			let reference = nix_string_literal(reference);
			let candidate = nix_string_literal(fragment.strip_prefix('.').unwrap_or(fragment));
			(
				format!(
					"__noxi_flake_select (__noxi_flake {reference}) [ {candidate} ] (__noxi_flake_label {reference})"
				),
				format!("{operand}{}", if fragment.is_empty() { "#" } else { "" }),
			)
		};
		session.installables.push((root, what));
	}
	session.base_fragments = session.options.fragments.len();
	notice("Nix 2.35.2\nType :? for help.");
	if !session.reload(true)? {
		return Ok(ExitCode::FAILURE);
	}
	let interactive = std::io::stdin().is_terminal();
	let echo = std::env::var("_NIX_TEST_REPL_ECHO").is_ok_and(|v| v == "1");
	let mut stdin = std::io::stdin().lock();
	let mut input = String::new();
	loop {
		let prompt = if input.is_empty() {
			"nix-repl> "
		} else {
			"        > "
		};
		if interactive {
			print!("{prompt}");
			std::io::stdout().flush()?;
		}
		let mut line = String::new();
		if stdin.read_line(&mut line)? == 0 {
			println!();
			break;
		}
		let line = line.strip_suffix('\n').unwrap_or(&line);
		if echo {
			println!("{prompt}{line}");
		}
		input.push_str(line);
		input.push('\n');
		match process(&mut session, &input)? {
			Line::Quit => break,
			Line::Incomplete => continue,
			Line::Prompt => {}
		}
		input.clear();
		println!();
	}
	Ok(ExitCode::SUCCESS)
}

/// `nix eval`'s `ValuePrinter`: forcing, derivation paths, no colours, no
/// pretty printing and thrown errors shown as `«error: ...»` at every depth.
pub async fn eval_print_builtin(co: GenCo, value: Value) -> Result<Value, ErrorKind> {
	let mut printer = Printer {
		seen_attrs: HashSet::new(),
		seen_lists: HashSet::new(),
		out: Out {
			buffer: Some(String::new()),
			plain: true,
		},
		indent: String::new(),
		max_depth: usize::MAX,
		pretty: false,
		// The installable is forced before it is printed.
		throw_top: true,
	};
	match printer.print(&co, &value, 0).await? {
		Err(caught) => Ok(caught),
		Ok(()) => Ok(Value::from(printer.out.buffer.unwrap_or_default())),
	}
}

/// An attribute's value as the REPL binds it, without the attribute-selection
/// frame that a Nix selection would add to its errors.
pub async fn get_builtin(co: GenCo, set: Value, name: Value) -> Result<Value, ErrorKind> {
	let set = generators::request_force(&co, set).await;
	if set.is_catchable() {
		return Ok(set);
	}
	let name = name.to_contextful_str()?;
	match set.to_attrs()?.select(name.as_bytes()) {
		Some(value) => Ok(generators::request_force(&co, value.clone()).await),
		None => Err(ErrorKind::EvalError(format!(
			"attribute '{}' missing",
			name.to_str_lossy()
		))),
	}
}
