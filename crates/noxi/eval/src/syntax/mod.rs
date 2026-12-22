//! A compact syntax tree for compilation.
//!
//! rnix builds a lossless rowan tree, which allocates a node or token for
//! every element and a cursor for every step through it. The compiler needs
//! neither the trivia nor the cursors, so this module parses its own tokens
//! into flat arrays instead: each node records its kind, the tokens it spans
//! and its child nodes. Typed views in [`ast`] read it as rnix's typed AST
//! does.
//!
//! Only programs without syntax errors are parsed here. On any error
//! [`parse`] returns `None`, and the caller parses the source with rnix to
//! report it, so error messages come from one place. The parser follows
//! rnix's grammar step for step, which gives every node the kind, children
//! and text range rnix gives it; debug builds check this against rnix for
//! each parse.

pub mod ast;
mod parser;
mod tokenizer;

use rnix::{SyntaxKind, TextRange, TextSize};

/// Index of a node in [`Tree::nodes`].
pub(crate) type NodeId = u32;

/// A non-trivia token: its kind and byte range in the source.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Token {
	pub(crate) kind: SyntaxKind,
	pub(crate) start: u32,
	pub(crate) end: u32,
}

/// A node: its kind, its first and last token, and its child nodes, which
/// are `Tree::children[children.0..children.0 + children.1]`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Node {
	pub(crate) kind: SyntaxKind,
	pub(crate) first: u32,
	pub(crate) last: u32,
	pub(crate) children: (u32, u32),
}

/// A parsed source file.
pub struct Tree<'s> {
	src: &'s str,
	pub(crate) tokens: Vec<Token>,
	pub(crate) nodes: Vec<Node>,
	pub(crate) children: Vec<NodeId>,
	/// The parent of each node; the root is its own parent.
	pub(crate) parents: Vec<NodeId>,
	root: NodeId,
}

/// The syntax errors rnix reports for `src`, which [`parse`] rejected.
///
/// # Panics
///
/// If rnix accepts `src`: the parsers then disagree, which is a bug, and an
/// empty list would reach the user as an error without a message.
pub fn errors(src: &str) -> Vec<rnix::ParseError> {
	let errors = rnix::Root::parse(src).errors().to_vec();
	assert!(
		!errors.is_empty(),
		"BUG: the compact parser rejected a source rnix accepts"
	);
	errors
}

/// Parse `src`, or return `None` if it has syntax errors; [`errors`] then
/// reports them.
pub fn parse(src: &str) -> Option<Tree<'_>> {
	let tree = parser::parse(src);
	#[cfg(debug_assertions)]
	match &tree {
		Some(tree) => tree.check_against_rnix(),
		None => drop(errors(src)),
	}
	tree
}

impl<'s> Tree<'s> {
	/// The expression the file consists of.
	pub fn expr(&self) -> ast::Expr<'_> {
		ast::Expr::new(self, self.root)
	}

	pub(crate) fn node(&self, id: NodeId) -> &Node {
		&self.nodes[id as usize]
	}

	pub(crate) fn parent(&self, id: NodeId) -> Option<NodeId> {
		let parent = self.parents[id as usize];
		(parent != id).then_some(parent)
	}

	pub(crate) fn child_ids(&self, id: NodeId) -> &[NodeId] {
		let (start, len) = self.node(id).children;
		&self.children[start as usize..(start + len) as usize]
	}

	pub(crate) fn token(&self, idx: u32) -> &Token {
		&self.tokens[idx as usize]
	}

	pub(crate) fn token_text(&self, idx: u32) -> &'s str {
		let token = self.token(idx);
		&self.src[token.start as usize..token.end as usize]
	}

	pub(crate) fn token_range(&self, idx: u32) -> TextRange {
		let token = self.token(idx);
		TextRange::new(TextSize::from(token.start), TextSize::from(token.end))
	}

	/// The text range of a node, from its first to its last token.
	pub(crate) fn range(&self, id: NodeId) -> TextRange {
		let node = self.node(id);
		TextRange::new(
			TextSize::from(self.token(node.first).start),
			TextSize::from(self.token(node.last).end),
		)
	}

	pub(crate) fn text(&self, id: NodeId) -> &'s str {
		let range = self.range(id);
		&self.src[usize::from(range.start())..usize::from(range.end())]
	}

	/// Every node in the subtree of `id`, in preorder.
	pub(crate) fn descendants(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
		let mut stack = vec![id];
		std::iter::from_fn(move || {
			let id = stack.pop()?;
			stack.extend(self.child_ids(id).iter().rev());
			Some(id)
		})
	}

	/// Compare every node's kind and range with rnix's tree of the source.
	#[cfg(debug_assertions)]
	fn check_against_rnix(&self) {
		let parsed = rnix::Root::parse(self.src);
		assert!(
			parsed.errors().is_empty(),
			"the compact parser accepted a source rnix rejects: {:?}",
			self.src
		);
		let root = parsed.syntax();
		let expected: Vec<_> = root
			.descendants()
			.skip(1)
			.map(|node| (node.kind(), node.text_range()))
			.collect();
		let actual: Vec<_> = self
			.descendants(self.root)
			.map(|id| (self.node(id).kind, self.range(id)))
			.collect();
		assert_eq!(
			expected, actual,
			"the compact parser disagrees with rnix on {:?}",
			self.src
		);
	}
}

#[cfg(test)]
mod tests {
	/// Parse every file named in `NOXI_SYNTAX_CORPUS`, one path per line,
	/// and compare the trees with rnix's. Debug builds compare each parse.
	#[test]
	#[ignore = "needs a corpus of Nix files"]
	fn corpus_matches_rnix() {
		let list = std::env::var("NOXI_SYNTAX_CORPUS").expect("NOXI_SYNTAX_CORPUS");
		let (mut parsed, mut rejected, mut disagreed) = (0, 0, Vec::new());
		for path in std::fs::read_to_string(list).unwrap().lines() {
			let Ok(src) = std::fs::read_to_string(path) else {
				continue;
			};
			let accepted = rnix::Root::parse(&src).errors().is_empty();
			match std::panic::catch_unwind(|| super::parse(&src).is_some()) {
				Ok(true) => parsed += 1,
				Ok(false) if !accepted => rejected += 1,
				Ok(false) => disagreed.push(format!("{path}: rejected a source rnix accepts")),
				Err(_) => disagreed.push(format!("{path}: tree differs")),
			}
		}
		eprintln!("{parsed} parsed, {rejected} rejected like rnix");
		assert!(disagreed.is_empty(), "{}", disagreed.join("\n"));
	}
}

#[cfg(test)]
mod bench {
	/// Time both parsers over `NOXI_SYNTAX_CORPUS`; run with `--release`.
	#[test]
	#[ignore = "needs a corpus of Nix files"]
	fn corpus_parse_speed() {
		let list = std::env::var("NOXI_SYNTAX_CORPUS").expect("NOXI_SYNTAX_CORPUS");
		let files: Vec<String> = std::fs::read_to_string(list)
			.unwrap()
			.lines()
			.filter_map(|p| std::fs::read_to_string(p).ok())
			.collect();
		let bytes: usize = files.iter().map(String::len).sum();
		let time = |f: &dyn Fn(&str) -> usize| {
			let start = std::time::Instant::now();
			let n: usize = files.iter().map(|s| f(s)).sum();
			(start.elapsed().as_secs_f64(), n)
		};
		let (rnix, _) = time(&|s| rnix::Root::parse(s).errors().len());
		let (compact, _) = time(&|s| super::parse(s).map_or(0, |t| t.nodes.len()));
		let mb = bytes as f64 / 1e6;
		eprintln!(
			"rnix {:.0} MB/s, compact {:.0} MB/s",
			mb / rnix,
			mb / compact
		);
	}
}
