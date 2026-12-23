//! `noxi lsp`: a language server over stdio.
//!
//! It serves the diagnostics of `noxi lint` (syntax, static checks,
//! ambiguous `with`, embedded shell), go-to-definition, hover, completion,
//! and references and renames within a file. An open document is read from
//! its buffer, also by the documents that import it, and those are checked
//! again when it changes. Definitions and completions follow imports and, in a
//! `flake.nix` with a `flake.lock`, the locked inputs in the store, so
//! `inputs.nixpkgs.lib.` completes the library of the pinned Nixpkgs. Inputs
//! that are not in the store are not fetched.
//!
//! Three threads share the work. The reader takes messages off the input as
//! they arrive, whatever the others are doing, and cancels or interrupts work
//! that is no longer wanted. The analysis thread applies changes and answers
//! requests in order; it checks a document only when no message is waiting,
//! so a burst of changes is checked once, in its last state. The writer sends
//! the results, so a client that reads slowly holds up neither of them.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, Read as _, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Value as Json, json};

use crate::db::{self, Db, File, LineIndex, OpenFile, OpenFiles};
use crate::diag::{Diagnostic, Severity};
use crate::ide::{Analysis, Repaired, chain_before, first_error, repair};
use crate::interrupt;
use crate::rename;
use crate::scope::Scopes;
use crate::supply::Supply;

/// The longest message the server takes, far above any Nix file.
const MAX_MESSAGE: u64 = 64 << 20;

/// The longest header line the server takes.
const MAX_HEADER: u64 = 8 << 10;

enum Incoming {
	Message(Json),
	/// Not a message, but the next one can be read.
	Invalid(&'static str),
	/// Where the next message starts is not known.
	Lost(&'static str),
	End,
}

/// Read one message.
fn read_message(input: &mut impl BufRead) -> Incoming {
	let mut length = None;
	let mut headers = false;
	loop {
		let mut line = Vec::new();
		match input.by_ref().take(MAX_HEADER).read_until(b'\n', &mut line) {
			Ok(1..) => {}
			_ => return Incoming::End,
		}
		if line.last() != Some(&b'\n') {
			return if line.len() as u64 == MAX_HEADER {
				Incoming::Lost("a header line is too long")
			} else {
				Incoming::End
			};
		}
		let line = String::from_utf8_lossy(&line);
		let line = line.trim_end();
		if line.is_empty() {
			if headers {
				break;
			}
			continue;
		}
		headers = true;
		if let Some((name, value)) = line.split_once(':')
			&& name.trim().eq_ignore_ascii_case("content-length")
		{
			length = match value.trim().parse::<u64>() {
				Ok(length) if length <= MAX_MESSAGE => Some(length),
				Ok(_) => return Incoming::Lost("the message is too long"),
				Err(_) => return Incoming::Lost("Content-Length is not a number"),
			};
		}
	}
	let Some(length) = length else {
		return Incoming::Lost("a message has no Content-Length");
	};
	// The buffer grows with what arrives, not with what the header claims.
	let mut body = Vec::new();
	match input.by_ref().take(length).read_to_end(&mut body) {
		Ok(read) if read as u64 == length => {}
		_ => return Incoming::End,
	}
	match serde_json::from_slice(&body) {
		Ok(message) => Incoming::Message(message),
		Err(_) => Incoming::Invalid("the message is not JSON"),
	}
}

fn error(id: &Json, code: i64, message: &str) -> Json {
	json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn write_message(output: &mut impl Write, message: &Json) -> std::io::Result<()> {
	let body = message.to_string();
	write!(output, "Content-Length: {}\r\n\r\n{body}", body.len())?;
	output.flush()
}

fn decode_percent(s: &str) -> String {
	let bytes = s.as_bytes();
	let mut out = Vec::with_capacity(bytes.len());
	let mut i = 0;
	while i < bytes.len() {
		if bytes[i] == b'%'
			&& i + 3 <= bytes.len()
			&& let Some(byte) = std::str::from_utf8(&bytes[i + 1..i + 3])
				.ok()
				.and_then(|hex| u8::from_str_radix(hex, 16).ok())
		{
			out.push(byte);
			i += 3;
		} else {
			out.push(bytes[i]);
			i += 1;
		}
	}
	String::from_utf8_lossy(&out).into_owned()
}

pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
	uri.strip_prefix("file://")
		.map(|p| PathBuf::from(decode_percent(p)))
}

pub fn path_to_uri(path: &std::path::Path) -> String {
	let mut out = String::from("file://");
	for byte in path.to_string_lossy().bytes() {
		if byte.is_ascii_alphanumeric() || b"/-_.~+".contains(&byte) {
			out.push(byte as char);
		} else {
			out.push_str(&format!("%{byte:02X}"));
		}
	}
	out
}

fn position(lines: &LineIndex, src: &str, offset: usize) -> Json {
	let (line, character) = lines.lsp_position(src, offset);
	json!({"line": line, "character": character})
}

fn range(file: &File<'_>, range: std::ops::Range<usize>) -> Json {
	json!({
		"start": position(&file.lines, file.src, range.start),
		"end": position(&file.lines, file.src, range.end),
	})
}

fn diagnostic_json(file: &File<'_>, diagnostic: &Diagnostic) -> Json {
	let mut message = diagnostic.message.clone();
	for note in &diagnostic.notes {
		message.push_str("\nnote: ");
		message.push_str(note);
	}
	json!({
		"range": range(file, diagnostic.range.clone()),
		"severity": match diagnostic.severity { Severity::Error => 1, Severity::Warning => 2 },
		"code": diagnostic.code,
		"source": "noxi",
		"message": message,
	})
}

struct Document {
	path: Option<PathBuf>,
	open: Rc<OpenFile>,
	version: Json,
	/// The files its last check read or looked for.
	imports: HashSet<PathBuf>,
}

/// How far the client is with the protocol's `initialize` and `shutdown`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
	Starting,
	Running,
	ShutDown,
}

struct Server {
	documents: HashMap<String, Document>,
	/// The texts of `documents` that have a path.
	open: Rc<OpenFiles>,
	/// Documents whose diagnostics are out of date, oldest first.
	stale: VecDeque<String>,
	output: Sender<Json>,
	phase: Phase,
	/// The client can be asked to report changed files.
	watches: bool,
}

/// The parameters' document and position.
fn target(params: &Json) -> Option<(String, u32, u32)> {
	let uri = params.get("textDocument")?.get("uri")?.as_str()?.to_owned();
	let position = params.get("position")?;
	let line = position.get("line")?.as_u64()? as u32;
	let character = position.get("character")?.as_u64()? as u32;
	Some((uri, line, character))
}

impl Server {
	/// The document with this URI, or the file if it is not open.
	fn text(&self, uri: &str) -> Option<Rc<OpenFile>> {
		match self.documents.get(uri) {
			Some(document) => Some(document.open.clone()),
			None => {
				let text = std::fs::read_to_string(uri_to_path(uri)?).ok()?;
				Some(Rc::new(OpenFile::new(text)))
			}
		}
	}

	fn store(&self) -> db::Store {
		db::Store::with_open(self.open.clone())
	}

	/// Note that a document was opened, changed or closed.
	fn documents_changed(&mut self, uri: &str) {
		self.open = Rc::new(
			self.documents
				.values()
				.filter_map(|document| {
					let path = document.path.as_deref()?;
					Some((db::identity(path), document.open.clone()))
				})
				.collect(),
		);
		if let Some(path) = uri_to_path(uri) {
			self.mark_importers_stale(&path);
		}
	}

	/// Check again the open documents that read the file at `path`.
	fn mark_importers_stale(&mut self, path: &Path) {
		let identity = db::identity(path);
		// An import of a directory that had no `default.nix` asked for the
		// directory, and a link changes which file an import finds.
		let directory = identity
			.parent()
			.filter(|_| identity.ends_with("default.nix"));
		let link = path.is_symlink();
		let mut importers: Vec<String> = self
			.documents
			.iter()
			.filter(|(_, document)| {
				link && !document.imports.is_empty()
					|| document.imports.contains(&identity)
					|| directory.is_some_and(|directory| document.imports.contains(directory))
			})
			.map(|(uri, _)| uri.clone())
			.collect();
		importers.sort();
		for uri in importers {
			self.mark_stale(&uri);
		}
	}

	/// The client is gone when the writer is; the reader then ends the server.
	fn send(&self, message: Json) {
		let _ = self.output.send(message);
	}

	fn publish(&mut self, uri: &str) {
		let store = self.store();
		let Some(document) = self.documents.get_mut(uri) else {
			return;
		};
		let db = Db::new(&store);
		let file = db.add_open(document.path.clone(), &document.open);
		let f = db.file(file);
		let diagnostics: Vec<Json> = crate::diagnostics(&db, file)
			.iter()
			.map(|d| diagnostic_json(&f, d))
			.collect();
		if interrupt::requested() {
			return;
		}
		document.imports = db.asked();
		let version = document.version.clone();
		self.send(json!({
			"jsonrpc": "2.0",
			"method": "textDocument/publishDiagnostics",
			"params": {"uri": uri, "version": version, "diagnostics": diagnostics},
		}));
	}

	/// Run `f` on an analysis of the document at a position, repaired so it
	/// parses while the user is typing.
	fn at<T>(
		&self,
		params: &Json,
		completing: bool,
		f: impl FnOnce(&mut Analysis<'_, '_>, u32, &str, usize) -> T,
	) -> Option<T> {
		let (uri, line, character) = target(params)?;
		let open = self.text(&uri)?;
		let text = &open.text;
		let offset = LineIndex::new(text).lsp_offset(text, line, character);
		let (open, repaired) = if open.parses() {
			(open.clone(), Repaired::unchanged())
		} else {
			// Complete an attribute at the cursor; otherwise patch the buffer
			// where it stops parsing.
			let hole = if completing && chain_before(text, offset).is_some() {
				offset
			} else {
				first_error(text).unwrap_or(offset)
			};
			let mut repaired = repair(text, hole)?;
			let text = std::mem::take(&mut repaired.text);
			(Rc::new(OpenFile::new(text)), repaired)
		};
		let store = self.store();
		let db = Db::new(&store);
		let file = db.add_open(uri_to_path(&uri), &open);
		let mut analysis = Analysis::new(&db, file)?;
		Some(f(&mut analysis, repaired.map(offset) as u32, text, offset))
	}

	/// Run `f` on the names of the document at a position, if it parses.
	fn names_at<T>(
		&self,
		params: &Json,
		f: impl FnOnce(&Scopes<'_>, &File<'_>, &str, u32) -> T,
	) -> Option<T> {
		let (uri, line, character) = target(params)?;
		let open = self.text(&uri)?;
		let store = self.store();
		let db = Db::new(&store);
		let file = db.file(db.add_open(uri_to_path(&uri), &open));
		let offset = file.lines.lsp_offset(file.src, line, character);
		let scopes = Scopes::new(file.tree?);
		Some(f(&scopes, &file, &uri, offset as u32))
	}

	fn references(&self, params: &Json) -> Json {
		let declaration = params
			.pointer("/context/includeDeclaration")
			.and_then(Json::as_bool)
			.unwrap_or(true);
		self.names_at(params, |scopes, file, uri, offset| {
			rename::references(scopes, offset, declaration)
				.into_iter()
				.map(|found| json!({"uri": uri, "range": text_range(file, found)}))
				.collect()
		})
		.unwrap_or(Json::Null)
	}

	fn prepare_rename(&self, params: &Json) -> Result<Json, (i64, String)> {
		self.names_at(params, |scopes, file, _, offset| {
			rename::prepare(scopes, offset)
				.map(|(range, name)| json!({"range": text_range(file, range), "placeholder": name}))
		})
		.unwrap_or_else(|| Err(UNPARSED.to_owned()))
		.map_err(|reason| (REQUEST_FAILED, reason))
	}

	fn rename(&self, params: &Json) -> Result<Json, (i64, String)> {
		let Some(new) = params.get("newName").and_then(Json::as_str) else {
			return Err((-32602, "`newName` is missing".to_owned()));
		};
		self.names_at(params, |scopes, file, uri, offset| {
			rename::rename(scopes, file.src, offset, new)
				.map(|edits| workspace_edit(file, uri, &edits))
		})
		.unwrap_or_else(|| Err(UNPARSED.to_owned()))
		.map_err(|reason| (REQUEST_FAILED, reason))
	}

	fn location(analysis: &Analysis<'_, '_>, loc: crate::eval::Loc) -> Option<Json> {
		let file = analysis.db.file(loc.file);
		let path = file.path.clone()?;
		Some(json!({
			"uri": path_to_uri(&path),
			"range": range(&file, usize::from(loc.range.start())..usize::from(loc.range.end())),
		}))
	}

	fn code_actions(&self, params: &Json) -> Json {
		let Some(uri) = params.pointer("/textDocument/uri").and_then(Json::as_str) else {
			return json!([]);
		};
		let Some(open) = self.text(uri) else {
			return json!([]);
		};
		let text = &open.text;
		let store = self.store();
		let db = Db::new(&store);
		let file = db.add_open(uri_to_path(uri), &open);
		let f = db.file(file);
		let lines = &f.lines;
		let offset_of = |pointer: &str| {
			let p = params.pointer(pointer)?;
			Some(lines.lsp_offset(
				text,
				p.get("line")?.as_u64()? as u32,
				p.get("character")?.as_u64()? as u32,
			))
		};
		let (Some(start), Some(end)) = (offset_of("/range/start"), offset_of("/range/end")) else {
			return json!([]);
		};
		let mut actions = Vec::new();
		for diagnostic in crate::diagnostics(&db, file) {
			if diagnostic.range.end < start || diagnostic.range.start > end {
				continue;
			}
			if let Some(fix) = &diagnostic.fix {
				actions.push(json!({
					"title": fix.title,
					"kind": "quickfix",
					"diagnostics": [diagnostic_json(&f, &diagnostic)],
					"edit": workspace_edit(&f, uri, &fix.edits),
				}));
			}
		}
		if let Some(tree) = f.tree {
			let scopes = Scopes::new(tree);
			let withs = crate::names::withs_at(&scopes, Some(start));
			let supply = match withs.is_empty() {
				true => Supply::empty(&scopes),
				false => Supply::new(&db, &scopes),
			};
			for with in withs {
				for (style, title) in [
					(
						crate::names::Style::Inherit,
						"Rewrite `with` as `let inherit (...) ...; in`",
					),
					(
						crate::names::Style::Select,
						"Rewrite `with` as qualified names",
					),
				] {
					let rewrite = crate::names::rewrite(&scopes, &supply, text, with, style);
					if let Ok(rewrite) = rewrite
						&& crate::names::apply_checked(
							text,
							&scopes,
							&supply,
							&rewrite.edits,
							&[with],
						)
						.is_ok()
					{
						actions.push(json!({
							"title": title,
							"kind": "refactor.rewrite",
							"edit": workspace_edit(&f, uri, &rewrite.edits),
						}));
					}
				}
			}
		}
		Json::Array(actions)
	}

	fn handle(&mut self, message: &Json) -> Option<ExitCode> {
		let id = message.get("id").cloned();
		let Some(method) = message.get("method").and_then(Json::as_str) else {
			// An answer to a request of the server has no method.
			let answer = message.get("result").is_some() || message.get("error").is_some();
			if !answer {
				self.send(error(
					&id.unwrap_or(Json::Null),
					INVALID_REQUEST,
					"the message is not a request",
				));
			}
			return None;
		};
		let refusal = match (self.phase, method) {
			(_, "exit") => None,
			(Phase::Starting, "initialize") => None,
			(Phase::Starting, _) => Some((-32002, "the server is not initialized")),
			(Phase::Running, "initialize") => {
				Some((INVALID_REQUEST, "the server is already initialized"))
			}
			(Phase::Running, _) => None,
			(Phase::ShutDown, _) => Some((INVALID_REQUEST, "the server is shut down")),
		};
		if let Some((code, reason)) = refusal {
			if let Some(id) = &id {
				self.send(error(id, code, reason));
			}
			return None;
		}
		let params = message.get("params").cloned().unwrap_or(Json::Null);
		let result: Result<Json, (i64, String)> = match method {
			"initialize" => {
				self.phase = Phase::Running;
				self.watches = params
					.pointer("/capabilities/workspace/didChangeWatchedFiles/dynamicRegistration")
					.and_then(Json::as_bool)
					.unwrap_or(false);
				Ok(json!({
				"capabilities": {
					"textDocumentSync": {"openClose": true, "change": 1, "save": true},
					"definitionProvider": true,
					"referencesProvider": true,
					"renameProvider": {"prepareProvider": true},
					"hoverProvider": true,
					"completionProvider": {"triggerCharacters": ["."]},
					"codeActionProvider": true,
				},
				"serverInfo": {"name": "noxi", "version": env!("CARGO_PKG_VERSION")},
				}))
			}
			"initialized" => {
				if self.watches {
					self.send(json!({
						"jsonrpc": "2.0",
						"id": "noxi-watch-files",
						"method": "client/registerCapability",
						"params": {"registrations": [{
							"id": "noxi-watch-files",
							"method": "workspace/didChangeWatchedFiles",
							"registerOptions": {"watchers": [{"globPattern": "**/*.nix"}]},
						}]},
					}));
				}
				return None;
			}
			// The buffer of an open document was already read.
			"textDocument/didSave" => {
				if let Some(uri) = params.pointer("/textDocument/uri").and_then(Json::as_str)
					&& !self.documents.contains_key(uri)
					&& let Some(path) = uri_to_path(uri)
				{
					self.mark_importers_stale(&path);
				}
				return None;
			}
			"workspace/didChangeWatchedFiles" => {
				let changes = params.get("changes").and_then(Json::as_array);
				for change in changes.into_iter().flatten() {
					let uri = change.get("uri").and_then(Json::as_str);
					if let Some(path) = uri.and_then(uri_to_path) {
						self.mark_importers_stale(&path);
					}
				}
				return None;
			}
			"textDocument/didOpen" => {
				let document = params.get("textDocument");
				if let (Some(uri), Some(text)) = (
					document.and_then(|d| d.get("uri")).and_then(Json::as_str),
					document.and_then(|d| d.get("text")).and_then(Json::as_str),
				) {
					self.documents.insert(
						uri.to_owned(),
						Document {
							path: uri_to_path(uri),
							open: Rc::new(OpenFile::new(text.to_owned())),
							version: version(&params),
							imports: HashSet::new(),
						},
					);
					self.mark_stale(uri);
					self.documents_changed(uri);
				}
				return None;
			}
			"textDocument/didChange" => {
				let uri = params
					.pointer("/textDocument/uri")
					.and_then(Json::as_str)
					.unwrap_or_default()
					.to_owned();
				if let (Some(document), Some(changes)) = (
					self.documents.get_mut(&uri),
					params.get("contentChanges").and_then(Json::as_array),
				) {
					let mut current = document.open.text.clone();
					for change in changes {
						let Some(text) = change.get("text").and_then(Json::as_str) else {
							continue;
						};
						match change.get("range") {
							Some(r) => {
								let lines = LineIndex::new(&current);
								let at = |p: &str| {
									let p = r.pointer(p)?;
									Some(lines.lsp_offset(
										&current,
										p.get("line")?.as_u64()? as u32,
										p.get("character")?.as_u64()? as u32,
									))
								};
								if let (Some(start), Some(end)) = (at("/start"), at("/end"))
									&& start <= end
								{
									current.replace_range(start..end, text);
								}
							}
							None => current = text.to_owned(),
						}
					}
					document.open = Rc::new(OpenFile::new(current));
					document.version = version(&params);
					self.mark_stale(&uri);
					self.documents_changed(&uri);
				}
				return None;
			}
			"textDocument/didClose" => {
				if let Some(uri) = params.pointer("/textDocument/uri").and_then(Json::as_str) {
					self.documents.remove(uri);
					self.stale.retain(|u| u != uri);
					self.documents_changed(uri);
					self.send(json!({
						"jsonrpc": "2.0",
						"method": "textDocument/publishDiagnostics",
						"params": {"uri": uri, "diagnostics": []},
					}));
				}
				return None;
			}
			"textDocument/definition" => Ok(self
				.at(&params, false, |analysis, offset, _, _| {
					let locations: Vec<Json> = analysis
						.definition(offset)
						.into_iter()
						.filter_map(|loc| Self::location(analysis, loc))
						.collect();
					Json::Array(locations)
				})
				.unwrap_or(Json::Null)),
			"textDocument/hover" => Ok(self
				.at(&params, false, |analysis, offset, _, _| {
					analysis
						.hover(offset)
						.map(|text| json!({"contents": {"kind": "markdown", "value": text}}))
						.unwrap_or(Json::Null)
				})
				.unwrap_or(Json::Null)),
			"textDocument/completion" => Ok(self
				.at(&params, true, |analysis, offset, text, original| {
					let chain = chain_before(text, original);
					let items: Vec<Json> = analysis
						.complete(offset, chain)
						.into_iter()
						.map(|c| json!({"label": c.label, "kind": c.kind, "detail": c.detail}))
						.collect();
					json!({"isIncomplete": false, "items": items})
				})
				.unwrap_or_else(|| json!({"isIncomplete": false, "items": []}))),
			"textDocument/codeAction" => Ok(self.code_actions(&params)),
			"textDocument/references" => Ok(self.references(&params)),
			"textDocument/prepareRename" => self.prepare_rename(&params),
			"textDocument/rename" => self.rename(&params),
			"shutdown" => {
				self.phase = Phase::ShutDown;
				Ok(Json::Null)
			}
			"exit" => {
				return Some(self.exit_code());
			}
			_ if id.is_none() => return None,
			other => Err((-32601, format!("method not found: {other}"))),
		};
		let id = id?;
		if interrupt::requested() {
			self.send(cancelled(&id));
			return None;
		}
		let response = match result {
			Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
			Err((code, message)) => error(&id, code, &message),
		};
		self.send(response);
		None
	}

	fn exit_code(&self) -> ExitCode {
		if self.phase == Phase::ShutDown {
			ExitCode::SUCCESS
		} else {
			ExitCode::FAILURE
		}
	}

	fn mark_stale(&mut self, uri: &str) {
		if !self.stale.iter().any(|u| u == uri) {
			self.stale.push_back(uri.to_owned());
		}
	}
}

/// The version of the document a notification is about.
fn version(params: &Json) -> Json {
	params
		.pointer("/textDocument/version")
		.cloned()
		.unwrap_or(Json::Null)
}

fn cancelled(id: &Json) -> Json {
	error(id, -32800, "request cancelled")
}

/// A message with neither the form nor the place of a request.
const INVALID_REQUEST: i64 = -32600;

/// The request is right, but cannot be done for the reason given.
const REQUEST_FAILED: i64 = -32803;

const PARSE_ERROR: i64 = -32700;

const UNPARSED: &str = "the file has syntax errors";

fn text_range(file: &File<'_>, found: rnix::TextRange) -> Json {
	range(file, usize::from(found.start())..usize::from(found.end()))
}

fn workspace_edit(file: &File<'_>, uri: &str, edits: &[crate::diag::Edit]) -> Json {
	let edits: Vec<Json> = edits
		.iter()
		.map(|edit| json!({"range": range(file, edit.range.clone()), "newText": edit.text}))
		.collect();
	json!({"changes": {uri: edits}})
}

/// What the analysis thread is doing.
#[derive(Default)]
enum Running {
	#[default]
	Nothing,
	/// Answering the request with this id.
	Request(Json),
	/// Checking this document. `yields` is whether it gives way to requests.
	Check { uri: String, yields: bool },
}

#[derive(Default)]
struct State {
	messages: VecDeque<Json>,
	running: Running,
	/// How often requests interrupted the check of each document since the
	/// document last changed or its check last finished.
	yielded: HashMap<String, u32>,
	/// The input ended, or the client asked the server to exit.
	closed: bool,
}

/// The messages on their way from the reader to the analysis thread.
#[derive(Default)]
struct Queue {
	state: Mutex<State>,
	arrived: Condvar,
}

/// Closes the queue when the reader ends, be it by a panic.
struct CloseOnDrop<'q>(&'q Queue);

impl Drop for CloseOnDrop<'_> {
	fn drop(&mut self) {
		self.0.close();
	}
}

/// How often requests may interrupt the check of one document before it is
/// allowed to finish.
const YIELDS: u32 = 3;

enum Work {
	Message(Json),
	Check(String),
	Done,
}

impl Queue {
	fn lock(&self) -> MutexGuard<'_, State> {
		self.state.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Take a message from the reader. Interrupts running work that it makes
	/// pointless, and returns the answers to waiting requests it cancels.
	fn push(&self, message: Json) -> Vec<Json> {
		let mut state = self.lock();
		let method = message
			.get("method")
			.and_then(Json::as_str)
			.unwrap_or_default();
		if method == "$/cancelRequest" {
			let Some(id) = message.pointer("/params/id") else {
				return Vec::new();
			};
			if let Some(at) = state
				.messages
				.iter()
				.position(|m| m.get("method").is_some() && m.get("id") == Some(id))
			{
				state.messages.remove(at);
				return vec![cancelled(id)];
			}
			if matches!(&state.running, Running::Request(running) if running == id) {
				interrupt::set(true);
			}
			return Vec::new();
		}
		let message_uri = message
			.pointer("/params/textDocument/uri")
			.and_then(Json::as_str);
		let changes = matches!(method, "textDocument/didChange" | "textDocument/didClose");
		if let Running::Check {
			uri: running,
			yields,
		} = &state.running
		{
			let (running, yields) = (running.clone(), *yields);
			let superseded = changes && message_uri == Some(running.as_str());
			if superseded {
				state.yielded.remove(&running);
				interrupt::set(true);
			} else if yields && (changes || message.get("id").is_some()) && !interrupt::requested()
			{
				*state.yielded.entry(running).or_default() += 1;
				interrupt::set(true);
			}
		}
		// A completion or hover for a text that has changed since is of no use,
		// and with a client that does not cancel them they would pile up.
		let mut answers = Vec::new();
		if changes && let Some(uri) = message_uri {
			state.messages.retain(|waiting| {
				let superseded = matches!(
					waiting.get("method").and_then(Json::as_str),
					Some("textDocument/completion" | "textDocument/hover")
				) && waiting
					.pointer("/params/textDocument/uri")
					.and_then(Json::as_str)
					== Some(uri);
				match waiting.get("id") {
					Some(id) if superseded => {
						answers.push(error(id, -32801, "the document changed"));
						false
					}
					_ => true,
				}
			});
		}
		if method == "exit" {
			interrupt::set(true);
			state.closed = true;
		}
		state.messages.push_back(message);
		self.arrived.notify_one();
		answers
	}

	fn close(&self) {
		self.lock().closed = true;
		self.arrived.notify_one();
	}

	/// The next thing to do: the oldest message, or else a stale document.
	fn next(&self, stale: &mut VecDeque<String>) -> Work {
		let mut state = self.lock();
		if let Running::Check { uri, .. } = std::mem::take(&mut state.running)
			&& !interrupt::requested()
		{
			state.yielded.remove(&uri);
		}
		loop {
			interrupt::set(false);
			if let Some(message) = state.messages.pop_front() {
				state.running = match message.get("id") {
					Some(id) => Running::Request(id.clone()),
					None => Running::Nothing,
				};
				return Work::Message(message);
			}
			if let Some(uri) = stale.pop_front() {
				state.running = Running::Check {
					uri: uri.clone(),
					yields: state.yielded.get(&uri).is_none_or(|&n| n < YIELDS),
				};
				return Work::Check(uri);
			}
			state.running = Running::Nothing;
			if state.closed {
				return Work::Done;
			}
			state = self
				.arrived
				.wait(state)
				.unwrap_or_else(PoisonError::into_inner);
		}
	}
}

/// Answer messages and check documents until the input ends.
fn serve(queue: &Queue, output: Sender<Json>) -> ExitCode {
	let mut server = Server {
		documents: HashMap::new(),
		open: Rc::default(),
		stale: VecDeque::new(),
		output,
		phase: Phase::Starting,
		watches: false,
	};
	loop {
		match queue.next(&mut server.stale) {
			Work::Message(message) => {
				let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
					server.handle(&message)
				}));
				match outcome {
					Ok(Some(code)) => return code,
					Ok(None) => {}
					Err(_) => {
						// Answer the request that failed so the client does not wait.
						if let Some(id) = message.get("id") {
							server.send(error(id, -32603, "internal error"));
						}
					}
				}
			}
			Work::Check(uri) => {
				let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
					server.publish(&uri);
				}));
				if interrupt::requested() {
					server.mark_stale(&uri);
				}
			}
			Work::Done => return server.exit_code(),
		}
	}
}

fn write_all(messages: &Receiver<Json>) {
	let mut output = std::io::stdout().lock();
	for message in messages {
		if write_message(&mut output, &message).is_err() {
			return;
		}
	}
}

pub fn main(args: Vec<String>) -> ExitCode {
	if args.iter().any(|a| a == "--help" || a == "-h") {
		println!(
			"usage: noxi lsp\n\nServe the language server protocol over standard input and output."
		);
		return ExitCode::SUCCESS;
	}
	if let Some(arg) = args.iter().find(|a| *a != "--stdio") {
		eprintln!("noxi lsp: unknown argument '{arg}'; the server speaks over stdio");
		return ExitCode::from(2);
	}
	let queue = Arc::new(Queue::default());
	let (output, messages) = channel::<Json>();
	let (written, all_written) = channel::<()>();
	// The reader and the writer may be blocked on the client when the server
	// ends, so nothing waits for them to return.
	std::thread::spawn(move || {
		write_all(&messages);
		let _ = written.send(());
	});
	{
		let queue = queue.clone();
		let output = output.clone();
		std::thread::spawn(move || {
			// However the reader ends, the server ends after it.
			let queue = CloseOnDrop(&queue);
			let mut input = std::io::stdin().lock();
			loop {
				let message = match read_message(&mut input) {
					Incoming::Message(message) => message,
					Incoming::Invalid(reason) => {
						let _ = output.send(error(&Json::Null, PARSE_ERROR, reason));
						continue;
					}
					Incoming::Lost(reason) => {
						let _ = output.send(error(&Json::Null, PARSE_ERROR, reason));
						break;
					}
					Incoming::End => break,
				};
				let exit = message.get("method").and_then(Json::as_str) == Some("exit");
				for answer in queue.0.push(message) {
					let _ = output.send(answer);
				}
				if exit {
					break;
				}
			}
			drop(output);
		});
	}
	let code = crate::with_stack(|| serve(&queue, output));
	// Let the last answers out, unless the client has stopped reading them.
	let _ = all_written.recv_timeout(Duration::from_secs(2));
	code
}
