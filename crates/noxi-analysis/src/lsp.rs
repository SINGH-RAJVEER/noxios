//! `noxi lsp`: a language server over stdio.
//!
//! It serves the diagnostics of `noxi lint` (syntax, static checks,
//! ambiguous `with`, embedded shell), go-to-definition, hover and
//! completion. Definitions and completions follow imports and, in a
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

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Value as Json, json};

use crate::db::{self, Db, File, LineIndex};
use crate::diag::{Diagnostic, Severity};
use crate::ide::{Analysis, chain_before, first_error, repair};
use crate::interrupt;
use crate::scope::Scopes;

/// Read one message; `None` at the end of input.
fn read_message(input: &mut impl BufRead) -> Option<Json> {
	let mut length = None;
	loop {
		let mut line = String::new();
		if input.read_line(&mut line).ok()? == 0 {
			return None;
		}
		let line = line.trim_end();
		if line.is_empty() {
			break;
		}
		if let Some((name, value)) = line.split_once(':')
			&& name.eq_ignore_ascii_case("content-length")
		{
			length = value.trim().parse::<usize>().ok();
		}
	}
	let mut body = vec![0; length?];
	input.read_exact(&mut body).ok()?;
	Some(serde_json::from_slice(&body).unwrap_or(Json::Null))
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
	text: String,
	version: Json,
}

struct Server {
	documents: HashMap<String, Document>,
	/// Documents whose diagnostics are out of date, oldest first.
	stale: VecDeque<String>,
	output: Sender<Json>,
	shutdown: bool,
}

/// The parameters' document and its byte offset.
fn target(params: &Json) -> Option<(String, u32, u32)> {
	let uri = params.get("textDocument")?.get("uri")?.as_str()?.to_owned();
	let position = params.get("position")?;
	let line = position.get("line")?.as_u64()? as u32;
	let character = position.get("character")?.as_u64()? as u32;
	Some((uri, line, character))
}

impl Server {
	fn text(&self, uri: &str) -> Option<String> {
		match self.documents.get(uri) {
			Some(document) => Some(document.text.clone()),
			None => std::fs::read_to_string(uri_to_path(uri)?).ok(),
		}
	}

	/// The client is gone when the writer is; the reader then ends the server.
	fn send(&self, message: Json) {
		let _ = self.output.send(message);
	}

	fn publish(&self, uri: &str) {
		let Some(document) = self.documents.get(uri) else {
			return;
		};
		let text = &document.text;
		let store = db::Store::default();
		let db = Db::new(&store);
		let tree = db::parse(text);
		let file = db.add(uri_to_path(uri), text, tree.as_ref());
		let f = db.file(file);
		let diagnostics: Vec<Json> = crate::diagnostics(&db, file)
			.iter()
			.map(|d| diagnostic_json(&f, d))
			.collect();
		if interrupt::requested() {
			return;
		}
		self.send(json!({
			"jsonrpc": "2.0",
			"method": "textDocument/publishDiagnostics",
			"params": {"uri": uri, "version": document.version, "diagnostics": diagnostics},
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
		let text = self.text(&uri)?;
		let offset = LineIndex::new(&text).lsp_offset(&text, line, character);
		// Complete an attribute at the cursor; otherwise patch the buffer
		// where it stops parsing.
		let hole = if completing && chain_before(&text, offset).is_some() {
			offset
		} else {
			first_error(&text).unwrap_or(offset)
		};
		let repaired = repair(&text, hole)?;
		let store = db::Store::default();
		let db = Db::new(&store);
		let tree = db::parse(&repaired.text)?;
		let file = db.add(uri_to_path(&uri), &repaired.text, Some(&tree));
		let mut analysis = Analysis::new(&db, file)?;
		Some(f(&mut analysis, repaired.map(offset) as u32, &text, offset))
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
		let Some(text) = self.text(uri) else {
			return json!([]);
		};
		let store = db::Store::default();
		let db = Db::new(&store);
		let tree = db::parse(&text);
		let file = db.add(uri_to_path(uri), &text, tree.as_ref());
		let f = db.file(file);
		let lines = &f.lines;
		let offset_of = |pointer: &str| {
			let p = params.pointer(pointer)?;
			Some(lines.lsp_offset(
				&text,
				p.get("line")?.as_u64()? as u32,
				p.get("character")?.as_u64()? as u32,
			))
		};
		let (Some(start), Some(end)) = (offset_of("/range/start"), offset_of("/range/end")) else {
			return json!([]);
		};
		let mut actions = Vec::new();
		let edit = |edits: &[crate::diag::Edit]| {
			json!({"changes": {uri: edits.iter().map(|e| json!({
				"range": range(&f, e.range.clone()),
				"newText": e.text,
			})).collect::<Vec<_>>()}})
		};
		for diagnostic in crate::diagnostics(&db, file) {
			if diagnostic.range.end < start || diagnostic.range.start > end {
				continue;
			}
			if let Some(fix) = &diagnostic.fix {
				actions.push(json!({
					"title": fix.title,
					"kind": "quickfix",
					"diagnostics": [diagnostic_json(&f, &diagnostic)],
					"edit": edit(&fix.edits),
				}));
			}
		}
		if let Some(tree) = f.tree {
			let scopes = Scopes::new(tree);
			for with in crate::names::withs_at(&scopes, Some(start)) {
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
					if let Ok((edits, _)) = crate::names::rewrite(&scopes, with, style) {
						actions.push(
							json!({"title": title, "kind": "refactor.rewrite", "edit": edit(&edits)}),
						);
					}
				}
			}
		}
		Json::Array(actions)
	}

	fn handle(&mut self, message: &Json) -> Option<ExitCode> {
		let method = message
			.get("method")
			.and_then(Json::as_str)
			.unwrap_or_default()
			.to_owned();
		let id = message.get("id").cloned();
		let params = message.get("params").cloned().unwrap_or(Json::Null);
		let result: Result<Json, (i64, String)> = match method.as_str() {
			"initialize" => Ok(json!({
				"capabilities": {
					"textDocumentSync": {"openClose": true, "change": 1},
					"definitionProvider": true,
					"hoverProvider": true,
					"completionProvider": {"triggerCharacters": ["."]},
					"codeActionProvider": true,
				},
				"serverInfo": {"name": "noxi", "version": env!("CARGO_PKG_VERSION")},
			})),
			"initialized" | "textDocument/didSave" | "workspace/didChangeConfiguration" => {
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
							text: text.to_owned(),
							version: version(&params),
						},
					);
					self.mark_stale(uri);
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
					for change in changes {
						let Some(text) = change.get("text").and_then(Json::as_str) else {
							continue;
						};
						match change.get("range") {
							Some(r) => {
								let lines = LineIndex::new(&document.text);
								let at = |p: &str| {
									let p = r.pointer(p)?;
									Some(lines.lsp_offset(
										&document.text,
										p.get("line")?.as_u64()? as u32,
										p.get("character")?.as_u64()? as u32,
									))
								};
								if let (Some(start), Some(end)) = (at("/start"), at("/end"))
									&& start <= end
								{
									document.text.replace_range(start..end, text);
								}
							}
							None => document.text = text.to_owned(),
						}
					}
					document.version = version(&params);
					self.mark_stale(&uri);
				}
				return None;
			}
			"textDocument/didClose" => {
				if let Some(uri) = params.pointer("/textDocument/uri").and_then(Json::as_str) {
					self.documents.remove(uri);
					self.stale.retain(|u| u != uri);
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
			"shutdown" => {
				self.shutdown = true;
				Ok(Json::Null)
			}
			"exit" => {
				return Some(if self.shutdown {
					ExitCode::SUCCESS
				} else {
					ExitCode::FAILURE
				});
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
			Err((code, message)) => {
				json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
			}
		};
		self.send(response);
		None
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
	json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32800, "message": "request cancelled"}})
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
	/// pointless, and returns the answer to a waiting request it cancels.
	fn push(&self, message: Json) -> Option<Json> {
		let mut state = self.lock();
		let method = message
			.get("method")
			.and_then(Json::as_str)
			.unwrap_or_default();
		if method == "$/cancelRequest" {
			let id = message.pointer("/params/id")?;
			if let Some(at) = state
				.messages
				.iter()
				.position(|m| m.get("method").is_some() && m.get("id") == Some(id))
			{
				state.messages.remove(at);
				return Some(cancelled(id));
			}
			if matches!(&state.running, Running::Request(running) if running == id) {
				interrupt::set(true);
			}
			return None;
		}
		if let Running::Check { uri, yields } = &state.running {
			let (uri, yields) = (uri.clone(), *yields);
			let superseded = matches!(method, "textDocument/didChange" | "textDocument/didClose")
				&& message
					.pointer("/params/textDocument/uri")
					.and_then(Json::as_str)
					== Some(&uri);
			if superseded {
				state.yielded.remove(&uri);
				interrupt::set(true);
			} else if yields && message.get("id").is_some() && !interrupt::requested() {
				*state.yielded.entry(uri).or_default() += 1;
				interrupt::set(true);
			}
		}
		if method == "exit" {
			interrupt::set(true);
			state.closed = true;
		}
		state.messages.push_back(message);
		self.arrived.notify_one();
		None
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
		stale: VecDeque::new(),
		output,
		shutdown: false,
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
							server.send(json!({
								"jsonrpc": "2.0",
								"id": id,
								"error": {"code": -32603, "message": "internal error"},
							}));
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
			Work::Done => {
				return if server.shutdown {
					ExitCode::SUCCESS
				} else {
					ExitCode::FAILURE
				};
			}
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
			let mut input = std::io::stdin().lock();
			while let Some(message) = read_message(&mut input) {
				let exit = message.get("method").and_then(Json::as_str) == Some("exit");
				if let Some(answer) = queue.push(message) {
					let _ = output.send(answer);
				}
				if exit {
					break;
				}
			}
			drop(output);
			queue.close();
		});
	}
	let code = crate::with_stack(|| serve(&queue, output));
	// Let the last answers out, unless the client has stopped reading them.
	let _ = all_written.recv_timeout(Duration::from_secs(2));
	code
}
