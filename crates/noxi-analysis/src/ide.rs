//! Navigation, hover and completion over one document and the files it
//! imports, for the language server.

use noxi_eval::syntax::Tree;
use noxi_eval::syntax::ast::{self, AstNode};

use crate::db::{Db, FileId};
use crate::eval::{EnvId, Eval, Loc, Value};
use crate::scope::{Resolution, ScopeId, Scopes, builtin_names, static_attr};
use crate::walk::env_at;

/// Evaluation steps for one editor request.
const FUEL: u64 = 400_000;

/// The deepest node of `tree` containing `offset`.
pub fn node_at<'a>(tree: &'a Tree<'a>, offset: u32) -> ast::AnyNode<'a> {
	let mut found = tree.expr().any();
	let mut current = found;
	'down: loop {
		for child in current.child_nodes() {
			let range = child.text_range();
			if u32::from(range.start()) <= offset && offset <= u32::from(range.end()) {
				found = child;
				current = child;
				continue 'down;
			}
		}
		return found;
	}
}

/// The doc comment (`/** ... */`) or line comments right before `offset`.
pub fn doc_comment(src: &str, offset: usize) -> Option<String> {
	let before = src[..offset].trim_end();
	if let Some(body) = before.strip_suffix("*/") {
		let start = body.rfind("/*")?;
		let text = &body[start + 2..];
		let text = text.strip_prefix('*')?;
		let stripped = noxi_eval::strip_indentation(text);
		let trimmed = stripped.trim();
		return (!trimmed.is_empty()).then(|| trimmed.to_owned());
	}
	let mut lines = Vec::new();
	for line in before.lines().rev() {
		let line = line.trim();
		match line.strip_prefix('#') {
			Some(comment) => lines.push(comment.strip_prefix(' ').unwrap_or(comment).to_owned()),
			None => break,
		}
	}
	// Only comments that end on the line before the definition.
	let gap = &src[before.len()..offset];
	if lines.is_empty() || gap.matches('\n').count() > 1 {
		return None;
	}
	lines.reverse();
	Some(lines.join("\n"))
}

/// The node as a path that names a file: `./a.nix` or `<nixpkgs>`.
fn path_literal<'a>(node: ast::AnyNode<'a>) -> Option<ast::Expr<'a>> {
	match node.cast::<ast::Expr>()? {
		path @ (ast::Expr::PathRel(_) | ast::Expr::PathAbs(_) | ast::Expr::PathSearch(_)) => {
			Some(path)
		}
		_ => None,
	}
}

/// Which `with` sets supply a name, as far as the editor can tell.
struct Supplied<'a> {
	/// The innermost set known to have it, and where it defines it.
	from: Option<(ast::Expr<'a>, Option<Loc>)>,
	/// Sets that may have it and would take precedence.
	unknown: Vec<ast::Expr<'a>>,
}

pub struct Analysis<'a, 'd> {
	pub db: &'d Db<'a>,
	pub file: FileId,
	pub tree: &'a Tree<'a>,
	pub scopes: Scopes<'a>,
	pub eval: Eval<'a, 'd>,
}

impl<'a, 'd> Analysis<'a, 'd> {
	pub fn new(db: &'d Db<'a>, file: FileId) -> Option<Self> {
		let tree = db.file(file).tree?;
		let mut eval = Eval::new(db, true);
		if let Some(path) = db.file(file).path
			&& let Some(inputs) = crate::flake::inputs_for(&path)
		{
			eval.inputs = Some(inputs.into_iter().map(|i| i.input).collect());
		}
		Some(Self {
			db,
			file,
			tree,
			scopes: Scopes::new(tree),
			eval,
		})
	}

	fn env_at(&mut self, offset: u32) -> (ast::AnyNode<'a>, EnvId) {
		self.eval.refuel(FUEL);
		env_at(&mut self.eval, self.tree.expr(), offset)
	}

	/// The value of `root.attr1.attr2...` at `offset`.
	fn value_of_chain(&mut self, offset: u32, root: &str, attrs: &[String]) -> Value<'a> {
		let (_, env) = self.env_at(offset);
		self.eval.refuel(FUEL);
		let mut value = self.eval.lookup(root, env);
		for attr in attrs {
			value = self.eval.select(value, std::slice::from_ref(attr));
		}
		value
	}

	/// The value an expression has where it is.
	fn value_of(&mut self, expr: ast::Expr<'a>) -> Value<'a> {
		let (_, env) = self.env_at(u32::from(expr.text_range().start()));
		self.eval.refuel(FUEL);
		self.eval.eval(expr, env)
	}

	/// Where attribute `name` of `value` is defined, following `inherit`.
	fn field_loc(&mut self, value: &Value<'a>, name: &str) -> Option<Loc> {
		let Value::Set(set) = value else { return None };
		let field = self.eval.set(*set).fields.get(name)?.clone();
		self.eval.refuel(FUEL);
		self.eval.origin(field.thunk).or(field.loc)
	}

	/// The definitions of what is at `offset`.
	pub fn definition(&mut self, offset: u32) -> Vec<Loc> {
		let node = node_at(self.tree, offset);
		let this = self.file;
		let here = move |range| Loc { file: this, range };
		// A path or `<name>`: the file it names.
		if let Some(path) = path_literal(node) {
			if let Value::Path(Some(path)) = self.value_of(path)
				&& let Some(file) = self.db.load(&path)
			{
				return vec![Loc {
					file,
					range: rnix::TextRange::empty(0.into()),
				}];
			}
			return Vec::new();
		}
		// An attribute of a selection, `inherit (x)` or a binding.
		if let Some(attr) = node.cast::<ast::Attr>()
			&& let Some(parent) = node.parent()
		{
			if let Some(path) = parent.cast::<ast::Attrpath>()
				&& let Some(select) = path.parent().and_then(|p| p.cast::<ast::Select>())
				&& let Some(base) = select.expr()
			{
				let mut value = self.value_of(base);
				for a in path.attrs() {
					let Some(name) = static_attr(&a) else { break };
					if a == attr {
						return self.field_loc(&value, &name).into_iter().collect();
					}
					self.eval.refuel(FUEL);
					value = self.eval.select(value, &[name]);
				}
				return Vec::new();
			}
			if let Some(inherit) = parent.cast::<ast::Inherit>()
				&& let Some(from) = inherit.from().and_then(|f| f.expr())
			{
				let value = self.value_of(from);
				return static_attr(&attr)
					.and_then(|name| self.field_loc(&value, &name))
					.into_iter()
					.collect();
			}
		}
		let Some(reference) = self.scopes.reference_at(offset) else {
			return Vec::new();
		};
		let name = reference.name.to_owned();
		match reference.resolution.clone() {
			Resolution::Lexical(def) => vec![here(self.scopes.defs[def].range)],
			Resolution::With(candidates) => {
				let supplied = self.supplied(&name, &candidates);
				match supplied.from {
					Some((_, Some(loc))) => vec![loc],
					Some((namespace, None)) => vec![here(namespace.text_range())],
					None => supplied
						.unknown
						.iter()
						.map(|namespace| here(namespace.text_range()))
						.collect(),
				}
			}
			Resolution::Global | Resolution::Unbound => Vec::new(),
		}
	}

	/// Which of the `with` scopes `candidates`, innermost first, supplies
	/// `name`.
	fn supplied(&mut self, name: &str, candidates: &[ScopeId]) -> Supplied<'a> {
		let mut unknown = Vec::new();
		for &scope in candidates {
			let with = self.scopes.with_node(scope);
			let Some(namespace) = with.and_then(|with| with.namespace()) else {
				continue;
			};
			let value = self.value_of(namespace);
			let (has, complete) = match &value {
				Value::Set(set) => {
					let set = self.eval.set(*set);
					(set.fields.contains_key(name), set.complete)
				}
				_ => (false, false),
			};
			if has {
				let loc = self.field_loc(&value, name);
				return Supplied {
					from: Some((namespace, loc)),
					unknown,
				};
			}
			if !complete {
				unknown.push(namespace);
			}
		}
		Supplied {
			from: None,
			unknown,
		}
	}

	/// A description of the location `loc` with its doc comment.
	fn describe_loc(&self, loc: Loc) -> String {
		let file = self.db.file(loc.file);
		let start = usize::from(loc.range.start());
		let (line, column) = file.line_col(start);
		let text = file.src.lines().nth(line - 1).unwrap_or_default().trim();
		let mut out = format!(
			"```nix\n{text}\n```\nDefined at {}:{line}:{column}",
			file.display()
		);
		// Doc comments sit right before the name that is bound.
		if let Some(doc) = doc_comment(file.src, start) {
			out.push_str("\n\n");
			out.push_str(&doc);
		}
		out
	}

	pub fn hover(&mut self, offset: u32) -> Option<String> {
		let node = node_at(self.tree, offset);
		let attr_name = node.cast::<ast::Attr>().is_some()
			&& node.parent().is_some_and(|p| {
				p.cast::<ast::Attrpath>().is_some()
					|| p.cast::<ast::Inherit>().is_some_and(|i| i.from().is_some())
			});
		if attr_name || path_literal(node).is_some() {
			let locs = self.definition(offset);
			let loc = locs.first()?;
			let name = node.text();
			return Some(format!("**{name}**\n\n{}", self.describe_loc(*loc)));
		}
		let reference = self.scopes.reference_at(offset)?;
		let name = reference.name.to_owned();
		match reference.resolution.clone() {
			Resolution::Lexical(def) => {
				let d = &self.scopes.defs[def];
				let kind = d.kind.describe();
				let range = d.range;
				let (_, withs) = self.scopes.candidates(&name, reference.scope);
				let mut out = format!(
					"**{name}**: {kind}{}\n\n{}",
					if d.inherited { " (inherited)" } else { "" },
					self.describe_loc(Loc {
						file: self.file,
						range
					})
				);
				if !withs.is_empty() {
					out.push_str(&format!(
						"\n\nThis binding takes precedence over {} enclosing `with` scope{}.",
						withs.len(),
						if withs.len() == 1 { "" } else { "s" }
					));
				}
				Some(out)
			}
			Resolution::Global => Some(format!(
				"**{name}**: builtin, in scope everywhere; no `with` can replace it"
			)),
			Resolution::With(candidates) => {
				let supplied = self.supplied(&name, &candidates);
				let with =
					|set: &ast::Expr<'_>| format!("`with {};`", crate::diag::snippet(set.text()));
				let unknown: Vec<String> = supplied.unknown.iter().map(with).collect();
				let unknown = unknown.join(" or ");
				let mut out = match supplied.from {
					Some((set, _)) if unknown.is_empty() => {
						format!("**{name}**: supplied by {}", with(&set))
					}
					Some((set, _)) => format!(
						"**{name}**: supplied by {}, unless the set of {unknown} inside it has the attribute too",
						with(&set)
					),
					None if unknown.is_empty() => {
						format!("**{name}**: no `with` set in scope has this attribute")
					}
					None => {
						format!("**{name}**: supplied by {unknown}, if its set has the attribute")
					}
				};
				for loc in self.definition(offset) {
					out.push_str("\n\n");
					out.push_str(&self.describe_loc(loc));
				}
				Some(out)
			}
			Resolution::Unbound => Some(format!("**{name}**: undefined variable")),
		}
	}

	/// Completions at `offset`. `chain` is the selection being typed,
	/// `root.attr1...`, before the attribute under the cursor, if any.
	pub fn complete(
		&mut self,
		offset: u32,
		chain: Option<(String, Vec<String>)>,
	) -> Vec<Completion> {
		let mut out = Vec::new();
		if let Some((root, attrs)) = chain {
			let scope = self.scopes.scope_at(offset);
			if root == "builtins"
				&& attrs.is_empty()
				&& self.scopes.resolve(&root, scope) == Resolution::Global
			{
				let mut names: Vec<_> = builtin_names().collect();
				names.sort_unstable();
				names.dedup();
				return names
					.into_iter()
					.map(|name| Completion {
						label: name.to_owned(),
						kind: 3,
						detail: Some("builtin".to_owned()),
					})
					.collect();
			}
			let value = self.value_of_chain(offset, &root, &attrs);
			if let Value::Set(set) = value {
				let fields: Vec<_> = self
					.eval
					.set(set)
					.fields
					.iter()
					.map(|(name, field)| (name.clone(), field.loc))
					.collect();
				for (name, loc) in fields {
					out.push(Completion {
						label: name,
						kind: 5,
						detail: loc.map(|loc| self.loc_text(loc)),
					});
				}
			}
			return out;
		}
		let (_, env) = self.env_at(offset);
		let mut seen = std::collections::HashSet::new();
		for name in self.eval.bound_names(env) {
			if seen.insert(name.clone()) {
				out.push(Completion {
					label: name,
					kind: 6,
					detail: Some("binding".to_owned()),
				});
			}
		}
		for set in self.eval.with_sets(env) {
			self.eval.refuel(FUEL);
			if let Value::Set(set) = self.eval.force(set) {
				let names: Vec<String> = self.eval.set(set).fields.keys().cloned().collect();
				for name in names {
					if seen.insert(name.clone()) {
						out.push(Completion {
							label: name,
							kind: 5,
							detail: Some("from `with`".to_owned()),
						});
					}
				}
			}
		}
		let globals = ["true", "false", "null", "builtins"]
			.into_iter()
			.chain(noxi_eval::global_builtin_names().iter().copied())
			.filter(|g| !g.starts_with("__"));
		for name in globals {
			if seen.insert(name.to_owned()) {
				out.push(Completion {
					label: name.to_owned(),
					kind: 3,
					detail: Some("builtin".to_owned()),
				});
			}
		}
		for keyword in [
			"let", "in", "with", "inherit", "rec", "if", "then", "else", "assert", "or",
		] {
			out.push(Completion {
				label: keyword.to_owned(),
				kind: 14,
				detail: None,
			});
		}
		out
	}

	pub fn loc_text(&self, loc: Loc) -> String {
		let file = self.db.file(loc.file);
		let (line, column) = file.line_col(usize::from(loc.range.start()));
		format!("{}:{line}:{column}", file.display())
	}
}

pub struct Completion {
	pub label: String,
	/// The protocol's `CompletionItemKind`.
	pub kind: u32,
	pub detail: Option<String>,
}

/// The selection being typed before `offset`: `a.b.` gives `("a", ["b"])`
/// and the prefix of the attribute under the cursor.
pub fn chain_before(src: &str, offset: usize) -> Option<(String, Vec<String>)> {
	let before = &src[..offset];
	let is_name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '\'' | '-');
	let prefix_start = before.trim_end_matches(is_name).len();
	let rest = before[..prefix_start].strip_suffix('.')?;
	let start = rest
		.char_indices()
		.rev()
		.find(|&(_, c)| !(is_name(c) || c == '.' || c == '"'))
		.map_or(0, |(i, c)| i + c.len_utf8());
	let chain = &rest[start..];
	let mut parts = chain.split('.').map(|p| p.trim_matches('"').to_owned());
	let root = parts
		.next()
		.filter(|r| !r.is_empty() && !r.starts_with(|c: char| c.is_ascii_digit()))?;
	let attrs: Vec<String> = parts.collect();
	if attrs.iter().any(String::is_empty) {
		return None;
	}
	Some((root, attrs))
}

/// A copy of a buffer that parses, made while the user is typing, and how
/// offsets of the buffer map into it.
pub struct Repaired {
	pub text: String,
	/// Text was inserted at `at`, or removed from `at` when negative.
	at: usize,
	shift: isize,
}

impl Repaired {
	/// The offsets of a buffer that parses as it is.
	pub fn unchanged() -> Self {
		Self {
			text: String::new(),
			at: 0,
			shift: 0,
		}
	}

	/// The offset in the repaired text of `offset` in the buffer.
	pub fn map(&self, offset: usize) -> usize {
		if offset < self.at {
			offset
		} else if self.shift >= 0 {
			offset + self.shift as usize
		} else {
			let removed = self.shift.unsigned_abs();
			if offset < self.at + removed {
				self.at
			} else {
				offset - removed
			}
		}
	}
}

/// The offset of the first syntax error of `src`.
pub fn first_error(src: &str) -> Option<usize> {
	use rnix::ParseError::*;
	let errors = rnix::Root::parse(src).errors().to_vec();
	Some(match errors.first()? {
		Unexpected(r)
		| UnexpectedExtra(r)
		| UnexpectedWanted(_, r, _)
		| UnexpectedDoubleBind(r)
		| DuplicatedArgs(r, _) => usize::from(r.start()),
		_ => src.trim_end().len(),
	})
}

/// Make `src`, which has a syntax error, parse by inserting a placeholder at `hole` (the cursor while
/// completing an attribute, else the first syntax error), or else by
/// removing the line of `hole`.
pub fn repair(src: &str, hole: usize) -> Option<Repaired> {
	let hole = hole.min(src.len());
	let (before, after) = src.split_at(hole);
	for patch in [
		"__noxiComplete",
		"__noxiComplete;",
		"__noxiComplete; }",
		"__noxiComplete)",
		" null",
		" null;",
		" null; }",
	] {
		let text = format!("{before}{patch}{after}");
		if crate::db::parses(&text) {
			return Some(Repaired {
				text,
				at: hole,
				shift: patch.len() as isize,
			});
		}
	}
	let line_start = before.rfind('\n').map_or(0, |i| i + 1);
	let line_end = after.find('\n').map_or(src.len(), |i| hole + i);
	let text = format!("{}{}", &src[..line_start], &src[line_end..]);
	crate::db::parses(&text).then(|| Repaired {
		text,
		at: line_start,
		shift: -((line_end - line_start) as isize),
	})
}
