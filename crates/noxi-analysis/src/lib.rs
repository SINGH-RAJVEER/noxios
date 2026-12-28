//! Static analysis of Nix code on the evaluator's own parser: name
//! resolution explanations, optional static checking, embedded-shell
//! diagnostics, an assisted rewrite of `with`, and a language server.
//!
//! The `noxi` executable dispatches these as noxi-native commands:
//! `noxi lint`, `noxi names`, `noxi fix --with` and `noxi lsp`.

pub mod builtins;
pub mod check;
pub mod db;
pub mod diag;
pub mod eval;
pub mod flake;
pub mod guard;
pub mod ide;
pub mod interpreter;
pub mod interrupt;
pub mod lsp;
pub mod merge;
pub mod names;
pub mod quoting;
pub mod reach;
pub mod rename;
pub mod scope;
pub mod search;
pub mod shell;
pub mod supply;
pub mod variables;
pub mod walk;
pub mod write;

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use db::{Db, File};
use diag::{Diagnostic, Severity};
use noxi_eval::syntax::ast::AstNode;
use scope::Scopes;

/// Run `f` on a thread with a large stack: the evaluator and the syntax
/// walks recurse as deep as the code they read.
pub fn with_stack<T: Send>(f: impl FnOnce() -> T + Send) -> T {
	std::thread::scope(|scope| {
		std::thread::Builder::new()
			.stack_size(256 << 20)
			.spawn_scoped(scope, f)
			.expect("spawn the analysis thread")
			.join()
			.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
	})
}

/// The range rnix gives a syntax error, or the end of the file.
fn parse_error_range(error: &rnix::ParseError, len: usize) -> std::ops::Range<usize> {
	use rnix::ParseError::*;
	let range = match error {
		Unexpected(r)
		| UnexpectedExtra(r)
		| UnexpectedWanted(_, r, _)
		| UnexpectedDoubleBind(r)
		| DuplicatedArgs(r, _) => Some(*r),
		_ => None,
	};
	range.map_or(len..len, |r| usize::from(r.start())..usize::from(r.end()))
}

/// Every diagnostic of one file.
pub fn diagnostics(db: &Db<'_>, file: db::FileId) -> Vec<Diagnostic> {
	let f = db.file(file);
	let mut out = Vec::new();
	match f.tree {
		None => {
			// Later errors are mostly consequences of the first, which is the
			// one CppNix reports.
			for error in rnix::Root::parse(f.src).errors().iter().take(1) {
				out.push(Diagnostic::new(
					parse_error_range(error, f.src.len()),
					Severity::Error,
					"parse-error",
					format!("syntax error: {error}"),
				));
			}
			out.extend(shell::check_unparsed(f.src, f.base.as_deref()));
		}
		Some(tree) => {
			let (findings, checked) = check::check(db, file, Scopes::new(tree));
			let scopes = &checked.names.scopes;
			out.extend(shell::check(scopes, &checked.supply, f.base.as_deref()));
			out.extend(findings);
			out.extend(names::lint(scopes, &checked.supply, &f));
		}
	}
	out.sort_by_key(|d| {
		(
			d.range.start,
			d.range.end,
			d.fix.is_none(),
			d.code != "shell-expansion",
		)
	});
	out.dedup_by(|b, a| a.range == b.range && a.code == b.code && a.message == b.message);
	// Where a name is looked up in something that is not a set, none of the
	// sets supplies it.
	let failed: Vec<_> = out
		.iter()
		.filter(|d| d.code == "select-non-set")
		.map(|d| d.range.clone())
		.collect();
	out.retain(|d| d.code != "ambiguous-with" || !failed.contains(&d.range));
	// Other findings about the same text are consequences of the misread
	// expansion. They decide whether it fails or only misses the point.
	let shell: Vec<_> = out
		.iter()
		.filter(|d| d.code == "shell-expansion")
		.map(|d| d.range.clone())
		.collect();
	let mut failing = Vec::new();
	out.retain(|d| {
		if d.code == "shell-expansion" || d.code == "parse-error" {
			return true;
		}
		let expansion = shell
			.iter()
			.find(|r| r.start <= d.range.start && d.range.end <= r.end);
		if let Some(expansion) = expansion
			&& d.severity == Severity::Error
		{
			failing.push(expansion.clone());
		}
		expansion.is_none()
	});
	for diagnostic in &mut out {
		if diagnostic.code == "shell-expansion" && failing.contains(&diagnostic.range) {
			diagnostic.severity = Severity::Error;
		}
	}
	out
}

/// The Nix files under `path`. `visited` holds the real paths of the
/// directories read so far, so links that lead back to one end there.
fn nix_files(path: &Path, visited: &mut HashSet<PathBuf>, out: &mut Vec<PathBuf>) {
	if path.is_dir() {
		let real = path.canonicalize().unwrap_or_else(|_| path.to_owned());
		if !visited.insert(real) {
			return;
		}
		let Ok(entries) = std::fs::read_dir(path) else {
			return;
		};
		let mut entries: Vec<_> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
		entries.sort();
		for entry in entries {
			let hidden = entry
				.file_name()
				.is_some_and(|n| n.to_string_lossy().starts_with('.'));
			if !hidden {
				nix_files(&entry, visited, out);
			}
		}
	} else if path.extension().is_some_and(|e| e == "nix") {
		out.push(path.to_owned());
	}
}

const LINT_USAGE: &str = "usage: noxi lint [--json] [--only CODE[,CODE...]] PATH...

Check Nix files without evaluating them. Errors are names, shapes and shell
expansions that fail whenever the code is evaluated. Warnings are the same
faults where a condition may keep the code from being evaluated, ambiguous
`with` use, and strings that Nix and the shell read differently.";

fn lint(args: Vec<String>) -> ExitCode {
	let mut json = false;
	let mut only: Option<Vec<String>> = None;
	let mut paths = Vec::new();
	let mut args = args.into_iter();
	while let Some(arg) = args.next() {
		match arg.as_str() {
			"--json" => json = true,
			"--only" => match args.next() {
				Some(codes) => only = Some(codes.split(',').map(str::to_owned).collect()),
				None => {
					eprintln!("{LINT_USAGE}");
					return ExitCode::from(2);
				}
			},
			"--help" | "-h" => {
				println!("{LINT_USAGE}");
				return ExitCode::SUCCESS;
			}
			flag if flag.starts_with('-') => {
				eprintln!("noxi lint: unknown option '{flag}'\n{LINT_USAGE}");
				return ExitCode::from(2);
			}
			_ => paths.push(PathBuf::from(arg)),
		}
	}
	if paths.is_empty() {
		eprintln!("{LINT_USAGE}");
		return ExitCode::from(2);
	}
	let mut files = Vec::new();
	let mut visited = HashSet::new();
	for path in &paths {
		if !path.exists() {
			eprintln!(
				"noxi lint: cannot read '{}': no such file or directory",
				shown(path)
			);
			return ExitCode::from(2);
		}
		nix_files(path, &mut visited, &mut files);
	}
	with_stack(move || {
		let (mut errors, mut warnings, mut unparsed) = (0, 0, 0);
		let mut reports = Vec::new();
		let stdout = std::io::stdout();
		let mut stdout = stdout.lock();
		for path in &files {
			let store = db::Store::default();
			let db = Db::new(&store);
			let Some(file) = db.load_root(path) else {
				eprintln!("noxi lint: cannot read '{}'", shown(path));
				continue;
			};
			let f = db.file(file);
			if f.tree.is_none() {
				unparsed += 1;
			}
			for diagnostic in diagnostics(&db, file) {
				if only
					.as_ref()
					.is_some_and(|o| !o.iter().any(|c| c == diagnostic.code))
				{
					continue;
				}
				match diagnostic.severity {
					Severity::Error => errors += 1,
					Severity::Warning => warnings += 1,
				}
				if json {
					reports.push(diagnostic.to_json(&f));
				} else {
					let _ = write!(stdout, "{}", diagnostic.render(&f));
				}
			}
		}
		if json {
			let _ = writeln!(
				stdout,
				"{}",
				serde_json::json!({
					"files": files.len(),
					"unparsed": unparsed,
					"errors": errors,
					"warnings": warnings,
					"diagnostics": reports,
				})
			);
		}
		eprintln!(
			"noxi lint: {errors} error{}, {warnings} warning{} in {} file{}{}",
			if errors == 1 { "" } else { "s" },
			if warnings == 1 { "" } else { "s" },
			files.len(),
			if files.len() == 1 { "" } else { "s" },
			if unparsed > 0 {
				format!(" ({unparsed} with syntax errors)")
			} else {
				String::new()
			}
		);
		if errors > 0 {
			ExitCode::FAILURE
		} else {
			ExitCode::SUCCESS
		}
	})
}

/// Split `FILE:LINE:COLUMN`.
fn file_position(arg: &str) -> Option<(PathBuf, Option<(usize, usize)>)> {
	let mut parts = arg.rsplitn(3, ':');
	let last = parts.next()?;
	let middle = parts.next();
	let first = parts.next();
	match (
		first,
		middle.map(str::parse::<usize>),
		last.parse::<usize>(),
	) {
		(Some(file), Some(Ok(line)), Ok(column)) => {
			Some((PathBuf::from(file), Some((line, column))))
		}
		_ => Some((PathBuf::from(arg), None)),
	}
}

/// A file name for a message on the terminal.
fn shown(path: &Path) -> String {
	diag::printable(&path.display().to_string())
}

fn report_parse_errors(db: &Db<'_>, file: db::FileId) -> ExitCode {
	let f = db.file(file);
	for diagnostic in diagnostics(db, file) {
		eprint!("{}", diagnostic.render(&f));
	}
	ExitCode::FAILURE
}

const NAMES_USAGE: &str = "usage: noxi names [--json] FILE:LINE:COLUMN

Explain the name at a position: which binding, builtin or `with` supplies it,
which bindings it shadows, and why.";

fn names_command(args: Vec<String>) -> ExitCode {
	let json = args.iter().any(|a| a == "--json");
	if args.iter().any(|a| a == "--help" || a == "-h") {
		println!("{NAMES_USAGE}");
		return ExitCode::SUCCESS;
	}
	let positional: Vec<_> = args.iter().filter(|a| !a.starts_with("--")).collect();
	let [target] = positional.as_slice() else {
		eprintln!("{NAMES_USAGE}");
		return ExitCode::from(2);
	};
	let Some((path, Some((line, column)))) = file_position(target) else {
		eprintln!("noxi names: expected FILE:LINE:COLUMN, got '{target}'\n{NAMES_USAGE}");
		return ExitCode::from(2);
	};
	with_stack(move || {
		let store = db::Store::default();
		let db = Db::new(&store);
		let Some(file) = db.load_root(&path) else {
			eprintln!("noxi names: cannot read '{}'", shown(&path));
			return ExitCode::from(2);
		};
		let f = db.file(file);
		let Some(tree) = f.tree else {
			eprintln!("noxi names: '{}' has syntax errors", shown(&path));
			return report_parse_errors(&db, file);
		};
		let Some(offset) = f.lines.offset_of_line_col(f.src, line, column) else {
			eprintln!(
				"noxi names: {}:{line}:{column} is outside the file",
				shown(&path)
			);
			return ExitCode::FAILURE;
		};
		let scopes = Scopes::new(tree);
		let supply = supply::Supply::new(&db, &scopes);
		match names::explain(&scopes, &supply, &f, offset) {
			Some((text, value)) => {
				if json {
					println!("{value}");
				} else {
					print!("{}", diag::printable(&text));
				}
				ExitCode::SUCCESS
			}
			None => {
				eprintln!("noxi names: no name at {}:{line}:{column}", shown(&path));
				ExitCode::FAILURE
			}
		}
	})
}

const FIX_USAGE: &str =
	"usage: noxi fix --with [--style inherit|select] [--write] FILE[:LINE:COLUMN]

Rewrite `with` scopes into explicit names: `let inherit (x) a b; in ...`
(inherit, the default) or `x.a` at each use (select). With a position only
the innermost `with` around it is rewritten. A `with` is left alone when a
name in it could also come from another `with` and the file does not say
which attributes their sets have. Prints the result, or writes it in place
with --write.";

fn fix(args: Vec<String>) -> ExitCode {
	let mut with = false;
	let mut write = false;
	let mut style = names::Style::Inherit;
	let mut target = None;
	let mut args = args.into_iter();
	while let Some(arg) = args.next() {
		match arg.as_str() {
			"--with" => with = true,
			"--write" => write = true,
			"--style" => match args.next().as_deref() {
				Some("inherit") => style = names::Style::Inherit,
				Some("select") => style = names::Style::Select,
				_ => {
					eprintln!("noxi fix: --style takes 'inherit' or 'select'\n{FIX_USAGE}");
					return ExitCode::from(2);
				}
			},
			"--help" | "-h" => {
				println!("{FIX_USAGE}");
				return ExitCode::SUCCESS;
			}
			flag if flag.starts_with('-') => {
				eprintln!("noxi fix: unknown option '{flag}'\n{FIX_USAGE}");
				return ExitCode::from(2);
			}
			_ if target.is_none() => target = Some(arg),
			_ => {
				eprintln!("{FIX_USAGE}");
				return ExitCode::from(2);
			}
		}
	}
	let (Some(target), true) = (target, with) else {
		eprintln!("{FIX_USAGE}");
		return ExitCode::from(2);
	};
	let Some((path, position)) = file_position(&target) else {
		eprintln!("{FIX_USAGE}");
		return ExitCode::from(2);
	};
	// Only the thread that writes takes signals, which it holds as well while
	// it replaces the file.
	let held = write::Held::new();
	with_stack(|| {
		held.released();
		fix_with(&path, position, style, write)
	})
}

/// A `with` that `noxi fix` works on.
struct Target {
	/// Its place in the file as it was.
	place: String,
	/// Its offset in the text so far.
	offset: usize,
	outcome: Result<String, String>,
}

/// Whether the text at `offset` goes away with one of the `chosen` rewrites.
fn within(chosen: &[(usize, scope::ScopeId, names::Rewrite)], offset: usize) -> bool {
	chosen
		.iter()
		.filter_map(|(_, _, rewrite)| rewrite.removed.as_ref())
		.any(|range| range.contains(&offset))
}

fn fix_with(
	path: &Path,
	position: Option<(usize, usize)>,
	style: names::Style,
	write: bool,
) -> ExitCode {
	let Ok(original) = std::fs::read_to_string(path) else {
		eprintln!("noxi fix: cannot read '{}'", shown(path));
		return ExitCode::from(2);
	};
	let mut text = original.clone();
	let mut targets: Option<Vec<Target>> = None;
	// The targets whose rewrite does not keep the meaning of the text so far.
	let mut rejected: Vec<usize> = Vec::new();
	// Each pass applies the rewrites that fit together, or rejects some, or is
	// the last. A rewrite can also make the one around it possible.
	loop {
		let store = db::Store::default();
		let db = Db::new(&store);
		let Some(tree) = db::parse(&text) else {
			let file = db.add(Some(path.to_owned()), &text, None);
			eprintln!("noxi fix: '{}' has syntax errors", shown(path));
			return report_parse_errors(&db, file);
		};
		let file = db.add(Some(path.to_owned()), &text, Some(&tree));
		let f: File<'_> = db.file(file);
		let scopes = Scopes::new(&tree);
		let start_of = |scope| {
			let node = scopes.with_node(scope).expect("a `with` scope");
			usize::from(node.text_range().start())
		};
		let targets = match &mut targets {
			Some(targets) => targets,
			none => {
				let offset = match position {
					Some((line, column)) => {
						let Some(offset) = f.lines.offset_of_line_col(&text, line, column) else {
							eprintln!(
								"noxi fix: {}:{line}:{column} is outside the file",
								shown(path)
							);
							return ExitCode::FAILURE;
						};
						Some(offset)
					}
					None => None,
				};
				let mut found = names::withs_at(&scopes, offset);
				found.sort_by_key(|scope| start_of(*scope));
				if found.is_empty() {
					eprintln!(
						"noxi fix: no `with` {}",
						if offset.is_some() {
							"around that position"
						} else {
							"in the file"
						}
					);
					return ExitCode::FAILURE;
				}
				none.insert(
					found
						.into_iter()
						.map(|scope| {
							let offset = start_of(scope);
							let (line, column) = f.line_col(offset);
							Target {
								place: format!("{}:{line}:{column}", shown(path)),
								offset,
								outcome: Err(String::new()),
							}
						})
						.collect(),
				)
			}
		};
		let supply = supply::Supply::new(&db, &scopes);
		let at: std::collections::HashMap<usize, scope::ScopeId> = names::withs_at(&scopes, None)
			.into_iter()
			.map(|scope| (start_of(scope), scope))
			.collect();
		let mut chosen: Vec<(usize, scope::ScopeId, names::Rewrite)> = Vec::new();
		// Outer ones come first, so what is inside a removed set is known.
		for (index, target) in targets.iter_mut().enumerate() {
			if target.outcome.is_ok() || rejected.contains(&index) || within(&chosen, target.offset)
			{
				continue;
			}
			let Some(&with) = at.get(&target.offset) else {
				target.outcome = Err("the analysis lost track of it".to_owned());
				continue;
			};
			match names::rewrite(&scopes, &supply, &text, with, style) {
				Ok(rewrite) if chosen.iter().any(|(_, _, other)| other.overlaps(&rewrite)) => {
					target.outcome = Err("it overlaps another rewrite".to_owned());
				}
				Ok(rewrite) => chosen.push((index, with, rewrite)),
				Err(reason) => target.outcome = Err(reason),
			}
		}
		if chosen.is_empty() {
			break;
		}
		let apply = |chosen: &[(usize, scope::ScopeId, names::Rewrite)]| {
			let edits: Vec<diag::Edit> = chosen
				.iter()
				.flat_map(|(_, _, rewrite)| rewrite.edits.iter().cloned())
				.collect();
			let replaced: Vec<scope::ScopeId> = chosen.iter().map(|(_, with, _)| *with).collect();
			names::apply_checked(&text, &scopes, &supply, &edits, &replaced)
				.map(|result| (result, edits))
		};
		let mut applied = apply(&chosen);
		if applied.is_err() {
			// One of them does not keep the meaning. The others may.
			for one in std::mem::take(&mut chosen) {
				let one = [one];
				match apply(&one) {
					Ok(result) => {
						applied = Ok(result);
						chosen.extend(one);
						break;
					}
					Err(reason) => {
						rejected.push(one[0].0);
						targets[one[0].0].outcome = Err(reason);
					}
				}
			}
		}
		let Ok((result, edits)) = applied else {
			// The next pass tries what the rejected ones were in the way of.
			continue;
		};
		rejected.clear();
		for target in targets.iter_mut() {
			if target.outcome.is_err() && within(&chosen, target.offset) {
				target.outcome = Ok("it is removed with the `with` around it".to_owned());
			}
			target.offset = names::moved_offset(&edits, target.offset);
		}
		for (index, _, rewrite) in chosen {
			targets[index].outcome = Ok(rewrite.note);
		}
		text = result;
		if targets.iter().all(|target| target.outcome.is_ok()) {
			break;
		}
	}
	let mut refused = false;
	for target in targets.iter().flatten() {
		match &target.outcome {
			Ok(note) => eprintln!(
				"rewrote `with` at {}: {}",
				target.place,
				diag::printable(note)
			),
			Err(reason) => {
				refused = true;
				eprintln!(
					"kept `with` at {}: {}",
					target.place,
					diag::printable(reason)
				);
			}
		}
	}
	if !write {
		print!("{text}");
	} else if text == original {
		eprintln!("noxi fix: nothing to write");
	} else if let Err(error) = write::replace(path, &original, &text) {
		eprintln!(
			"noxi fix: '{}' was not written and is unchanged: {error}",
			shown(path)
		);
		return ExitCode::FAILURE;
	} else {
		eprintln!("wrote {}", shown(path));
	}
	if refused {
		ExitCode::FAILURE
	} else {
		ExitCode::SUCCESS
	}
}

/// Run a noxi-native analysis command: `lint`, `names`, `fix` or `lsp`.
pub fn main(command: &str, args: Vec<String>) -> ExitCode {
	match command {
		"lint" => lint(args),
		"names" => names_command(args),
		"fix" => fix(args),
		"lsp" => lsp::main(args),
		_ => {
			eprintln!("noxi: unknown analysis command '{command}'");
			ExitCode::from(2)
		}
	}
}
