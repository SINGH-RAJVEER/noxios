//! Typed views of a [`Tree`], with the names and accessors of rnix's typed
//! AST. Each view is a copyable reference to the tree and a node index, so
//! moving through the tree allocates nothing.

use std::borrow::Cow;
use std::fmt;

use rnix::SyntaxKind::{self, *};
use rnix::TextRange;

use super::{NodeId, Tree};

pub use rnix::ast::{BinOpKind, UnaryOpKind};

/// A typed node of the tree.
pub trait AstNode<'a>: Copy {
	fn tree(&self) -> &'a Tree<'a>;
	fn id(&self) -> NodeId;

	fn kind(&self) -> SyntaxKind {
		self.tree().node(self.id()).kind
	}

	fn text_range(&self) -> TextRange {
		self.tree().range(self.id())
	}

	/// The source text of the node.
	fn text(&self) -> &'a str {
		self.tree().text(self.id())
	}

	/// The node's index of its first token, for the tokens it contains.
	fn first_token_index(&self) -> u32 {
		self.tree().node(self.id()).first
	}

	fn last_token_index(&self) -> u32 {
		self.tree().node(self.id()).last
	}

	fn first_token(&self) -> SyntaxToken<'a> {
		SyntaxToken {
			tree: self.tree(),
			idx: self.first_token_index(),
		}
	}

	fn last_token(&self) -> SyntaxToken<'a> {
		SyntaxToken {
			tree: self.tree(),
			idx: self.last_token_index(),
		}
	}

	/// This node, untyped.
	fn any(&self) -> AnyNode<'a> {
		AnyNode {
			tree: self.tree(),
			id: self.id(),
		}
	}

	/// The child nodes, untyped.
	fn child_nodes(&self) -> impl Iterator<Item = AnyNode<'a>> + 'a {
		let tree = self.tree();
		tree.child_ids(self.id())
			.iter()
			.map(move |&id| AnyNode { tree, id })
	}

	/// The node containing this one.
	fn parent(&self) -> Option<AnyNode<'a>> {
		let tree = self.tree();
		tree.parent(self.id()).map(|id| AnyNode { tree, id })
	}

	/// The kinds and ranges of every node below this one, itself included,
	/// in preorder.
	fn descendants(&self) -> Descendants<'a> {
		Descendants {
			tree: self.tree(),
			stack: vec![self.id()],
		}
	}

	/// Whether any token directly in this node, outside its child nodes, has
	/// kind `kind`.
	fn has_own_token(&self, kind: SyntaxKind) -> bool {
		self.own_tokens().any(|token| token.kind() == kind)
	}

	/// The tokens directly in this node, outside its child nodes, as rnix's
	/// `children_with_tokens` yields them.
	fn own_tokens(&self) -> OwnTokens<'a> {
		let tree = self.tree();
		let node = tree.node(self.id());
		OwnTokens {
			tree,
			next: node.first,
			last: node.last,
			children: tree.child_ids(self.id()),
		}
	}
}

/// A non-trivia token.
#[derive(Clone, Copy)]
pub struct SyntaxToken<'a> {
	tree: &'a Tree<'a>,
	idx: u32,
}

impl<'a> SyntaxToken<'a> {
	pub fn kind(&self) -> SyntaxKind {
		self.tree.token(self.idx).kind
	}

	pub fn text(&self) -> &'a str {
		self.tree.token_text(self.idx)
	}

	pub fn text_range(&self) -> TextRange {
		self.tree.token_range(self.idx)
	}

	/// The value of a number token.
	pub fn value<T: std::str::FromStr>(&self) -> Result<T, T::Err> {
		self.text().parse()
	}
}

impl fmt::Debug for SyntaxToken<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"{:?}@{:?} {:?}",
			self.kind(),
			self.text_range(),
			self.text()
		)
	}
}

/// Iterator over the tokens of a node outside its child nodes.
pub struct OwnTokens<'a> {
	tree: &'a Tree<'a>,
	next: u32,
	last: u32,
	children: &'a [NodeId],
}

impl<'a> Iterator for OwnTokens<'a> {
	type Item = SyntaxToken<'a>;

	fn next(&mut self) -> Option<Self::Item> {
		loop {
			if self.next > self.last {
				return None;
			}
			match self.children.first().map(|&c| self.tree.node(c)) {
				Some(child) if child.first <= self.next => {
					self.next = child.last + 1;
					self.children = &self.children[1..];
				}
				_ => {
					let idx = self.next;
					self.next += 1;
					return Some(SyntaxToken {
						tree: self.tree,
						idx,
					});
				}
			}
		}
	}
}

/// Preorder iterator over node ids, with each node's kind and range.
pub struct Descendants<'a> {
	tree: &'a Tree<'a>,
	stack: Vec<NodeId>,
}

impl<'a> Iterator for Descendants<'a> {
	type Item = AnyNode<'a>;

	fn next(&mut self) -> Option<Self::Item> {
		let id = self.stack.pop()?;
		self.stack.extend(self.tree.child_ids(id).iter().rev());
		Some(AnyNode {
			tree: self.tree,
			id,
		})
	}
}

macro_rules! node {
	($($name:ident),* $(,)?) => {$(
		#[derive(Clone, Copy)]
		pub struct $name<'a> {
			tree: &'a Tree<'a>,
			id: NodeId,
		}

		impl<'a> AstNode<'a> for $name<'a> {
			fn tree(&self) -> &'a Tree<'a> {
				self.tree
			}

			fn id(&self) -> NodeId {
				self.id
			}
		}

		impl fmt::Debug for $name<'_> {
			fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
				write!(f, "{}@{:?}", stringify!($name), self.text_range())
			}
		}

		impl fmt::Display for $name<'_> {
			fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
				f.write_str(self.text())
			}
		}

		impl PartialEq for $name<'_> {
			fn eq(&self, other: &Self) -> bool {
				std::ptr::eq(self.tree, other.tree) && self.id == other.id
			}
		}

		impl Eq for $name<'_> {}
	)*};
}

node! {
	AnyNode, Apply, Assert, Attrpath, AttrpathValue, AttrSet, BinOp, CurPos, Dynamic, HasAttr,
	Ident, IdentParam, IfElse, Inherit, InheritFrom, Interpol, Lambda, LegacyLet, LetIn, List,
	Literal, Paren, PatBind, PatEntry, PathAbs, PathHome, PathRel, PathSearch, Pattern, Select,
	Str, UnaryOp, With,
}

impl<'a> AnyNode<'a> {
	/// Another node of the same tree.
	pub(crate) fn at(self, id: NodeId) -> Self {
		Self {
			tree: self.tree,
			id,
		}
	}

	pub fn cast<T: Cast<'a>>(self) -> Option<T> {
		T::cast(self.tree, self.id)
	}
}

/// Conversion of an untyped node into a typed view.
pub trait Cast<'a>: Sized {
	fn cast(tree: &'a Tree<'a>, id: NodeId) -> Option<Self>;
}

macro_rules! cast {
	($($name:ident = $kind:ident),* $(,)?) => {$(
		impl<'a> Cast<'a> for $name<'a> {
			fn cast(tree: &'a Tree<'a>, id: NodeId) -> Option<Self> {
				(tree.node(id).kind == $kind).then_some(Self { tree, id })
			}
		}
	)*};
}

cast! {
	Apply = NODE_APPLY, Assert = NODE_ASSERT, Attrpath = NODE_ATTRPATH,
	AttrpathValue = NODE_ATTRPATH_VALUE, AttrSet = NODE_ATTR_SET, BinOp = NODE_BIN_OP,
	CurPos = NODE_CUR_POS, Dynamic = NODE_DYNAMIC, HasAttr = NODE_HAS_ATTR, Ident = NODE_IDENT,
	IdentParam = NODE_IDENT_PARAM, IfElse = NODE_IF_ELSE, Inherit = NODE_INHERIT,
	InheritFrom = NODE_INHERIT_FROM, Interpol = NODE_INTERPOL, Lambda = NODE_LAMBDA,
	LegacyLet = NODE_LEGACY_LET, LetIn = NODE_LET_IN, List = NODE_LIST, Literal = NODE_LITERAL,
	Paren = NODE_PAREN, PatBind = NODE_PAT_BIND, PatEntry = NODE_PAT_ENTRY,
	PathAbs = NODE_PATH_ABS, PathHome = NODE_PATH_HOME, PathRel = NODE_PATH_REL,
	PathSearch = NODE_PATH_SEARCH, Pattern = NODE_PATTERN, Select = NODE_SELECT,
	Str = NODE_STRING, UnaryOp = NODE_UNARY_OP, With = NODE_WITH,
}

/// The child nodes of a node that cast to `T`, in order.
pub struct AstChildren<'a, T> {
	tree: &'a Tree<'a>,
	ids: std::slice::Iter<'a, NodeId>,
	_kind: std::marker::PhantomData<T>,
}

impl<T> Clone for AstChildren<'_, T> {
	fn clone(&self) -> Self {
		Self {
			tree: self.tree,
			ids: self.ids.clone(),
			_kind: std::marker::PhantomData,
		}
	}
}

impl<'a, T: Cast<'a>> Iterator for AstChildren<'a, T> {
	type Item = T;

	fn next(&mut self) -> Option<T> {
		self.ids.by_ref().find_map(|&id| T::cast(self.tree, id))
	}
}

fn children<'a, T: Cast<'a>>(tree: &'a Tree<'a>, id: NodeId) -> AstChildren<'a, T> {
	AstChildren {
		tree,
		ids: tree.child_ids(id).iter(),
		_kind: std::marker::PhantomData,
	}
}

/// The `n`th child node of `id` that casts to `T`, as rnix's `nth`.
fn nth<'a, T: Cast<'a>>(tree: &'a Tree<'a>, id: NodeId, n: usize) -> Option<T> {
	children(tree, id).nth(n)
}

/// An expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expr<'a> {
	Apply(Apply<'a>),
	Assert(Assert<'a>),
	IfElse(IfElse<'a>),
	Select(Select<'a>),
	Str(Str<'a>),
	PathAbs(PathAbs<'a>),
	PathRel(PathRel<'a>),
	PathHome(PathHome<'a>),
	PathSearch(PathSearch<'a>),
	Literal(Literal<'a>),
	Lambda(Lambda<'a>),
	LegacyLet(LegacyLet<'a>),
	LetIn(LetIn<'a>),
	List(List<'a>),
	BinOp(BinOp<'a>),
	Paren(Paren<'a>),
	AttrSet(AttrSet<'a>),
	UnaryOp(UnaryOp<'a>),
	Ident(Ident<'a>),
	With(With<'a>),
	HasAttr(HasAttr<'a>),
	CurPos(CurPos<'a>),
}

impl<'a> Expr<'a> {
	pub(super) fn new(tree: &'a Tree<'a>, id: NodeId) -> Self {
		Self::cast(tree, id).expect("an expression node")
	}

	fn inner(&self) -> (&'a Tree<'a>, NodeId) {
		macro_rules! each {
			($($variant:ident),*) => {
				match self { $(Expr::$variant(n) => (n.tree, n.id),)* }
			};
		}
		each!(
			Apply, Assert, IfElse, Select, Str, PathAbs, PathRel, PathHome, PathSearch, Literal,
			Lambda, LegacyLet, LetIn, List, BinOp, Paren, AttrSet, UnaryOp, Ident, With, HasAttr,
			CurPos
		)
	}
}

impl<'a> Cast<'a> for Expr<'a> {
	fn cast(tree: &'a Tree<'a>, id: NodeId) -> Option<Self> {
		Some(match tree.node(id).kind {
			NODE_APPLY => Expr::Apply(Apply { tree, id }),
			NODE_ASSERT => Expr::Assert(Assert { tree, id }),
			NODE_IF_ELSE => Expr::IfElse(IfElse { tree, id }),
			NODE_SELECT => Expr::Select(Select { tree, id }),
			NODE_STRING => Expr::Str(Str { tree, id }),
			NODE_PATH_ABS => Expr::PathAbs(PathAbs { tree, id }),
			NODE_PATH_REL => Expr::PathRel(PathRel { tree, id }),
			NODE_PATH_HOME => Expr::PathHome(PathHome { tree, id }),
			NODE_PATH_SEARCH => Expr::PathSearch(PathSearch { tree, id }),
			NODE_LITERAL => Expr::Literal(Literal { tree, id }),
			NODE_LAMBDA => Expr::Lambda(Lambda { tree, id }),
			NODE_LEGACY_LET => Expr::LegacyLet(LegacyLet { tree, id }),
			NODE_LET_IN => Expr::LetIn(LetIn { tree, id }),
			NODE_LIST => Expr::List(List { tree, id }),
			NODE_BIN_OP => Expr::BinOp(BinOp { tree, id }),
			NODE_PAREN => Expr::Paren(Paren { tree, id }),
			NODE_ATTR_SET => Expr::AttrSet(AttrSet { tree, id }),
			NODE_UNARY_OP => Expr::UnaryOp(UnaryOp { tree, id }),
			NODE_IDENT => Expr::Ident(Ident { tree, id }),
			NODE_WITH => Expr::With(With { tree, id }),
			NODE_HAS_ATTR => Expr::HasAttr(HasAttr { tree, id }),
			NODE_CUR_POS => Expr::CurPos(CurPos { tree, id }),
			_ => return None,
		})
	}
}

impl<'a> AstNode<'a> for Expr<'a> {
	fn tree(&self) -> &'a Tree<'a> {
		self.inner().0
	}

	fn id(&self) -> NodeId {
		self.inner().1
	}
}

/// An attribute name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attr<'a> {
	Ident(Ident<'a>),
	Dynamic(Dynamic<'a>),
	Str(Str<'a>),
}

impl<'a> Cast<'a> for Attr<'a> {
	fn cast(tree: &'a Tree<'a>, id: NodeId) -> Option<Self> {
		Some(match tree.node(id).kind {
			NODE_IDENT => Attr::Ident(Ident { tree, id }),
			NODE_DYNAMIC => Attr::Dynamic(Dynamic { tree, id }),
			NODE_STRING => Attr::Str(Str { tree, id }),
			_ => return None,
		})
	}
}

impl<'a> AstNode<'a> for Attr<'a> {
	fn tree(&self) -> &'a Tree<'a> {
		match self {
			Attr::Ident(n) => n.tree,
			Attr::Dynamic(n) => n.tree,
			Attr::Str(n) => n.tree,
		}
	}

	fn id(&self) -> NodeId {
		match self {
			Attr::Ident(n) => n.id,
			Attr::Dynamic(n) => n.id,
			Attr::Str(n) => n.id,
		}
	}
}

/// A function parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Param<'a> {
	Pattern(Pattern<'a>),
	IdentParam(IdentParam<'a>),
}

impl<'a> Cast<'a> for Param<'a> {
	fn cast(tree: &'a Tree<'a>, id: NodeId) -> Option<Self> {
		Some(match tree.node(id).kind {
			NODE_PATTERN => Param::Pattern(Pattern { tree, id }),
			NODE_IDENT_PARAM => Param::IdentParam(IdentParam { tree, id }),
			_ => return None,
		})
	}
}

/// A binding in an attribute set or `let`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry<'a> {
	Inherit(Inherit<'a>),
	AttrpathValue(AttrpathValue<'a>),
}

impl<'a> Cast<'a> for Entry<'a> {
	fn cast(tree: &'a Tree<'a>, id: NodeId) -> Option<Self> {
		Some(match tree.node(id).kind {
			NODE_INHERIT => Entry::Inherit(Inherit { tree, id }),
			NODE_ATTRPATH_VALUE => Entry::AttrpathValue(AttrpathValue { tree, id }),
			_ => return None,
		})
	}
}

/// Nodes holding bindings.
pub trait HasEntry<'a>: AstNode<'a> {
	fn entries(&self) -> AstChildren<'a, Entry<'a>> {
		children(self.tree(), self.id())
	}

	fn attrpath_values(&self) -> AstChildren<'a, AttrpathValue<'a>> {
		children(self.tree(), self.id())
	}

	fn inherits(&self) -> AstChildren<'a, Inherit<'a>> {
		children(self.tree(), self.id())
	}
}

impl<'a> HasEntry<'a> for LegacyLet<'a> {}
impl<'a> HasEntry<'a> for LetIn<'a> {}
impl<'a> HasEntry<'a> for AttrSet<'a> {}

macro_rules! nth_getter {
	($ty:ident: $($name:ident -> $out:ident [$n:expr]),* $(,)?) => {
		impl<'a> $ty<'a> {
			$(
				pub fn $name(&self) -> Option<$out<'a>> {
					nth(self.tree, self.id, $n)
				}
			)*
		}
	};
}

nth_getter!(Apply: lambda -> Expr[0], argument -> Expr[1]);
nth_getter!(Assert: condition -> Expr[0], body -> Expr[1]);
nth_getter!(Dynamic: expr -> Expr[0]);
nth_getter!(IfElse: condition -> Expr[0], body -> Expr[1], else_body -> Expr[2]);
nth_getter!(Select: expr -> Expr[0], attrpath -> Attrpath[0], default_expr -> Expr[1]);
nth_getter!(Inherit: from -> InheritFrom[0]);
nth_getter!(InheritFrom: expr -> Expr[0]);
nth_getter!(Interpol: expr -> Expr[0]);
nth_getter!(Lambda: param -> Param[0], body -> Expr[0]);
nth_getter!(LetIn: body -> Expr[0]);
nth_getter!(BinOp: lhs -> Expr[0], rhs -> Expr[1]);
nth_getter!(Paren: expr -> Expr[0]);
nth_getter!(PatBind: ident -> Ident[0]);
nth_getter!(PatEntry: ident -> Ident[0], default -> Expr[1]);
nth_getter!(IdentParam: ident -> Ident[0]);
nth_getter!(Pattern: pat_bind -> PatBind[0]);
nth_getter!(UnaryOp: expr -> Expr[0]);
nth_getter!(With: namespace -> Expr[0], body -> Expr[1]);
nth_getter!(HasAttr: expr -> Expr[0], attrpath -> Attrpath[0]);

impl<'a> Attrpath<'a> {
	pub fn attrs(&self) -> AstChildren<'a, Attr<'a>> {
		children(self.tree, self.id)
	}
}

impl<'a> Inherit<'a> {
	pub fn attrs(&self) -> AstChildren<'a, Attr<'a>> {
		children(self.tree, self.id)
	}
}

impl<'a> AttrpathValue<'a> {
	pub fn attrpath(&self) -> Option<Attrpath<'a>> {
		nth(self.tree, self.id, 0)
	}

	pub fn value(&self) -> Option<Expr<'a>> {
		nth(self.tree, self.id, 0)
	}
}

impl<'a> List<'a> {
	pub fn items(&self) -> AstChildren<'a, Expr<'a>> {
		children(self.tree, self.id)
	}
}

impl<'a> Pattern<'a> {
	pub fn pat_entries(&self) -> AstChildren<'a, PatEntry<'a>> {
		children(self.tree, self.id)
	}

	pub fn ellipsis_token(&self) -> Option<SyntaxToken<'a>> {
		self.own_tokens().find(|t| t.kind() == TOKEN_ELLIPSIS)
	}
}

impl<'a> AttrSet<'a> {
	pub fn rec_token(&self) -> Option<SyntaxToken<'a>> {
		self.own_tokens().find(|t| t.kind() == TOKEN_REC)
	}
}

impl<'a> Select<'a> {
	pub fn or_token(&self) -> Option<SyntaxToken<'a>> {
		self.own_tokens().find(|t| t.kind() == TOKEN_OR)
	}
}

impl<'a> Ident<'a> {
	/// The identifier, which rnix gives the kind `TOKEN_IDENT` even where
	/// it is spelled `or`.
	pub fn ident_token(&self) -> Option<SyntaxToken<'a>> {
		Some(self.first_token())
	}
}

impl<'a> CurPos<'a> {
	pub fn cur_pos_token(&self) -> Option<SyntaxToken<'a>> {
		Some(self.first_token())
	}
}

impl<'a> BinOp<'a> {
	pub fn operator(&self) -> Option<BinOpKind> {
		self.own_tokens()
			.find_map(|t| BinOpKind::from_kind(t.kind()))
	}

	/// The operator token, between the operands.
	pub fn operator_token(&self) -> Option<SyntaxToken<'a>> {
		self.own_tokens()
			.find(|t| BinOpKind::from_kind(t.kind()).is_some())
	}
}

impl<'a> UnaryOp<'a> {
	pub fn operator(&self) -> Option<UnaryOpKind> {
		self.own_tokens()
			.find_map(|t| UnaryOpKind::from_kind(t.kind()))
	}

	pub fn operator_token(&self) -> Option<SyntaxToken<'a>> {
		self.own_tokens()
			.find(|t| UnaryOpKind::from_kind(t.kind()).is_some())
	}
}

/// The value of a number or URI literal.
#[derive(Clone, Copy, Debug)]
pub enum LiteralKind<'a> {
	Float(SyntaxToken<'a>),
	Integer(SyntaxToken<'a>),
	Uri(SyntaxToken<'a>),
}

impl<'a> Literal<'a> {
	pub fn kind(&self) -> LiteralKind<'a> {
		let token = self.first_token();
		match token.kind() {
			TOKEN_FLOAT => LiteralKind::Float(token),
			TOKEN_INTEGER => LiteralKind::Integer(token),
			TOKEN_URI => LiteralKind::Uri(token),
			kind => unreachable!("literal token {kind:?}"),
		}
	}
}

/// A part of a string or path: literal text or an interpolation.
#[derive(Clone, Debug, PartialEq)]
pub enum InterpolPart<'a, T> {
	Literal(T),
	Interpolation(Interpol<'a>),
}

/// The literal tokens and interpolations directly in `node`, in order.
fn parts<'a>(
	node: &impl AstNode<'a>,
	literal: impl Fn(SyntaxKind) -> bool,
) -> Vec<InterpolPart<'a, SyntaxToken<'a>>> {
	let tree = node.tree();
	let mut out = Vec::new();
	let mut children = tree.child_ids(node.id()).iter().copied().peekable();
	let (first, last) = (node.first_token_index(), node.last_token_index());
	let mut idx = first;
	while idx <= last {
		if let Some(&child) = children.peek()
			&& tree.node(child).first == idx
		{
			children.next();
			out.push(InterpolPart::Interpolation(Interpol { tree, id: child }));
			idx = tree.node(child).last + 1;
			continue;
		}
		let token = SyntaxToken { tree, idx };
		if literal(token.kind()) {
			out.push(InterpolPart::Literal(token));
		}
		idx += 1;
	}
	out
}

impl<'a> Str<'a> {
	/// Whether the string is an indented `''` string.
	pub fn is_multiline(&self) -> bool {
		self.first_token().text() == "''"
	}

	pub fn parts(&self) -> impl Iterator<Item = InterpolPart<'a, SyntaxToken<'a>>> + use<'a> {
		parts(self, |kind| kind == TOKEN_STRING_CONTENT).into_iter()
	}

	/// The text of a `"` string without interpolations or escapes, which is
	/// its value.
	pub fn plain_text(&self) -> Option<&'a str> {
		let (first, last) = (self.first_token_index(), self.last_token_index());
		let content = self.tree.token(first + 1);
		if last != first + 2 || content.kind != TOKEN_STRING_CONTENT || self.is_multiline() {
			return None;
		}
		let text = self.tree.token_text(first + 1);
		(!text.contains('\\') && !(self.tree.facts.carriage_return && text.contains('\r')))
			.then_some(text)
	}

	/// The parts with indentation stripped and escapes interpreted, as
	/// rnix's `Str::normalized_parts`.
	pub fn normalized_parts(&self) -> Vec<InterpolPart<'a, Cow<'a, str>>> {
		let multiline = self.is_multiline();
		let mut is_first_literal = true;
		let mut at_start_of_line = true;
		let mut min_indent = 1000000;
		let mut cur_indent = 0;
		let mut n = 0;
		let mut first_is_literal = false;
		let parts: Vec<_> = self.parts().collect();

		if multiline {
			for part in &parts {
				match part {
					InterpolPart::Interpolation(_) => {
						if at_start_of_line {
							at_start_of_line = false;
							min_indent = min_indent.min(cur_indent);
						}
						n += 1;
					}
					InterpolPart::Literal(literal) => {
						let mut token_text = literal.text();
						if n == 0 {
							first_is_literal = true;
						}
						if is_first_literal && first_is_literal {
							is_first_literal = false;
							if let Some(p) = token_text.find('\n')
								&& token_text[0..p].chars().all(|c| c == ' ')
							{
								token_text = &token_text[p + 1..]
							}
						}
						for line in token_text.split_inclusive('\n') {
							let (text, ends) = match line.strip_suffix('\n') {
								Some(text) => (text, true),
								None => (line, false),
							};
							if at_start_of_line {
								let indent = text.len() - text.trim_start_matches(' ').len();
								cur_indent += indent;
								if indent < text.len() {
									at_start_of_line = false;
									min_indent = min_indent.min(cur_indent);
								}
							}
							if ends {
								at_start_of_line = true;
								cur_indent = 0;
							}
						}
						n += 1;
					}
				}
			}
		}

		let mut normalized_parts = Vec::new();
		let mut cur_dropped = 0;
		let mut i = 0;
		is_first_literal = true;
		at_start_of_line = true;
		for part in parts {
			match part {
				InterpolPart::Interpolation(interpol) => {
					at_start_of_line = false;
					cur_dropped = 0;
					normalized_parts.push(InterpolPart::Interpolation(interpol));
					i += 1;
				}
				InterpolPart::Literal(literal) => {
					let mut token_text = literal.text();
					if multiline {
						if is_first_literal && first_is_literal {
							is_first_literal = false;
							if let Some(p) = token_text.find('\n')
								&& token_text[0..p].chars().all(|c| c == ' ')
							{
								token_text = &token_text[p + 1..];
								if token_text.is_empty() {
									i += 1;
									continue;
								}
							}
						}
						let mut str = String::with_capacity(token_text.len());
						for line in token_text.split_inclusive('\n') {
							let mut kept = line;
							if at_start_of_line {
								let text = line.trim_start_matches(' ');
								let indent = line.len() - text.len();
								// The spaces up to the common indentation go.
								let dropped = indent.min(min_indent.saturating_sub(cur_dropped));
								kept = &line[dropped..];
								cur_dropped += indent;
								if !text.is_empty() {
									at_start_of_line = false;
									cur_dropped = 0;
								}
							}
							str.push_str(kept);
							if line.ends_with('\n') {
								at_start_of_line = true;
								cur_dropped = 0;
							}
						}
						if i == n - 1
							&& let Some(p) = str.rfind('\n')
							&& str[p + 1..].chars().all(|c| c == ' ')
						{
							str.truncate(p + 1);
						}
						let value = match unescape(&str, multiline) {
							Cow::Borrowed(_) => str,
							Cow::Owned(value) => value,
						};
						normalized_parts.push(InterpolPart::Literal(value.into()));
						i += 1;
					} else {
						normalized_parts
							.push(InterpolPart::Literal(unescape(token_text, multiline)));
					}
				}
			}
		}
		normalized_parts
	}
}

macro_rules! path_parts {
	($($ty:ident),*) => {$(
		impl<'a> $ty<'a> {
			pub fn parts(&self) -> Vec<InterpolPart<'a, SyntaxToken<'a>>> {
				parts(self, |kind| {
					matches!(kind, TOKEN_PATH_ABS | TOKEN_PATH_REL | TOKEN_PATH_HOME)
				})
			}
		}
	)*};
}

path_parts!(PathAbs, PathRel, PathHome);

impl<'a> PathSearch<'a> {
	pub fn content(&self) -> Option<SyntaxToken<'a>> {
		Some(self.first_token())
	}
}

/// Interpret the escape sequences of a string part, as rnix's `unescape`.
fn unescape(input: &str, multiline: bool) -> Cow<'_, str> {
	let special = if multiline { &['\''][..] } else { &['"', '\\'] };
	if !input.contains(special) {
		return Cow::Borrowed(input);
	}
	let mut output = String::with_capacity(input.len());
	let mut input = input.chars().peekable();
	loop {
		match input.next() {
			None => break,
			Some('"') if !multiline => break,
			Some('\\') if !multiline => match input.next() {
				None => break,
				Some('n') => output.push('\n'),
				Some('r') => output.push('\r'),
				Some('t') => output.push('\t'),
				Some(c) => output.push(c),
			},
			Some('\'') if multiline => match input.next() {
				None => {
					output.push('\'');
				}
				Some('\'') => match input.peek() {
					Some('\'') => {
						input.next().unwrap();
						output.push_str("''");
					}
					Some('$') => {
						input.next().unwrap();
						output.push('$');
					}
					Some('\\') => {
						input.next().unwrap();
						match input.next() {
							None => break,
							Some('n') => output.push('\n'),
							Some('r') => output.push('\r'),
							Some('t') => output.push('\t'),
							Some(c) => output.push(c),
						}
					}
					_ => break,
				},
				Some(c) => {
					output.push('\'');
					output.push(c);
				}
			},
			Some(c) => output.push(c),
		}
	}
	Cow::Owned(output)
}

impl fmt::Display for Expr<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.text())
	}
}

impl fmt::Display for Attr<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.text())
	}
}
