//! The names values have in a file, and which conditions test a value.
//!
//! A condition tests a value only if its result says something about that very
//! value: `s ? a` and `s.a != null` test `s.a`, and `s == null` tests `s` with
//! everything in it. `s.b == 1` and `s ? b` do not test `s.a`.
//!
//! A name stands for the binding it refers to, together with the call that
//! made that binding: `cfg` in a helper function is the `cfg` around the
//! helper, and the parameter of a function is another value in each call.

use std::collections::HashMap;
use std::rc::Rc;

use noxi_eval::syntax::ast::{self, AstNode, BinOpKind, HasEntry, UnaryOpKind};
use rnix::SyntaxKind;

use crate::diag::snippet;
use crate::eval::{EnvId, strip_parens};
use crate::merge::Member;
use crate::scope::{DefId, DefKind, Resolution, ScopeId, ScopeKind, Scopes, call, static_attr};

/// How many bindings to follow from a name to what it stands for.
pub const ALIASES: u32 = 4;

/// The names that an operator or `<...>` looks up in scope.
pub fn operator_names(node: ast::AnyNode<'_>) -> &'static [&'static str] {
	match node.cast::<ast::Expr>() {
		Some(ast::Expr::BinOp(op)) => match op.operator() {
			Some(BinOpKind::Sub) => &["__sub"],
			Some(BinOpKind::Mul) => &["__mul"],
			Some(BinOpKind::Div) => &["__div"],
			Some(BinOpKind::Less | BinOpKind::LessOrEq | BinOpKind::More | BinOpKind::MoreOrEq) => {
				&["__lessThan"]
			}
			_ => &[],
		},
		Some(ast::Expr::UnaryOp(op)) if op.operator() == Some(UnaryOpKind::Negate) => &["__sub"],
		Some(ast::Expr::PathSearch(_)) => &["__findFile", "__nixPath"],
		_ => &[],
	}
}

/// Whether syntax other than a name looks `name` up in scope: an operator, a
/// `<...>` path, or the `or` in `map or [ ]`, which is an argument there.
pub fn is_operator_name(name: &str) -> bool {
	matches!(
		name,
		"__sub" | "__mul" | "__div" | "__lessThan" | "__findFile" | "__nixPath" | "or"
	)
}

/// The names of one file, by the nodes that hold them.
pub struct Names<'a> {
	pub scopes: Scopes<'a>,
	/// The index in `scopes.refs` of each name.
	refs: HashMap<u32, usize>,
	/// Where each binding is used.
	uses: HashMap<DefId, Vec<ast::AnyNode<'a>>>,
	/// Where a name is used that only a `with` can supply.
	supplied: HashMap<&'a str, Vec<(Vec<ScopeId>, ast::AnyNode<'a>)>>,
	/// The scopes of `let` and `rec` sets, by their nodes.
	recursive: HashMap<u32, ScopeId>,
	/// The scopes of functions, by their nodes.
	functions: HashMap<u32, ScopeId>,
	/// The bindings that are merged into a `rec` literal elsewhere: the scope
	/// of the literal, and how many attributes of the path are outside it.
	merged: HashMap<u32, (ScopeId, usize)>,
}

impl<'a> Names<'a> {
	pub fn new(scopes: Scopes<'a>) -> Self {
		let mut names = Self {
			refs: HashMap::new(),
			uses: HashMap::new(),
			supplied: HashMap::new(),
			recursive: HashMap::new(),
			functions: HashMap::new(),
			merged: HashMap::new(),
			scopes,
		};
		for (at, reference) in names.scopes.refs.iter().enumerate() {
			names.refs.insert(reference.ident.id(), at);
			match &reference.resolution {
				Resolution::Lexical(def) => {
					let uses = names.uses.entry(*def).or_default();
					uses.push(reference.ident.any());
				}
				Resolution::With(withs) => {
					let uses = names.supplied.entry(reference.name).or_default();
					uses.push((withs.clone(), reference.ident.any()));
				}
				_ => {}
			}
		}
		for (id, scope) in names.scopes.scopes.iter().enumerate() {
			let Some(node) = scope.node else { continue };
			match scope.kind {
				ScopeKind::Let | ScopeKind::Rec => names.recursive.insert(node.id(), id),
				ScopeKind::Lambda => names.functions.insert(node.id(), id),
				ScopeKind::Root | ScopeKind::With => continue,
			};
			let Some(set) = node.cast::<ast::AttrSet>() else {
				continue;
			};
			for Member { node, consumed, .. } in names.scopes.members(&set) {
				names.merged.insert(node.id(), (id, consumed - 1));
			}
		}
		names.implicit_uses();
		names
	}

	/// Add the uses of names that are not written as a name: `inherit "a";`
	/// and the functions that operators call.
	fn implicit_uses(&mut self) {
		let special = self
			.scopes
			.defs
			.iter()
			.any(|def| is_operator_name(&def.name));
		for node in self.scopes.tree.expr().descendants() {
			let mut found: Vec<(&'a str, ast::AnyNode<'a>)> = Vec::new();
			if let Some(inherit) = node.cast::<ast::Inherit>()
				&& inherit.from().is_none()
			{
				for attr in inherit.attrs() {
					// Quotes and `${}` around a plain name; one that needs
					// them cannot be a name in scope.
					if !matches!(attr, ast::Attr::Ident(_)) && static_attr(&attr).is_some() {
						let text = attr.text();
						found.push((
							text.trim_matches(['$', '{', '}', '"', '\'', ' ']),
							attr.any(),
						));
					}
				}
			} else if special {
				found.extend(operator_names(node).iter().map(|name| (*name, node)));
			}
			for (name, site) in found {
				let mut scope = self.scopes.scope_at(u32::from(site.text_range().start()));
				// `inherit` in a `let` or `rec` set reads names outside it.
				let around = site.parent().and_then(|inherit| inherit.parent());
				if node.cast::<ast::Inherit>().is_some()
					&& around.and_then(|set| self.recursive.get(&set.id())) == Some(&scope)
				{
					scope = self.scopes.scopes[scope].parent.unwrap_or(scope);
				}
				match self.scopes.resolve(name, scope) {
					Resolution::Lexical(def) => self.uses.entry(def).or_default().push(site),
					Resolution::With(withs) => {
						self.supplied.entry(name).or_default().push((withs, site));
					}
					_ => {}
				}
			}
		}
	}

	pub fn resolution(&self, ident: &ast::Ident<'a>) -> Option<&Resolution> {
		self.refs
			.get(&ident.id())
			.map(|at| &self.scopes.refs[*at].resolution)
	}

	pub fn uses_of(&self, def: DefId) -> &[ast::AnyNode<'a>] {
		self.uses.get(&def).map_or(&[], Vec::as_slice)
	}

	/// The names in the body of `with` that attribute `name` of its set may
	/// supply, or if `certain`, those that no `with` inside it can supply.
	pub fn supplied_by(
		&self,
		with: ast::With<'a>,
		name: &str,
		certain: bool,
	) -> Vec<ast::AnyNode<'a>> {
		let is = |scope: &ScopeId| {
			self.scopes
				.with_node(*scope)
				.is_some_and(|node| node.id() == with.id())
		};
		let uses = self.supplied.get(name).map_or(&[][..], Vec::as_slice);
		uses.iter()
			.filter(|(withs, _)| match certain {
				true => withs.first().is_some_and(is),
				false => withs.iter().any(is),
			})
			.map(|(_, site)| *site)
			.collect()
	}

	/// The scope that `let` or a `rec` set opens.
	pub fn recursive_scope(&self, node: ast::AnyNode<'a>) -> Option<ScopeId> {
		self.recursive.get(&node.id()).copied()
	}

	/// The scope of the `rec` literal that a binding outside it is merged
	/// into, and how many attributes of its path are outside the literal.
	pub fn merged_into(&self, binding: ast::AnyNode<'a>) -> Option<(ScopeId, usize)> {
		self.merged.get(&binding.id()).copied()
	}

	/// What `name` is in `scope` itself.
	pub fn bound(&self, scope: ScopeId, name: &str) -> Option<DefId> {
		self.scopes.scopes[scope].names.get(name).copied()
	}

	/// The value of a binding `name = value;`.
	pub fn definition(&self, def: DefId) -> Option<ast::Expr<'a>> {
		let binding = self.scopes.defs[def].entry.cast::<ast::AttrpathValue>()?;
		(binding.attrpath()?.attrs().count() == 1).then(|| binding.value())?
	}

	/// The functions around the bindings of `scope`, innermost first. What
	/// is bound in a function is another value in each call of it.
	fn functions_around(&self, scope: ScopeId) -> impl Iterator<Item = ast::AnyNode<'a>> + '_ {
		std::iter::successors(Some(scope), |scope| self.scopes.scopes[*scope].parent)
			.map(|scope| &self.scopes.scopes[scope])
			.filter(|scope| scope.kind == ScopeKind::Lambda)
			.filter_map(|scope| scope.node)
	}

	/// The bindings of a function's parameter.
	pub fn parameters(&self, lambda: &ast::Lambda<'a>) -> Vec<DefId> {
		let mut found: Vec<DefId> = self
			.functions
			.get(&lambda.id())
			.map(|scope| self.scopes.scopes[*scope].names.values().copied().collect())
			.unwrap_or_default();
		found.sort_unstable();
		found
	}
}

/// The environments of the conditions, applications and attribute values that
/// a walk visits, which deciding whether code is evaluated needs.
#[derive(Default)]
pub struct Envs(HashMap<u32, EnvId>);

impl Envs {
	pub fn visit(&mut self, node: ast::AnyNode<'_>, env: EnvId) {
		let needed = match node.cast::<ast::Expr>() {
			Some(
				ast::Expr::IfElse(_)
				| ast::Expr::Assert(_)
				| ast::Expr::BinOp(_)
				| ast::Expr::UnaryOp(_)
				| ast::Expr::Apply(_)
				| ast::Expr::Select(_),
			) => true,
			Some(_) => node.parent().is_some_and(|parent| {
				parent.cast::<ast::AttrpathValue>().is_some()
					|| matches!(parent.cast::<ast::Attr>(), Some(ast::Attr::Dynamic(_)))
			}),
			None => false,
		};
		if needed {
			self.0.insert(node.id(), env);
		}
	}
}

/// Code with one meaning for each name in it: a file, or the body of a
/// function for the arguments of one call.
#[derive(Clone)]
pub struct Frame<'a> {
	/// Tells frames apart.
	pub id: u32,
	pub names: Rc<Names<'a>>,
	pub envs: Rc<Envs>,
	/// The body, or `None` for the whole file.
	pub root: Option<ast::AnyNode<'a>>,
	/// The functions whose parameters have a value in this frame.
	pub functions: Rc<[u32]>,
	/// The id of the frame of the whole file.
	pub file: u32,
	/// The arguments of the call, by the parameters they are bound to.
	pub arguments: Rc<HashMap<DefId, ast::Expr<'a>>>,
	/// Whether the call passes a formal that has a default, if that is known.
	pub passed: Rc<HashMap<DefId, bool>>,
	/// The frame of the call.
	pub caller: Option<Rc<Frame<'a>>>,
	/// The call in the caller whose value is that of the body, if a search
	/// goes on there.
	pub call: Option<ast::Apply<'a>>,
	pub depth: u32,
}

/// The value of `expr` followed by the attributes `suffix`, which is empty or
/// starts with a dot.
#[derive(Clone, Debug)]
pub struct Subject<'a> {
	pub expr: ast::Expr<'a>,
	pub suffix: String,
}

impl<'a> Subject<'a> {
	pub fn new(expr: ast::Expr<'a>, suffix: impl Into<String>) -> Self {
		Self {
			expr,
			suffix: suffix.into(),
		}
	}
}

/// A name of a value.
#[derive(Clone, Debug)]
pub struct Named {
	/// The frame that has the binding the name starts with.
	pub frame: u32,
	/// The name, with that binding in it.
	text: String,
}

/// Names of the values a fault is about.
pub type Subjects = Vec<Named>;

/// A function that a way has not left yet, by its frame and its node.
pub type Function = (u32, u32);

/// A condition without what only turns it around, so that `c`, `!c` and a
/// name for either are the same one.
pub struct Condition {
	/// Its text, with the bindings that the names in it refer to.
	pub key: String,
	/// Its value when the condition that was asked about is true.
	pub value: bool,
	/// The functions around those bindings: it is another condition in each
	/// call of one of them.
	pub functions: Vec<Function>,
}

/// Whose value a binding has where it is used.
enum Owner<'f, 'a> {
	/// The one it has everywhere, because it is in no function.
	File,
	/// The one in this frame.
	Frame(&'f Frame<'a>),
	/// One of several, or one of a call that returned.
	Unknown,
}

/// `text` without comments, and without spaces where they mean nothing.
fn squeezed(text: &str) -> String {
	if !text.contains([' ', '\t', '\n', '\r', '#', '/']) {
		return text.to_owned();
	}
	let is_word =
		|c: char| c.is_alphanumeric() || matches!(c, '_' | '\'' | '-' | '.' | '/' | '~' | '"');
	let mut out = String::with_capacity(text.len());
	let mut space = false;
	for (kind, token) in rnix::tokenize(text) {
		if matches!(
			kind,
			SyntaxKind::TOKEN_WHITESPACE | SyntaxKind::TOKEN_COMMENT
		) {
			space = true;
			continue;
		}
		if space && out.ends_with(is_word) && token.starts_with(is_word) {
			out.push(' ');
		}
		out.push_str(token);
		space = false;
	}
	out
}

/// An attribute as a part of a name: `a` in `s.a` and `s."a"`.
pub fn attribute_text(name: &str) -> String {
	let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '\'' | '-');
	if !name.is_empty() && name.chars().all(plain) {
		name.to_owned()
	} else {
		format!("{name:?}")
	}
}

/// Whether the value named `test` is the one named `subject`, or a set it is
/// an attribute of.
fn covers(test: &str, subject: &str) -> bool {
	subject
		.strip_prefix(test)
		.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// What counts as a test of a value.
#[derive(Clone, Copy)]
pub struct Test {
	/// The expression need not be a condition: only calls of predicates such
	/// as `isAttrs s` count.
	pub argument: bool,
	/// The analysis knows the result.
	pub certain: bool,
}

/// Whether an expression is a value written out: `null`, `"x"`, `{ }`.
fn is_literal(expr: Option<ast::Expr<'_>>) -> bool {
	match expr.map(strip_parens) {
		Some(ast::Expr::Ident(ident)) => matches!(ident.text(), "null" | "true" | "false"),
		Some(
			ast::Expr::Literal(_) | ast::Expr::Str(_) | ast::Expr::List(_) | ast::Expr::AttrSet(_),
		) => true,
		_ => false,
	}
}

/// Whether a function's name says it tests its argument.
fn is_predicate(function: Option<&str>) -> bool {
	function.is_some_and(|name| {
		name.strip_prefix("is")
			.or_else(|| name.strip_prefix("has"))
			.is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_uppercase()))
			|| matches!(name, "typeOf" | "elem" | "any" | "all")
	})
}

fn is_comparison(op: Option<BinOpKind>) -> bool {
	matches!(
		op,
		Some(
			BinOpKind::Equal
				| BinOpKind::NotEqual
				| BinOpKind::Less
				| BinOpKind::LessOrEq
				| BinOpKind::More
				| BinOpKind::MoreOrEq
		)
	)
}

fn is_logical(op: Option<BinOpKind>) -> bool {
	matches!(
		op,
		Some(BinOpKind::And | BinOpKind::Or | BinOpKind::Implication)
	)
}

/// The value of attribute `name` in a set literal: `name = value;`, or the
/// name itself in `inherit name;`.
fn attribute<'a>(set: &ast::AttrSet<'a>, name: &str) -> Option<ast::Expr<'a>> {
	set.entries().find_map(|entry| match entry {
		ast::Entry::AttrpathValue(binding) => {
			let mut attrs = binding.attrpath()?.attrs();
			let first = static_attr(&attrs.next()?)?;
			(first == name && attrs.next().is_none()).then(|| binding.value())?
		}
		ast::Entry::Inherit(inherit) if inherit.from().is_none() => {
			inherit.attrs().find_map(|attr| match attr {
				ast::Attr::Ident(ident) if ident.text() == name => Some(ast::Expr::Ident(ident)),
				_ => None,
			})
		}
		ast::Entry::Inherit(_) => None,
	})
}

/// The parameters of `lambda` and what they stand for in a call with
/// `argument`, as far as it is written out.
pub fn bind<'a>(
	names: &Names<'a>,
	lambda: &ast::Lambda<'a>,
	argument: ast::Expr<'a>,
) -> Vec<(DefId, ast::Expr<'a>)> {
	let literal = match strip_parens(argument) {
		ast::Expr::AttrSet(set) => Some(set),
		_ => None,
	};
	names
		.parameters(lambda)
		.into_iter()
		.filter_map(|def| {
			let definition = &names.scopes.defs[def];
			let value = match definition.kind {
				DefKind::Formal => attribute(literal.as_ref()?, &definition.name)?,
				_ => argument,
			};
			Some((def, value))
		})
		.collect()
}

/// What to do with each name of a value, which has the frame that owns it.
/// Returns whether to stop.
type OnName<'f> = &'f mut dyn FnMut(u32, &str) -> bool;

impl<'a> Frame<'a> {
	pub fn env(&self, node: &impl AstNode<'a>) -> Option<EnvId> {
		self.envs.0.get(&node.id()).copied()
	}

	/// Whether a call of the function around `scope` is the one this frame is
	/// for.
	fn is_call_of(&self, function: ast::AnyNode<'a>) -> bool {
		self.functions.contains(&function.id())
	}

	/// The frame that has the bindings of `scope`, for code in this one.
	fn owner(&self, scope: ScopeId) -> Owner<'_, 'a> {
		let Some(function) = self.names.functions_around(scope).next() else {
			return Owner::File;
		};
		let frames = || {
			std::iter::successors(Some(self), |frame| frame.caller.as_deref())
				.filter(|frame| Rc::ptr_eq(&frame.names, &self.names))
		};
		let mut calls = frames().filter(|frame| frame.is_call_of(function));
		if let Some(frame) = calls.next() {
			// A function that calls itself has several.
			return match calls.next() {
				Some(_) => Owner::Unknown,
				None => Owner::Frame(frame),
			};
		}
		let around = |frame: &&Frame<'a>| {
			frame
				.root
				.is_none_or(|root| root.text_range().contains_range(function.text_range()))
		};
		frames().find(around).map_or(Owner::Unknown, Owner::Frame)
	}

	/// The functions in this frame around `node`, and those around the call
	/// that the frame is for.
	pub fn functions_around(&self, node: ast::AnyNode<'a>) -> Vec<Function> {
		let mut found = Vec::new();
		let (mut frame, mut node) = (self, node);
		loop {
			if Some(node.id()) == frame.root.map(|root| root.id()) {
				let (Some(call), Some(caller)) = (frame.call, frame.caller.as_deref()) else {
					return found;
				};
				(frame, node) = (caller, call.any());
				continue;
			}
			let Some(parent) = node.parent() else {
				return found;
			};
			if parent.cast::<ast::Lambda>().is_some() {
				found.push((frame.id, parent.id()));
			}
			node = parent;
		}
	}

	/// The frame of the call that passes a value for the parameter `def`, and
	/// that value.
	fn passed_for(&self, def: DefId) -> Option<(ast::Expr<'a>, &Frame<'a>)> {
		let Owner::Frame(frame) = self.owner(self.names.scopes.defs[def].scope) else {
			return None;
		};
		Some((*frame.arguments.get(&def)?, frame.caller.as_deref()?))
	}

	/// The names of `subjects`, here and in the frames of the callers.
	pub fn subjects(&self, subjects: &[Subject<'a>]) -> Subjects {
		let mut out = Vec::new();
		for subject in subjects {
			self.each_name(
				subject.expr,
				&subject.suffix,
				ALIASES,
				&mut |frame, name| {
					out.push(Named {
						frame,
						text: name.to_owned(),
					});
					false
				},
			);
		}
		out
	}

	/// Add the binding that `ident` refers to and the frame that owns it to
	/// `out`, and the functions around it to `functions`. Returns the frame.
	fn mark(
		&self,
		ident: &ast::Ident<'a>,
		out: &mut String,
		functions: &mut Vec<Function>,
	) -> Option<u32> {
		let (kind, id, scope) = match self.names.resolution(ident)? {
			Resolution::Lexical(def) => ('#', *def, self.names.scopes.defs[*def].scope),
			// The innermost `with` stands for those around it too.
			Resolution::With(withs) => ('~', *withs.first()?, *withs.first()?),
			_ => return None,
		};
		let (owner, mark) = match self.owner(scope) {
			Owner::File => (self.file, self.file.to_string()),
			Owner::Frame(frame) => {
				let around = self.names.functions_around(scope);
				for function in around.take_while(|function| !frame.is_call_of(*function)) {
					let inside = frame
						.root
						.is_none_or(|root| root.text_range().contains_range(function.text_range()));
					if !inside {
						break;
					}
					functions.push((frame.id, function.id()));
				}
				if let (Some(call), Some(caller)) = (frame.call, frame.caller.as_deref()) {
					functions.extend(caller.functions_around(call.any()));
				}
				(frame.id, frame.id.to_string())
			}
			Owner::Unknown => (self.id, "?".to_owned()),
		};
		out.push_str(&format!("{kind}{id}@{mark}"));
		Some(owner)
	}

	/// An expression as a name: its text, with the bindings that the names in
	/// it refer to, because the same text can mean something else elsewhere.
	/// Also the frame that owns it, and the functions around the bindings.
	fn spelled(&self, expr: ast::Expr<'a>) -> (u32, String, Vec<Function>) {
		let expr = strip_parens(expr);
		let mut functions = Vec::new();
		let mut out = match expr {
			// The binding says more than its name, which `inherit` keeps.
			ast::Expr::Ident(ident)
				if matches!(self.names.resolution(&ident), Some(Resolution::Lexical(_))) =>
			{
				String::new()
			}
			_ => squeezed(expr.text()),
		};
		let mut owner = None;
		for ident in expr
			.descendants()
			.filter_map(|node| node.cast::<ast::Ident>())
		{
			let marked = self.mark(&ident, &mut out, &mut functions);
			owner = owner.or(marked);
		}
		(owner.unwrap_or(self.id), out, functions)
	}

	/// The attributes of a path as a part of a name.
	fn path_text(&self, path: ast::Attrpath<'a>) -> String {
		path.attrs()
			.map(|attr| format!(".{}", self.attr_text(attr)))
			.collect()
	}

	fn attr_text(&self, attr: ast::Attr<'a>) -> String {
		if let Some(name) = static_attr(&attr) {
			return attribute_text(&name);
		}
		let mut out = squeezed(attr.text());
		for ident in attr
			.any()
			.descendants()
			.filter_map(|node| node.cast::<ast::Ident>())
		{
			self.mark(&ident, &mut out, &mut Vec::new());
		}
		out
	}

	/// Call `found` with each name of the value of `expr` followed by the
	/// attributes `suffix`, until it returns true: the expression, and what
	/// the names in it stand for. `port` with `inherit (cfg) port;` is also
	/// `cfg.port`, and an argument is also what the caller passes.
	fn each_name(&self, expr: ast::Expr<'a>, suffix: &str, depth: u32, found: OnName<'_>) -> bool {
		let (base, suffix) = match strip_parens(expr) {
			ast::Expr::Select(select) => match (select.expr(), select.attrpath()) {
				(Some(base), Some(path)) => {
					let own = format!("{}{suffix}", self.path_text(path));
					return self.each_name(base, &own, depth, found);
				}
				_ => return false,
			},
			other => (other, suffix),
		};
		let (owner, text, _) = self.spelled(base);
		if found(owner, &format!("{text}{suffix}")) {
			return true;
		}
		match base {
			ast::Expr::Ident(ident) => self.each_alias(ident, suffix, depth, found),
			_ => false,
		}
	}

	/// The names of what `ident` stands for.
	fn each_alias(
		&self,
		ident: ast::Ident<'a>,
		suffix: &str,
		depth: u32,
		found: OnName<'_>,
	) -> bool {
		if depth == 0 {
			return false;
		}
		let depth = depth - 1;
		let suffixed = format!(".{}{suffix}", ident.text());
		match self.names.resolution(&ident) {
			Some(Resolution::Lexical(def)) => {
				let definition = &self.names.scopes.defs[*def];
				if let Some((argument, caller)) = self.passed_for(*def) {
					return caller.each_name(argument, suffix, depth, found);
				}
				if let Some(inherit) = definition.entry.cast::<ast::Inherit>() {
					if let Some(from) = inherit.from() {
						return from
							.expr()
							.is_some_and(|from| self.each_name(from, &suffixed, depth, found));
					}
					return inherit.attrs().any(|attr| match attr {
						ast::Attr::Ident(outer) if outer.text() == ident.text() => {
							self.each_alias(outer, suffix, depth, found)
						}
						_ => false,
					});
				}
				match self.names.definition(*def) {
					Some(
						value @ (ast::Expr::Ident(_) | ast::Expr::Select(_) | ast::Expr::Paren(_)),
					) => self.each_name(value, suffix, depth, found),
					_ => false,
				}
			}
			Some(Resolution::With(withs)) => withs.iter().any(|with| {
				let with = self.names.scopes.with_node(*with);
				with.and_then(|with| with.namespace())
					.is_some_and(|set| self.each_name(set, &suffixed, depth, found))
			}),
			_ => false,
		}
	}

	/// What a name or an attribute of a set written out stands for: the
	/// definition, or the argument of the call, which is in the frame of the
	/// caller.
	fn meaning(&self, expr: ast::Expr<'a>) -> Option<(ast::Expr<'a>, &Frame<'a>)> {
		match strip_parens(expr) {
			ast::Expr::Ident(ident) => {
				let Some(Resolution::Lexical(def)) = self.names.resolution(&ident) else {
					return None;
				};
				self.passed_for(*def)
					.or_else(|| self.names.definition(*def).map(|value| (value, self)))
			}
			ast::Expr::Select(select) => {
				let mut attrs = select.attrpath()?.attrs();
				let name = static_attr(&attrs.next()?)?;
				if attrs.next().is_some() {
					return None;
				}
				let (set, frame) = self.meaning(select.expr()?)?;
				match strip_parens(set) {
					ast::Expr::AttrSet(set) => Some((attribute(&set, &name)?, frame)),
					_ => None,
				}
			}
			_ => None,
		}
	}

	/// Whether the value of `expr` followed by `suffix` has a name for which
	/// `is(name, subject)` holds for one of the subjects.
	fn is_named(
		&self,
		expr: ast::Expr<'a>,
		suffix: &str,
		subjects: &Subjects,
		is: fn(&str, &str) -> bool,
	) -> bool {
		self.each_name(expr, suffix, ALIASES, &mut |_, name| {
			subjects.iter().any(|subject| is(name, &subject.text))
		})
	}

	/// Whether what `expr` evaluates to depends on the value of one of
	/// `subjects`, itself or through the definitions of the names in it:
	/// `names` with `names = attrNames s;` is about `s`.
	fn is_about(&self, expr: ast::Expr<'a>, subjects: &Subjects, depth: u32) -> bool {
		let expr = strip_parens(expr);
		match expr {
			ast::Expr::Ident(_) | ast::Expr::Select(_) => {
				if self.is_named(expr, "", subjects, covers) {
					return true;
				}
				if depth > 0
					&& let Some((value, frame)) = self.meaning(expr)
					&& !matches!(strip_parens(value), ast::Expr::AttrSet(_))
					&& frame.is_about(value, subjects, depth - 1)
				{
					return true;
				}
				// Another attribute of a set says nothing about this one, so
				// the set an attribute is read from does not count.
				let ast::Expr::Select(select) = expr else {
					return false;
				};
				let base = select.expr().map(strip_parens);
				let computed =
					base.filter(|base| !matches!(base, ast::Expr::Ident(_) | ast::Expr::Select(_)));
				computed.is_some_and(|base| self.is_about(base, subjects, depth))
					|| select
						.attrpath()
						.is_some_and(|path| self.has_part_about(path.any(), subjects, depth))
					|| select
						.default_expr()
						.is_some_and(|default| self.is_about(default, subjects, depth))
			}
			_ => self.has_part_about(expr.any(), subjects, depth),
		}
	}

	fn has_part_about(&self, node: ast::AnyNode<'a>, subjects: &Subjects, depth: u32) -> bool {
		node.child_nodes()
			.any(|child| match child.cast::<ast::Expr>() {
				// The name of an attribute is not the value of a name.
				Some(ast::Expr::Ident(_)) if node.cast::<ast::Attrpath>().is_some() => false,
				Some(expr) => self.is_about(expr, subjects, depth),
				None => self.has_part_about(child, subjects, depth),
			})
	}

	/// Whether `e ? a.b` tests one of `subjects`: it is true only if `e` and
	/// `e.a` are sets and `e.a.b` exists.
	fn looks_for(&self, has: ast::HasAttr<'a>, subjects: &Subjects) -> bool {
		let (Some(base), Some(path)) = (has.expr(), has.attrpath()) else {
			return false;
		};
		let mut suffix = String::new();
		if self.is_named(base, &suffix, subjects, str::eq) {
			return true;
		}
		path.attrs().any(|attr| {
			suffix.push('.');
			suffix.push_str(&self.attr_text(attr));
			self.is_named(base, &suffix, subjects, str::eq)
		})
	}

	/// Whether `condition` tests one of `subjects`: `s ? a`, `s == null`,
	/// `s != null`, or a call about `s`. Comparing `s` with something unknown
	/// does not make code that fails for `s` safe, so it counts only when the
	/// result is certain.
	pub fn tests(
		&self,
		condition: ast::Expr<'a>,
		subjects: &Subjects,
		test: Test,
		depth: u32,
	) -> bool {
		if subjects.is_empty() {
			return false;
		}
		let either = |a: Option<ast::Expr<'a>>, b: Option<ast::Expr<'a>>| {
			[a, b]
				.into_iter()
				.flatten()
				.any(|e| self.tests(e, subjects, test, depth))
		};
		match strip_parens(condition) {
			ast::Expr::BinOp(op) if is_logical(op.operator()) => {
				return either(op.lhs(), op.rhs());
			}
			ast::Expr::UnaryOp(op) if op.operator() == Some(UnaryOpKind::Invert) => {
				return either(op.expr(), None);
			}
			// A condition with a name: `let hasPort = cfg.port != null;`, or
			// `c` in the function `c: s: if c then s else ""`.
			inner @ (ast::Expr::Ident(_) | ast::Expr::Select(_)) => {
				return depth > 0
					&& self.meaning(inner).is_some_and(|(value, frame)| {
						frame.tests(value, subjects, test, depth - 1)
					});
			}
			_ => {}
		}
		let about = |expr: Option<ast::Expr<'a>>| {
			expr.is_some_and(|expr| self.is_about(expr, subjects, depth))
		};
		condition
			.descendants()
			.any(|node| match node.cast::<ast::Expr>() {
				Some(ast::Expr::HasAttr(has)) => self.looks_for(has, subjects),
				Some(ast::Expr::BinOp(op)) => {
					is_comparison(op.operator())
						&& (about(op.lhs()) && (test.certain || is_literal(op.rhs()))
							|| about(op.rhs()) && (test.certain || is_literal(op.lhs())))
				}
				Some(ast::Expr::Apply(apply)) => {
					(!test.argument || is_predicate(call(apply).0)) && about(apply.argument())
				}
				_ => false,
			})
	}

	/// Whether the value of `expr` is itself a test, rather than something
	/// that contains one.
	pub fn is_test(&self, expr: ast::Expr<'a>, depth: u32) -> bool {
		match strip_parens(expr) {
			ast::Expr::HasAttr(_) => true,
			ast::Expr::UnaryOp(op) => op.operator() == Some(UnaryOpKind::Invert),
			ast::Expr::BinOp(op) => is_logical(op.operator()) || is_comparison(op.operator()),
			ast::Expr::Apply(apply) => is_predicate(call(apply).0),
			inner @ ast::Expr::Ident(_) if depth > 0 => self
				.meaning(inner)
				.is_some_and(|(value, frame)| frame.is_test(value, depth - 1)),
			_ => false,
		}
	}

	/// How to quote a condition: the argument for a parameter.
	pub fn quote(&self, condition: ast::Expr<'a>) -> String {
		if let Some((argument, frame)) = self.meaning(condition)
			&& frame.id != self.id
		{
			return frame.quote(argument);
		}
		let text = snippet(strip_parens(condition).text());
		if self.depth == 0 {
			format!("`{text}`")
		} else {
			format!("`{text}` in the function it is passed to")
		}
	}

	/// What `condition` having `value` says about the condition without what
	/// only turns it around.
	pub fn canonical(&self, condition: ast::Expr<'a>, mut value: bool) -> Condition {
		let mut frame = self;
		let mut expr = strip_parens(condition);
		for _ in 0..=2 * ALIASES {
			let next = match expr {
				ast::Expr::UnaryOp(op) if op.operator() == Some(UnaryOpKind::Invert) => {
					value = !value;
					op.expr().map(|inner| (inner, frame))
				}
				ast::Expr::Ident(_) | ast::Expr::Select(_) => frame.meaning(expr),
				_ => None,
			};
			let Some((inner, inside)) = next else { break };
			(expr, frame) = (strip_parens(inner), inside);
		}
		if let ast::Expr::BinOp(op) = expr
			&& let Some(kind @ (BinOpKind::Equal | BinOpKind::NotEqual)) = op.operator()
			&& let (Some(lhs), Some(rhs)) = (op.lhs(), op.rhs())
		{
			let (_, lhs, mut functions) = frame.spelled(lhs);
			let (_, rhs, more) = frame.spelled(rhs);
			functions.extend(more);
			let mut sides = [lhs, rhs];
			sides.sort_unstable();
			return frame.condition(
				sides.join("=="),
				value == (kind == BinOpKind::Equal),
				functions,
			);
		}
		let (_, key, functions) = frame.spelled(expr);
		frame.condition(key, value, functions)
	}

	fn condition(&self, key: String, value: bool, mut functions: Vec<Function>) -> Condition {
		functions.sort_unstable();
		functions.dedup();
		Condition {
			// The same binding is another value in a call that is not known.
			key: match key.contains("@?") {
				true => format!("{key}@{}", self.id),
				false => key,
			},
			value,
			functions,
		}
	}
}
