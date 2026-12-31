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
	pub(crate) facts: Facts,
}

/// What the parser notices about a source, so that checks for rare constructs
/// need not walk the tree or read the text again.
#[derive(Default)]
pub(crate) struct Facts {
	/// Whether an identifier is spelled `or`.
	pub(crate) or_ident: bool,
	/// Whether the text has a carriage return or a NUL byte.
	pub(crate) carriage_return: bool,
	pub(crate) nul: bool,
	/// The attribute sets and `let`s, in the order they start in.
	pub(crate) binding_nodes: Vec<NodeId>,
}

/// The syntax errors of `src`, which [`parse`] rejected: those rnix reports,
/// and before them one it lets pass, if that comes first.
///
/// # Panics
///
/// If there is no error to report: the parsers then disagree, which is a bug,
/// and an empty list would reach the user as an error without a message.
pub fn errors(src: &str) -> Vec<rnix::ParseError> {
	use rnix::ParseError::*;
	let parsed = rnix::Root::parse(src);
	let mut errors = parsed.errors().to_vec();
	if let Some((range, error)) = unclosed(&parsed.syntax()) {
		let first = match errors.first() {
			Some(
				Unexpected(range)
				| UnexpectedExtra(range)
				| UnexpectedWanted(_, range, _)
				| UnexpectedDoubleBind(range)
				| DuplicatedArgs(range, _),
			) => usize::from(range.start()),
			_ => src.len(),
		};
		if usize::from(range.start()) <= first {
			errors.insert(0, error);
		}
	}
	assert!(
		!errors.is_empty(),
		"BUG: the compact parser rejected a source rnix accepts"
	);
	errors
}

/// The first parenthesis or dynamic attribute that something other than its
/// closing token ends. rnix takes the next token for the closing one without
/// looking at it, and accepts any number of expressions in `${}`.
fn unclosed(root: &rnix::SyntaxNode) -> Option<(TextRange, rnix::ParseError)> {
	use SyntaxKind::*;
	let wanted = |kind, range, wanted: SyntaxKind| {
		let error = rnix::ParseError::UnexpectedWanted(kind, range, [wanted].into());
		(range, error)
	};
	root.descendants()
		.filter_map(|node| match node.kind() {
			NODE_PAREN => {
				let last = node
					.children_with_tokens()
					.filter(|child| !matches!(child.kind(), TOKEN_WHITESPACE | TOKEN_COMMENT))
					.last()?
					.into_token()?;
				(!matches!(last.kind(), TOKEN_L_PAREN | TOKEN_R_PAREN))
					.then(|| wanted(last.kind(), last.text_range(), TOKEN_R_PAREN))
			}
			NODE_DYNAMIC => {
				let mut expressions = node.children();
				if expressions.next().is_none() {
					let range = node
						.children_with_tokens()
						.find(|child| child.kind() == TOKEN_INTERPOL_END)?
						.text_range();
					return Some((range, rnix::ParseError::Unexpected(range)));
				}
				let extra = expressions.next()?.first_token()?;
				Some(wanted(extra.kind(), extra.text_range(), TOKEN_INTERPOL_END))
			}
			_ => None,
		})
		.min_by_key(|(range, _)| range.start())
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
	/// The same tree for `src`, which has to be the text it was parsed from.
	/// A tree can be kept without its text that way.
	pub(crate) fn with_source(self, src: &str) -> Tree<'_> {
		Tree {
			src,
			tokens: self.tokens,
			nodes: self.nodes,
			children: self.children,
			parents: self.parents,
			root: self.root,
			facts: self.facts,
		}
	}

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
	/// rnix reports no error, or only a later one, for these. The offsets are
	/// where CppNix 2.35.2 puts its error, or the comment that never ends.
	#[test]
	fn unclosed_brackets_are_errors() {
		for (src, offset) in [
			("(a /*", 3),
			("(a ^", 3),
			("(a ^ b)", 3),
			("((a ^", 4),
			("(1 + 2 ]", 7),
			("[ (a ]", 5),
			("{ x = (a ; }", 9),
			("x.${}", 4),
			("{ ${\"a\"; \"b\"} = 1; }", 7),
		] {
			assert!(super::parse(src).is_none(), "{src}");
			let range = match &super::errors(src)[0] {
				rnix::ParseError::Unexpected(range)
				| rnix::ParseError::UnexpectedWanted(_, range, _) => *range,
				error => panic!("{src}: {error}"),
			};
			assert_eq!(usize::from(range.start()), offset, "{src}");
		}
	}

	/// Every chain of three operators, some of them after `!`, `-` or `?`:
	/// accepted if rnix accepts it, and with its tree, which debug builds
	/// compare on each parse.
	#[test]
	fn operator_chains_match_rnix() {
		const OPERATORS: [&str; 17] = [
			"<|", "|>", "->", "||", "&&", "==", "!=", "<", "<=", ">", ">=", "//", "+", "-", "*",
			"/", "++",
		];
		const OPERANDS: [&str; 7] = ["a", "b", "!c", "-d", "e ? f", "!g ? h", "-!i"];
		let (mut accepted, mut rejected) = (0, 0);
		for chain in 0..17usize.pow(3) {
			let mut src = OPERANDS[chain % 7].to_owned();
			for (operator, operand) in [
				(chain % 17, chain / 5 % 7),
				(chain / 17 % 17, chain / 11 % 7),
				(chain / 289, chain / 23 % 7),
			] {
				src += &format!(" {} {}", OPERATORS[operator], OPERANDS[operand]);
			}
			let parsed = super::parse(&src).is_some();
			assert_eq!(parsed, rnix::Root::parse(&src).errors().is_empty(), "{src}");
			*(if parsed { &mut accepted } else { &mut rejected }) += 1;
		}
		assert!(accepted > 500 && rejected > 500, "{accepted}, {rejected}");
	}

	/// The parts of each string in `src`, with `None` for an interpolation.
	fn strings(src: &str) -> Option<Vec<Vec<Option<String>>>> {
		use super::ast::{AstNode, InterpolPart, Str};
		let tree = super::parse(src)?;
		let mut strings = Vec::new();
		for string in tree.expr().descendants().filter_map(|n| n.cast::<Str>()) {
			let mut values = Vec::new();
			for part in string.normalized_parts() {
				values.push(match part {
					InterpolPart::Literal(text) => Some(text.into_owned()),
					InterpolPart::Interpolation(_) => None,
				});
			}
			strings.push(values);
		}
		Some(strings)
	}

	fn rnix_strings(src: &str) -> Vec<Vec<Option<String>>> {
		use rnix::ast::{InterpolPart, Str};
		use rowan::ast::AstNode;
		let mut strings = Vec::new();
		let root = rnix::Root::parse(src).tree();
		for string in root.syntax().descendants().filter_map(Str::cast) {
			let mut values = Vec::new();
			for part in string.normalized_parts() {
				values.push(match part {
					InterpolPart::Literal(text) => Some(text),
					InterpolPart::Interpolation(_) => None,
				});
			}
			strings.push(values);
		}
		strings
	}

	#[test]
	fn string_values_match_rnix() {
		for src in [
			"\"\"",
			"\"a\\nb\\\"c\\${d}$${e} ${\"f\"} \\r\"",
			"\"line\n  next\"",
			"''''",
			"''  ''",
			"''\n''",
			"''\n    a\n      b\n\n  \n    c\n  ''",
			"''  a\n    b''",
			"''\n  a\n ${\"x\"}\n    b ${\"y\"} c\n  ''",
			"''\n    ${\"x\"}  a\n   ${\"y\"}\n''",
			"''\n\ta\n  \tb\n''",
			"''\n   ''${a} ''' ''\\n ' $${b}\n    c''",
			"''\r\n  a\r\n    b\r\n''",
		] {
			assert_eq!(strings(src), Some(rnix_strings(src)), "{src:?}");
		}
	}

	#[test]
	fn unfinished_strings_are_errors() {
		for src in [
			"\"", "\"\\", "\"a\\", "\"$", "\"$$", "\"${", "''", "''a'", "''a'''", "''a''\\",
			"''a''$", "''$",
		] {
			assert!(super::parse(src).is_none(), "{src:?}");
		}
	}

	/// Parse every file named in `NOXI_SYNTAX_CORPUS`, one path per line,
	/// and compare the strings and trees with rnix's. Debug builds compare the
	/// tree of each parse.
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
			let parse = || match strings(&src) {
				Some(strings) => {
					assert!(strings == rnix_strings(&src), "strings differ");
					true
				}
				None => false,
			};
			match std::panic::catch_unwind(parse) {
				Ok(true) => parsed += 1,
				Ok(false) if !accepted => rejected += 1,
				Ok(false) => disagreed.push(format!("{path}: rejected a source rnix accepts")),
				Err(_) => disagreed.push(format!("{path}: tree or strings differ")),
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
