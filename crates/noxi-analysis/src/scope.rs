//! Name resolution over the evaluator's syntax tree, with the rules of the
//! compiler's scope tracking.
//!
//! - A lexical binding (`let`, `rec { }`, a function argument or formal)
//!   always wins over `with`, however the two are nested.
//! - The builtins that are in scope without `builtins.` (`true`, `map`,
//!   `import`, and `__` followed by any other builtin's name) are lexical
//!   bindings of the outermost scope, so they also win over every `with`.
//!   Any other `__name` is an ordinary name.
//! - Among `with` scopes the innermost one whose set has the attribute
//!   supplies it. Which sets have which attributes is only known when the
//!   program runs, so a name that only a `with` can supply resolves to the
//!   list of candidate `with` scopes, innermost first.
//! - `inherit x;` in a `let` or `rec { }` reads `x` from the enclosing scope;
//!   `inherit (e) x;` evaluates `e` inside the new scope.

use std::collections::HashMap;

use noxi_eval::syntax::Tree;
use noxi_eval::syntax::ast::{self, AstNode, HasEntry, InterpolPart};
use rnix::TextRange;

use crate::merge::Merges;

pub type ScopeId = usize;
pub type DefId = usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopeKind {
	Root,
	Let,
	Rec,
	Lambda,
	With,
}

pub struct Scope<'a> {
	pub kind: ScopeKind,
	/// The `let`, `rec` set, function or `with` that opens the scope.
	pub node: Option<ast::AnyNode<'a>>,
	pub parent: Option<ScopeId>,
	pub names: HashMap<String, DefId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefKind {
	/// A binding of a `let`.
	Let,
	/// An attribute of a `rec { }` set.
	Rec,
	/// A formal of a function's argument set, `{ x }:`.
	Formal,
	/// A function's argument, `x:`.
	Argument,
	/// The name of a whole argument set, `args@{ ... }:`.
	ArgumentSet,
}

impl DefKind {
	pub fn describe(self) -> &'static str {
		match self {
			DefKind::Let => "`let` binding",
			DefKind::Rec => "attribute of a `rec` set",
			DefKind::Formal => "function formal",
			DefKind::Argument => "function argument",
			DefKind::ArgumentSet => "argument set of a function",
		}
	}
}

pub struct Def<'a> {
	pub name: String,
	pub kind: DefKind,
	pub scope: ScopeId,
	/// The name where it is bound.
	pub range: TextRange,
	/// The binding, `inherit`, formal or parameter that binds it.
	pub entry: ast::AnyNode<'a>,
	/// Bound by `inherit x;` or `inherit (e) x;`.
	pub inherited: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolution {
	Lexical(DefId),
	/// A builtin of the outermost scope.
	Global,
	/// Only a `with` can supply the name: these scopes, innermost first.
	With(Vec<ScopeId>),
	/// Neither a binding nor a `with` supplies the name.
	Unbound,
}

pub struct Ref<'a> {
	pub ident: ast::Ident<'a>,
	pub name: &'a str,
	pub scope: ScopeId,
	pub resolution: Resolution,
	/// The name is an attribute of `inherit x;`.
	pub inherited: bool,
}

/// Every scope, binding and use of a name in one file.
pub struct Scopes<'a> {
	pub tree: &'a Tree<'a>,
	pub scopes: Vec<Scope<'a>>,
	pub defs: Vec<Def<'a>>,
	pub refs: Vec<Ref<'a>>,
	merges: Merges<'a>,
}

/// The builtins the `noxi` evaluator gets from outside `noxi-eval`: the
/// store, fetcher and flake builtins of `noxi-glue`, `import`, and the
/// values the commands set.
const STORE_BUILTINS: &[&str] = &[
	"addDrvOutputDependencies",
	"currentSystem",
	"derivation",
	"derivationStrict",
	"fetchClosure",
	"fetchGit",
	"fetchMercurial",
	"fetchTarball",
	"fetchTree",
	"fetchurl",
	"filterSource",
	"flakeRefToString",
	"getFlake",
	"import",
	"nixPath",
	"outputOf",
	"parseFlakeRef",
	"path",
	"placeholder",
	"scopedImport",
	"storeDir",
	"storePath",
	"toFile",
];

/// The names of the attributes of `builtins`, those that need a feature or a
/// setting included.
pub fn builtin_names() -> impl Iterator<Item = &'static str> {
	noxi_eval::builtins::pure_builtins()
		.into_iter()
		.chain(noxi_eval::builtins::impure_builtins())
		.chain(noxi_eval::builtins::placeholders())
		.map(|(name, _)| name)
		.chain(STORE_BUILTINS.iter().copied())
}

/// Every name the evaluator binds in the outermost scope: `true`, `false`,
/// `null`, `builtins`, the builtins CppNix exposes unprefixed, and `__name`
/// for every other builtin. The ones of
/// [`is_feature_builtin`] are counted as present.
fn globals() -> &'static std::collections::HashSet<String> {
	static GLOBALS: std::sync::OnceLock<std::collections::HashSet<String>> =
		std::sync::OnceLock::new();
	GLOBALS.get_or_init(|| {
		let unprefixed = noxi_eval::global_builtin_names();
		let mut names: Vec<String> = builtin_names()
			.filter(|name| !matches!(*name, "builtins" | "true" | "false" | "null"))
			.map(|name| {
				if unprefixed.contains(&name) {
					name.to_owned()
				} else {
					format!("__{name}")
				}
			})
			.collect();
		names.extend(unprefixed.iter().map(|name| (*name).to_owned()));
		names.extend(["true", "false", "null", "builtins"].map(str::to_owned));
		names.into_iter().collect()
	})
}

/// Whether `name` is in the outermost scope only with an experimental feature.
pub fn is_feature_builtin(name: &str) -> bool {
	matches!(
		name,
		"fetchTree"
			| "__fetchClosure"
			| "__flakeRefToString"
			| "__getFlake"
			| "__outputOf"
			| "__parseFlakeRef"
	)
}

/// Whether `name` is bound in the outermost scope, so it is in scope
/// everywhere and takes precedence over every `with`.
pub fn is_global(name: &str) -> bool {
	globals().contains(name)
}

/// The statically known name of an attribute, as the compiler reads it:
/// an identifier, a string without interpolation, or `${"name"}`.
pub fn static_attr(attr: &ast::Attr<'_>) -> Option<String> {
	fn string(s: &ast::Str<'_>) -> Option<String> {
		let mut parts = s.normalized_parts();
		match (parts.len(), parts.pop()) {
			(1, Some(InterpolPart::Literal(text))) => Some(text.into_owned()),
			(0, _) => Some(String::new()),
			_ => None,
		}
	}
	match attr {
		ast::Attr::Ident(ident) => Some(ident.text().to_owned()),
		ast::Attr::Str(s) => string(s),
		ast::Attr::Dynamic(dynamic) => match dynamic.expr()? {
			ast::Expr::Str(s) => string(&s),
			_ => None,
		},
	}
}

/// The expressions interpolated into a string or path node.
pub fn interpolations<'a>(node: ast::AnyNode<'a>) -> impl Iterator<Item = ast::Expr<'a>> {
	// Collected, because without Polonius the iterator would borrow `node`.
	node.child_nodes()
		.filter_map(|child| child.cast::<ast::Interpol>())
		.filter_map(|interpol| interpol.expr())
		.collect::<Vec<_>>()
		.into_iter()
}

impl<'a> Scopes<'a> {
	pub fn new(tree: &'a Tree<'a>) -> Self {
		let mut scopes = Self {
			tree,
			scopes: vec![Scope {
				kind: ScopeKind::Root,
				node: None,
				parent: None,
				names: HashMap::new(),
			}],
			defs: Vec::new(),
			refs: Vec::new(),
			merges: Merges::default(),
		};
		scopes.expr(tree.expr(), 0);
		scopes
	}

	fn open(&mut self, kind: ScopeKind, node: ast::AnyNode<'a>, parent: ScopeId) -> ScopeId {
		self.scopes.push(Scope {
			kind,
			node: Some(node),
			parent: Some(parent),
			names: HashMap::new(),
		});
		self.scopes.len() - 1
	}

	fn define(
		&mut self,
		scope: ScopeId,
		name: String,
		kind: DefKind,
		range: TextRange,
		entry: ast::AnyNode<'a>,
		inherited: bool,
	) {
		if self.scopes[scope].names.contains_key(&name) {
			return;
		}
		self.defs.push(Def {
			name: name.clone(),
			kind,
			scope,
			range,
			entry,
			inherited,
		});
		let id = self.defs.len() - 1;
		self.scopes[scope].names.insert(name, id);
	}

	/// Resolve `name` as it would be from `scope`.
	pub fn resolve(&self, name: &str, scope: ScopeId) -> Resolution {
		let mut withs = Vec::new();
		let mut current = Some(scope);
		while let Some(id) = current {
			let scope = &self.scopes[id];
			if scope.kind == ScopeKind::With {
				withs.push(id);
			} else if let Some(&def) = scope.names.get(name) {
				return Resolution::Lexical(def);
			}
			current = scope.parent;
		}
		if is_global(name) {
			Resolution::Global
		} else if withs.is_empty() {
			Resolution::Unbound
		} else {
			Resolution::With(withs)
		}
	}

	/// Every lexical binding of `name` visible from `scope`, innermost
	/// first, and every enclosing `with`.
	pub fn candidates(&self, name: &str, scope: ScopeId) -> (Vec<DefId>, Vec<ScopeId>) {
		let (mut defs, mut withs) = (Vec::new(), Vec::new());
		let mut current = Some(scope);
		while let Some(id) = current {
			let scope = &self.scopes[id];
			if scope.kind == ScopeKind::With {
				withs.push(id);
			} else if let Some(&def) = scope.names.get(name) {
				defs.push(def);
			}
			current = scope.parent;
		}
		(defs, withs)
	}

	/// Every name visible from `scope`, innermost binding first.
	pub fn visible(&self, scope: ScopeId) -> Vec<DefId> {
		let mut seen = std::collections::HashSet::new();
		let mut out = Vec::new();
		let mut current = Some(scope);
		while let Some(id) = current {
			let mut names: Vec<_> = self.scopes[id].names.iter().collect();
			names.sort();
			for (name, &def) in names {
				if seen.insert(name.clone()) {
					out.push(def);
				}
			}
			current = self.scopes[id].parent;
		}
		out
	}

	/// What is merged into a `rec` literal from outside it.
	pub fn members(&self, set: &ast::AttrSet<'a>) -> Vec<crate::merge::Member<'a>> {
		self.merges.members(set)
	}

	/// The `with` node of a `with` scope.
	pub fn with_node(&self, scope: ScopeId) -> Option<ast::With<'a>> {
		self.scopes[scope].node.and_then(|node| node.cast())
	}

	/// The innermost scope that contains `offset`.
	pub fn scope_at(&self, offset: u32) -> ScopeId {
		let mut best = 0;
		let mut best_len = u32::MAX;
		for (id, scope) in self.scopes.iter().enumerate() {
			let Some(node) = scope.node else { continue };
			let range = match scope.kind {
				// A `with` scope covers its body, not its namespace.
				ScopeKind::With => node
					.cast::<ast::With>()
					.and_then(|w| w.body())
					.map(|b| b.text_range()),
				_ => Some(node.text_range()),
			};
			let Some(range) = range else { continue };
			let len = u32::from(range.len());
			if u32::from(range.start()) <= offset
				&& offset <= u32::from(range.end())
				&& len <= best_len
			{
				// Ties go to the scope opened later, which is nested.
				best = id;
				best_len = len;
			}
		}
		best
	}

	pub fn reference_at(&self, offset: u32) -> Option<&Ref<'a>> {
		self.refs.iter().find(|r| {
			let range = r.ident.text_range();
			u32::from(range.start()) <= offset && offset <= u32::from(range.end())
		})
	}

	pub fn def_at(&self, offset: u32) -> Option<DefId> {
		self.defs.iter().position(|d| {
			u32::from(d.range.start()) <= offset && offset <= u32::from(d.range.end())
		})
	}

	fn reference(&mut self, ident: ast::Ident<'a>, scope: ScopeId, inherited: bool) {
		let name = ident.text();
		let resolution = self.resolve(name, scope);
		self.refs.push(Ref {
			ident,
			name,
			scope,
			resolution,
			inherited,
		});
	}

	fn attr(&mut self, attr: ast::Attr<'a>, scope: ScopeId) {
		match attr {
			ast::Attr::Ident(_) => {}
			ast::Attr::Dynamic(dynamic) => {
				if let Some(expr) = dynamic.expr() {
					self.expr(expr, scope);
				}
			}
			ast::Attr::Str(s) => {
				for expr in interpolations(s.any()) {
					self.expr(expr, scope);
				}
			}
		}
	}

	fn attrpath(&mut self, path: Option<ast::Attrpath<'a>>, scope: ScopeId) {
		for attr in path.into_iter().flat_map(|p| p.attrs()) {
			self.attr(attr, scope);
		}
	}

	/// Bind the entries of a `let` or `rec` set in `inner`, whose parent is
	/// the enclosing scope.
	fn bind_entries(&mut self, node: &impl HasEntry<'a>, inner: ScopeId, kind: DefKind) {
		for entry in node.entries() {
			match entry {
				ast::Entry::AttrpathValue(binding) => {
					let Some(first) = binding.attrpath().and_then(|p| p.attrs().next()) else {
						continue;
					};
					if let Some(name) = static_attr(&first) {
						self.define(inner, name, kind, first.text_range(), binding.any(), false);
					}
				}
				ast::Entry::Inherit(inherit) => {
					for attr in inherit.attrs() {
						if let Some(name) = static_attr(&attr) {
							self.define(inner, name, kind, attr.text_range(), inherit.any(), true);
						}
					}
				}
			}
		}
	}

	/// Walk the entries of a set or `let`: values in `values`, the
	/// attributes of `inherit x;` in `inherits`.
	fn entries(&mut self, node: &impl HasEntry<'a>, values: ScopeId, inherits: ScopeId) {
		self.merges.add(node);
		for entry in node.entries() {
			match entry {
				ast::Entry::AttrpathValue(binding) => {
					if self.merges.is_absorbed(&binding) {
						continue;
					}
					self.attrpath(binding.attrpath(), values);
					if let Some(value) = binding.value() {
						self.expr(value, values);
					}
				}
				ast::Entry::Inherit(inherit) => match inherit.from() {
					Some(from) => {
						if let Some(expr) = from.expr() {
							self.expr(expr, values);
						}
						for attr in inherit.attrs() {
							self.attr(attr, values);
						}
					}
					None => {
						for attr in inherit.attrs() {
							match attr {
								ast::Attr::Ident(ident) => self.reference(ident, inherits, true),
								other => self.attr(other, inherits),
							}
						}
					}
				},
			}
		}
	}

	fn expr(&mut self, expr: ast::Expr<'a>, scope: ScopeId) {
		match expr {
			ast::Expr::Ident(ident) => self.reference(ident, scope, false),
			ast::Expr::Lambda(lambda) => {
				let inner = self.open(ScopeKind::Lambda, lambda.any(), scope);
				match lambda.param() {
					Some(ast::Param::IdentParam(param)) => {
						if let Some(ident) = param.ident() {
							self.define(
								inner,
								ident.text().to_owned(),
								DefKind::Argument,
								ident.text_range(),
								param.any(),
								false,
							);
						}
					}
					Some(ast::Param::Pattern(pattern)) => {
						if let Some(ident) = pattern.pat_bind().and_then(|b| b.ident()) {
							self.define(
								inner,
								ident.text().to_owned(),
								DefKind::ArgumentSet,
								ident.text_range(),
								pattern.any(),
								false,
							);
						}
						for entry in pattern.pat_entries() {
							if let Some(ident) = entry.ident() {
								self.define(
									inner,
									ident.text().to_owned(),
									DefKind::Formal,
									ident.text_range(),
									entry.any(),
									false,
								);
							}
						}
						for entry in pattern.pat_entries() {
							if let Some(default) = entry.default() {
								self.expr(default, inner);
							}
						}
					}
					None => {}
				}
				if let Some(body) = lambda.body() {
					self.expr(body, inner);
				}
			}
			ast::Expr::LetIn(let_in) => {
				let inner = self.open(ScopeKind::Let, let_in.any(), scope);
				self.bind_entries(&let_in, inner, DefKind::Let);
				self.entries(&let_in, inner, scope);
				if let Some(body) = let_in.body() {
					self.expr(body, inner);
				}
			}
			ast::Expr::LegacyLet(legacy) => {
				let inner = self.open(ScopeKind::Rec, legacy.any(), scope);
				self.bind_entries(&legacy, inner, DefKind::Rec);
				self.entries(&legacy, inner, scope);
			}
			ast::Expr::AttrSet(set) => {
				if self.merges.is_recursive(&set) {
					let inner = self.open(ScopeKind::Rec, set.any(), scope);
					self.bind_entries(&set, inner, DefKind::Rec);
					let members = self.merges.members(&set);
					for member in &members {
						if let Some(name) = static_attr(&member.name) {
							let inherited = member.node.cast::<ast::Inherit>().is_some();
							self.define(
								inner,
								name,
								DefKind::Rec,
								member.range(),
								member.node,
								inherited,
							);
						}
					}
					self.entries(&set, inner, scope);
					for member in members {
						let Some(binding) = member.node.cast::<ast::AttrpathValue>() else {
							continue;
						};
						let path = binding.attrpath().into_iter().flat_map(|p| p.attrs());
						for attr in path.skip(member.consumed) {
							self.attr(attr, inner);
						}
						if let Some(value) = binding.value() {
							self.expr(value, inner);
						}
					}
				} else {
					self.entries(&set, scope, scope);
				}
			}
			ast::Expr::With(with) => {
				if let Some(namespace) = with.namespace() {
					self.expr(namespace, scope);
				}
				let inner = self.open(ScopeKind::With, with.any(), scope);
				if let Some(body) = with.body() {
					self.expr(body, inner);
				}
			}
			ast::Expr::Select(select) => {
				if let Some(e) = select.expr() {
					self.expr(e, scope);
				}
				self.attrpath(select.attrpath(), scope);
				if let Some(default) = select.default_expr() {
					self.expr(default, scope);
				}
			}
			ast::Expr::HasAttr(has) => {
				if let Some(e) = has.expr() {
					self.expr(e, scope);
				}
				self.attrpath(has.attrpath(), scope);
			}
			ast::Expr::Str(_)
			| ast::Expr::PathAbs(_)
			| ast::Expr::PathRel(_)
			| ast::Expr::PathHome(_) => {
				for e in interpolations(expr.any()) {
					self.expr(e, scope);
				}
			}
			ast::Expr::Literal(_) | ast::Expr::PathSearch(_) | ast::Expr::CurPos(_) => {}
			ast::Expr::Apply(_)
			| ast::Expr::Assert(_)
			| ast::Expr::IfElse(_)
			| ast::Expr::List(_)
			| ast::Expr::BinOp(_)
			| ast::Expr::Paren(_)
			| ast::Expr::UnaryOp(_) => {
				for child in expr.child_nodes() {
					if let Some(e) = child.cast::<ast::Expr>() {
						self.expr(e, scope);
					}
				}
			}
		}
	}
}

/// The arguments of the whole call `f a b c` that `apply` is part of, in
/// order, and the name of the function: `c` in `a.b.c x`.
pub fn call<'a>(apply: ast::Apply<'a>) -> (Option<&'a str>, Vec<ast::Expr<'a>>) {
	let (function, arguments) = whole_call(apply);
	let name = match function.map(crate::eval::strip_parens) {
		Some(ast::Expr::Ident(ident)) => Some(ident.text()),
		Some(ast::Expr::Select(select)) => select
			.attrpath()
			.and_then(|p| p.attrs().last())
			.map(|a| a.text()),
		_ => None,
	};
	(name, arguments)
}

/// The outermost application of the whole call that `apply` is part of.
pub fn top_of_call(apply: ast::Apply<'_>) -> ast::Apply<'_> {
	let mut top = apply;
	while let Some(parent) = top.parent().and_then(|p| p.cast::<ast::Apply>()) {
		if parent.lambda().map(|l| l.id()) != Some(top.id()) {
			break;
		}
		top = parent;
	}
	top
}

/// The function and the arguments of the whole call that `apply` is part of.
pub fn whole_call<'a>(apply: ast::Apply<'a>) -> (Option<ast::Expr<'a>>, Vec<ast::Expr<'a>>) {
	let top = top_of_call(apply);
	let mut arguments = Vec::new();
	let mut function = Some(ast::Expr::Apply(top));
	while let Some(ast::Expr::Apply(inner)) = function {
		arguments.extend(inner.argument());
		function = inner.lambda();
	}
	arguments.reverse();
	(function, arguments)
}
