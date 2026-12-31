//! rnix's recursive descent parser, step for step, over the non-trivia
//! tokens. Each function mirrors the rnix function of the same name; where
//! rnix records an error, this parser gives up and returns `Err`.
//!
//! rnix attaches trivia outside every node: it moves buffered trivia into the
//! tree before it starts a node, and leaves it buffered when it finishes one.
//! A node therefore spans from its first to its last token, which is all
//! this tree records.

use bstr::ByteSlice;
use rnix::SyntaxKind::{self, *};

use super::{Facts, Node, NodeId, Token, Tree};

/// Thrown by every step that rnix would report an error at.
struct Rejected;

type Result<T> = std::result::Result<T, Rejected>;

/// A position the parser can later wrap into a node, as rowan's
/// `Checkpoint`: the completed children and the next token at that point.
#[derive(Clone, Copy)]
struct Checkpoint {
	mark: u32,
	token: u32,
}

/// What an operator does with others of its level.
#[derive(Clone, Copy)]
enum Associates {
	Left,
	Right,
	Not,
}

/// The level of `!`, whose operand is a sum.
const INVERT: u8 = 9;

/// How tightly each token binds as a binary operator, or zero if it is none.
static BINARY: [(u8, Associates); NODE_WITH as usize + 1] = {
	use Associates::*;
	let mut table = [(0, Left); NODE_WITH as usize + 1];
	table[TOKEN_PIPE_LEFT as usize] = (1, Right);
	table[TOKEN_PIPE_RIGHT as usize] = (2, Left);
	table[TOKEN_IMPLICATION as usize] = (3, Right);
	table[TOKEN_OR_OR as usize] = (4, Left);
	table[TOKEN_AND_AND as usize] = (5, Left);
	table[TOKEN_EQUAL as usize] = (6, Not);
	table[TOKEN_NOT_EQUAL as usize] = (6, Not);
	table[TOKEN_LESS as usize] = (7, Not);
	table[TOKEN_LESS_OR_EQ as usize] = (7, Not);
	table[TOKEN_MORE as usize] = (7, Not);
	table[TOKEN_MORE_OR_EQ as usize] = (7, Not);
	table[TOKEN_UPDATE as usize] = (8, Right);
	table[TOKEN_ADD as usize] = (INVERT, Left);
	table[TOKEN_SUB as usize] = (INVERT, Left);
	table[TOKEN_MUL as usize] = (10, Left);
	table[TOKEN_DIV as usize] = (10, Left);
	table[TOKEN_CONCAT as usize] = (11, Right);
	table
};

struct Parser<'s> {
	src: &'s str,
	tokens: Vec<Token>,
	pos: u32,
	nodes: Vec<Node>,
	children: Vec<NodeId>,
	parents: Vec<NodeId>,
	/// Completed nodes whose parent is not.
	done: Vec<NodeId>,
	depth: u32,
	facts: Facts,
}

pub(super) fn parse(src: &str) -> Option<Tree<'_>> {
	u32::try_from(src.len()).ok()?;
	let tokens = super::tokenizer::tokenize(src)?;

	let mut parser = Parser {
		src,
		nodes: Vec::with_capacity(tokens.len()),
		children: Vec::with_capacity(tokens.len()),
		parents: Vec::with_capacity(tokens.len()),
		tokens,
		pos: 0,
		done: Vec::new(),
		depth: 0,
		facts: Facts {
			carriage_return: src.as_bytes().find_byte(b'\r').is_some(),
			nul: src.as_bytes().find_byte(b'\0').is_some(),
			..Default::default()
		},
	};
	parser.parse_expr().ok()?;
	if parser.peek().is_some() {
		return None;
	}
	let root = parser.done.pop()?;
	if !parser.done.is_empty() {
		return None;
	}
	// Nodes finish after those inside them. No two of these share a token.
	let mut facts = parser.facts;
	facts
		.binding_nodes
		.sort_unstable_by_key(|id| parser.nodes[*id as usize].first);
	Some(Tree {
		src,
		tokens: parser.tokens,
		nodes: parser.nodes,
		children: parser.children,
		parents: parser.parents,
		root,
		facts,
	})
}

impl Parser<'_> {
	fn peek(&self) -> Option<SyntaxKind> {
		self.tokens.get(self.pos as usize).map(|t| t.kind)
	}

	fn peek_ahead(&self, n: u32) -> Option<SyntaxKind> {
		self.tokens.get((self.pos + n) as usize).map(|t| t.kind)
	}

	fn bump(&mut self) -> Result<()> {
		if (self.pos as usize) < self.tokens.len() {
			self.pos += 1;
			Ok(())
		} else {
			Err(Rejected)
		}
	}

	fn checkpoint(&self) -> Checkpoint {
		Checkpoint {
			mark: self.done.len() as u32,
			token: self.pos,
		}
	}

	/// Complete a node of `kind` that starts at `from`: the nodes completed
	/// since then are its children.
	fn finish_node(&mut self, from: Checkpoint, kind: SyntaxKind) -> Result<()> {
		// A node without tokens only arises from an error.
		if self.pos <= from.token {
			return Err(Rejected);
		}
		let id = self.nodes.len() as NodeId;
		let start = self.children.len() as u32;
		for &child in &self.done[from.mark as usize..] {
			self.parents[child as usize] = id;
			self.children.push(child);
		}
		self.done.truncate(from.mark as usize);
		self.push_node(Node {
			kind,
			first: from.token,
			last: self.pos - 1,
			children: (start, self.children.len() as u32 - start),
		});
		Ok(())
	}

	fn push_node(&mut self, node: Node) {
		let id = self.nodes.len() as NodeId;
		if matches!(node.kind, NODE_ATTR_SET | NODE_LET_IN) {
			self.facts.binding_nodes.push(id);
		}
		self.nodes.push(node);
		// Until it has a parent, if it ever has.
		self.parents.push(id);
		self.done.push(id);
	}

	/// Complete a node of `kind` that is the next token, which there has to be.
	fn token_node(&mut self, kind: SyntaxKind) {
		self.push_node(Node {
			kind,
			first: self.pos,
			last: self.pos,
			children: (self.children.len() as u32, 0),
		});
		self.pos += 1;
	}

	fn expect_peek_any(&self, allowed: &[SyntaxKind]) -> Result<SyntaxKind> {
		match self.peek() {
			Some(kind) if allowed.contains(&kind) => Ok(kind),
			_ => Err(Rejected),
		}
	}

	fn expect(&mut self, expected: SyntaxKind) -> Result<()> {
		self.expect_peek_any(&[expected])?;
		self.bump()
	}

	fn expect_ident(&mut self) -> Result<()> {
		self.expect_peek_any(&[TOKEN_IDENT])?;
		self.token_node(NODE_IDENT);
		Ok(())
	}

	fn parse_dynamic(&mut self) -> Result<()> {
		let start = self.checkpoint();
		self.bump()?;
		self.parse_expr()?;
		self.expect(TOKEN_INTERPOL_END)?;
		self.finish_node(start, NODE_DYNAMIC)
	}

	fn parse_string(&mut self) -> Result<()> {
		let start = self.checkpoint();
		self.expect(TOKEN_STRING_START)?;
		loop {
			match self.expect_peek_any(&[
				TOKEN_STRING_END,
				TOKEN_STRING_CONTENT,
				TOKEN_INTERPOL_START,
			])? {
				TOKEN_STRING_CONTENT => self.bump()?,
				TOKEN_INTERPOL_START => {
					let inner = self.checkpoint();
					self.bump()?;
					self.parse_expr()?;
					self.expect(TOKEN_INTERPOL_END)?;
					self.finish_node(inner, NODE_INTERPOL)?;
				}
				_ => break,
			}
		}
		self.expect(TOKEN_STRING_END)?;
		self.finish_node(start, NODE_STRING)
	}

	fn parse_attr(&mut self) -> Result<()> {
		match self.peek() {
			Some(TOKEN_INTERPOL_START) => self.parse_dynamic(),
			Some(TOKEN_STRING_START) => self.parse_string(),
			_ => {
				self.expect_peek_any(&[TOKEN_IDENT, TOKEN_OR, TOKEN_CUR_POS])?;
				self.facts.or_ident |= self.peek() == Some(TOKEN_OR);
				self.token_node(NODE_IDENT);
				Ok(())
			}
		}
	}

	fn parse_attrpath(&mut self) -> Result<()> {
		let start = self.checkpoint();
		loop {
			self.parse_attr()?;
			if self.peek() == Some(TOKEN_DOT) {
				self.bump()?;
			} else {
				break;
			}
		}
		self.finish_node(start, NODE_ATTRPATH)
	}

	fn parse_pattern(&mut self, bound: bool) -> Result<()> {
		if self.peek().is_none_or(|t| t == TOKEN_R_BRACE) {
			self.bump()?;
		} else {
			loop {
				match self.expect_peek_any(&[TOKEN_R_BRACE, TOKEN_ELLIPSIS, TOKEN_IDENT])? {
					TOKEN_R_BRACE => {
						self.bump()?;
						break;
					}
					TOKEN_ELLIPSIS => {
						self.bump()?;
						self.expect(TOKEN_R_BRACE)?;
						break;
					}
					_ => {
						let start = self.checkpoint();
						self.expect_ident()?;
						if self.peek() == Some(TOKEN_QUESTION) {
							self.bump()?;
							self.parse_expr()?;
						}
						self.finish_node(start, NODE_PAT_ENTRY)?;
						if self.peek() == Some(TOKEN_COMMA) {
							self.bump()?;
						} else {
							self.expect(TOKEN_R_BRACE)?;
							break;
						}
					}
				}
			}
		}

		if self.peek() == Some(TOKEN_AT) {
			if bound {
				return Err(Rejected);
			}
			let start = self.checkpoint();
			self.bump()?;
			self.expect_ident()?;
			self.finish_node(start, NODE_PAT_BIND)?;
		}
		Ok(())
	}

	fn parse_set(&mut self, until: SyntaxKind) -> Result<()> {
		loop {
			match self.peek() {
				None => break,
				Some(token) if token == until => break,
				Some(TOKEN_INHERIT) => {
					let start = self.checkpoint();
					self.bump()?;
					if self.peek() == Some(TOKEN_L_PAREN) {
						let inner = self.checkpoint();
						self.bump()?;
						self.parse_expr()?;
						self.expect(TOKEN_R_PAREN)?;
						self.finish_node(inner, NODE_INHERIT_FROM)?;
					}
					loop {
						match self.peek() {
							Some(TOKEN_SEMICOLON) => break,
							Some(_) => self.parse_attr()?,
							None => return Err(Rejected),
						}
					}
					self.expect(TOKEN_SEMICOLON)?;
					self.finish_node(start, NODE_INHERIT)?;
				}
				Some(_) => {
					let start = self.checkpoint();
					self.parse_attrpath()?;
					self.expect(TOKEN_ASSIGN)?;
					self.parse_expr()?;
					self.expect(TOKEN_SEMICOLON)?;
					self.finish_node(start, NODE_ATTRPATH_VALUE)?;
				}
			}
		}
		// The final close, like '}'.
		self.bump()
	}

	fn parse_simple(&mut self) -> Result<Checkpoint> {
		let peek = self.peek().ok_or(Rejected)?;
		let checkpoint = self.checkpoint();
		match peek {
			TOKEN_L_PAREN => {
				self.bump()?;
				self.parse_expr()?;
				self.expect(TOKEN_R_PAREN)?;
				self.finish_node(checkpoint, NODE_PAREN)?;
			}
			TOKEN_REC => {
				self.bump()?;
				self.expect(TOKEN_L_BRACE)?;
				self.parse_set(TOKEN_R_BRACE)?;
				self.finish_node(checkpoint, NODE_ATTR_SET)?;
			}
			TOKEN_L_BRACE => {
				let pattern = matches!(
					(self.peek_ahead(1), self.peek_ahead(2)),
					(Some(TOKEN_IDENT), Some(TOKEN_COMMA))
						| (Some(TOKEN_IDENT), Some(TOKEN_QUESTION))
						| (Some(TOKEN_IDENT), Some(TOKEN_R_BRACE))
						| (Some(TOKEN_ELLIPSIS), Some(TOKEN_R_BRACE))
						| (Some(TOKEN_R_BRACE), Some(TOKEN_COLON))
						| (Some(TOKEN_R_BRACE), Some(TOKEN_AT))
				);
				if pattern {
					self.bump()?;
					self.parse_pattern(false)?;
					self.finish_node(checkpoint, NODE_PATTERN)?;
					self.expect(TOKEN_COLON)?;
					self.parse_expr()?;
					self.finish_node(checkpoint, NODE_LAMBDA)?;
				} else {
					self.bump()?;
					self.parse_set(TOKEN_R_BRACE)?;
					self.finish_node(checkpoint, NODE_ATTR_SET)?;
				}
			}
			TOKEN_L_BRACK => {
				self.bump()?;
				while self.peek().is_some_and(|t| t != TOKEN_R_BRACK) {
					self.parse_simple()?;
				}
				self.bump()?;
				self.finish_node(checkpoint, NODE_LIST)?;
			}
			TOKEN_STRING_START => self.parse_string()?,
			TOKEN_PATH_ABS | TOKEN_PATH_REL | TOKEN_PATH_HOME | TOKEN_PATH_SEARCH => {
				let node_kind = match peek {
					TOKEN_PATH_ABS => NODE_PATH_ABS,
					TOKEN_PATH_REL => NODE_PATH_REL,
					TOKEN_PATH_HOME => NODE_PATH_HOME,
					_ => NODE_PATH_SEARCH,
				};
				self.bump()?;

				// rnix decides on interpolation after skipping trivia, but
				// takes each further part only if no trivia precedes it.
				let is_search_path = node_kind == NODE_PATH_SEARCH;
				if !is_search_path && self.peek() == Some(TOKEN_INTERPOL_START) {
					let mut first = true;
					loop {
						let adjacent = first || self.adjacent();
						first = false;
						match self.peek() {
							Some(TOKEN_PATH_ABS | TOKEN_PATH_REL | TOKEN_PATH_HOME) if adjacent => {
								self.bump()?
							}
							Some(TOKEN_INTERPOL_START) if adjacent => {
								let start = self.checkpoint();
								self.bump()?;
								self.parse_expr()?;
								self.expect(TOKEN_INTERPOL_END)?;
								self.finish_node(start, NODE_INTERPOL)?;
							}
							_ => break,
						}
					}
				}
				self.finish_node(checkpoint, node_kind)?;
			}
			TOKEN_FLOAT | TOKEN_INTEGER | TOKEN_URI => {
				self.token_node(NODE_LITERAL);
			}
			TOKEN_IDENT => match self.peek_ahead(1) {
				Some(TOKEN_COLON) => {
					self.expect_ident()?;
					self.finish_node(checkpoint, NODE_IDENT_PARAM)?;
					self.expect(TOKEN_COLON)?;
					self.parse_expr()?;
					self.finish_node(checkpoint, NODE_LAMBDA)?;
				}
				Some(TOKEN_AT) => {
					self.expect_ident()?;
					self.expect(TOKEN_AT)?;
					self.finish_node(checkpoint, NODE_PAT_BIND)?;
					self.expect(TOKEN_L_BRACE)?;
					self.parse_pattern(true)?;
					self.finish_node(checkpoint, NODE_PATTERN)?;
					self.expect(TOKEN_COLON)?;
					self.parse_expr()?;
					self.finish_node(checkpoint, NODE_LAMBDA)?;
				}
				_ if self.text(self.pos) == "__curPos" => {
					self.token_node(NODE_CUR_POS);
				}
				_ => self.expect_ident()?,
			},
			_ => return Err(Rejected),
		}

		if self.peek() == Some(TOKEN_DOT) {
			self.bump()?;
			self.parse_attrpath()?;
			if self.peek() == Some(TOKEN_OR) {
				self.bump()?;
				self.parse_simple()?;
			}
			self.finish_node(checkpoint, NODE_SELECT)?;
		} else if self.peek() == Some(TOKEN_OR) {
			// As in rnix and CppNix, `a or` without a selection applies `a`
			// to the identifier `or`.
			self.facts.or_ident = true;
			self.token_node(NODE_IDENT);
			self.finish_node(checkpoint, NODE_APPLY)?;
		}
		Ok(checkpoint)
	}

	/// Whether no trivia separates the next token from the previous one.
	fn adjacent(&self) -> bool {
		match (
			self.tokens.get(self.pos as usize - 1),
			self.tokens.get(self.pos as usize),
		) {
			(Some(previous), Some(next)) => previous.end == next.start,
			_ => false,
		}
	}

	fn text(&self, idx: u32) -> &str {
		let token = &self.tokens[idx as usize];
		&self.src[token.start as usize..token.end as usize]
	}

	fn parse_fn(&mut self) -> Result<Checkpoint> {
		let checkpoint = self.parse_simple()?;
		while self.peek().is_some_and(SyntaxKind::is_fn_arg) {
			self.parse_simple()?;
			self.finish_node(checkpoint, NODE_APPLY)?;
		}
		Ok(checkpoint)
	}

	/// A negation, or an application, and the `?` after it.
	fn parse_operand(&mut self) -> Result<Checkpoint> {
		let checkpoint = self.parse_negate()?;
		while self.peek() == Some(TOKEN_QUESTION) {
			self.bump()?;
			self.parse_attrpath()?;
			self.finish_node(checkpoint, NODE_HAS_ATTR)?;
		}
		Ok(checkpoint)
	}

	fn parse_negate(&mut self) -> Result<Checkpoint> {
		if self.peek() == Some(TOKEN_SUB) {
			let checkpoint = self.checkpoint();
			self.bump()?;
			self.parse_negate()?;
			self.finish_node(checkpoint, NODE_UNARY_OP)?;
			Ok(checkpoint)
		} else {
			self.parse_fn()
		}
	}

	/// The operators that bind at least as tightly as `min`, and their
	/// operands. rnix has a function for each level, which calls the one for
	/// the next level and then looks for its own operators. Most expressions
	/// have no operator, so this looks the next token up in [`BINARY`] instead.
	fn parse_binary(&mut self, min: u8) -> Result<Checkpoint> {
		// The tightest operator that can still follow. A tighter one is part
		// of the last operand, unless that ended at one that does not
		// associate, as in `a == b == c`: then no level accepts it.
		let mut max = u8::MAX;
		let checkpoint = if min <= INVERT && self.peek() == Some(TOKEN_INVERT) {
			let checkpoint = self.checkpoint();
			self.bump()?;
			self.parse_binary(INVERT)?;
			self.finish_node(checkpoint, NODE_UNARY_OP)?;
			max = INVERT - 1;
			checkpoint
		} else {
			self.parse_operand()?
		};
		while let Some(kind) = self.peek() {
			let (level, associates) = BINARY[kind as usize];
			if level < min || level > max || level == 0 {
				break;
			}
			self.bump()?;
			self.parse_binary(match associates {
				Associates::Right => level,
				Associates::Left | Associates::Not => level + 1,
			})?;
			self.finish_node(checkpoint, NODE_BIN_OP)?;
			max = match associates {
				Associates::Left => level,
				Associates::Right | Associates::Not => level - 1,
			};
		}
		Ok(checkpoint)
	}

	fn parse_expr(&mut self) -> Result<Checkpoint> {
		// rnix's limit, which keeps the parser off the end of the stack.
		if self.depth >= 512 {
			return Err(Rejected);
		}
		self.depth += 1;
		let out = self.parse_expr_inner();
		self.depth -= 1;
		out
	}

	fn parse_expr_inner(&mut self) -> Result<Checkpoint> {
		match self.peek() {
			Some(TOKEN_LET) => {
				let checkpoint = self.checkpoint();
				self.bump()?;
				if self.peek() == Some(TOKEN_L_BRACE) {
					self.bump()?;
					self.parse_set(TOKEN_R_BRACE)?;
					self.finish_node(checkpoint, NODE_LEGACY_LET)?;
				} else {
					self.parse_set(TOKEN_IN)?;
					self.parse_expr()?;
					self.finish_node(checkpoint, NODE_LET_IN)?;
				}
				Ok(checkpoint)
			}
			Some(TOKEN_WITH) => {
				let checkpoint = self.checkpoint();
				self.bump()?;
				self.parse_expr()?;
				self.expect(TOKEN_SEMICOLON)?;
				self.parse_expr()?;
				self.finish_node(checkpoint, NODE_WITH)?;
				Ok(checkpoint)
			}
			Some(TOKEN_IF) => {
				let checkpoint = self.checkpoint();
				self.bump()?;
				self.parse_expr()?;
				self.expect(TOKEN_THEN)?;
				self.parse_expr()?;
				self.expect(TOKEN_ELSE)?;
				self.parse_expr()?;
				self.finish_node(checkpoint, NODE_IF_ELSE)?;
				Ok(checkpoint)
			}
			Some(TOKEN_ASSERT) => {
				let checkpoint = self.checkpoint();
				self.bump()?;
				self.parse_expr()?;
				self.expect(TOKEN_SEMICOLON)?;
				self.parse_expr()?;
				self.finish_node(checkpoint, NODE_ASSERT)?;
				Ok(checkpoint)
			}
			_ => self.parse_binary(0),
		}
	}
}
