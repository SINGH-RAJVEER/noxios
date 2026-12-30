//! rnix's recursive descent parser, step for step, over the non-trivia
//! tokens. Each function mirrors the rnix function of the same name; where
//! rnix records an error, this parser gives up and returns `Err`.
//!
//! rnix attaches trivia outside every node: it moves buffered trivia into the
//! tree before it starts a node, and leaves it buffered when it finishes one.
//! A node therefore spans from its first to its last token, which is all
//! this tree records.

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

struct Open {
	kind: SyntaxKind,
	mark: u32,
	first: u32,
}

struct Parser<'s> {
	src: &'s str,
	tokens: Vec<Token>,
	pos: u32,
	nodes: Vec<Node>,
	children: Vec<NodeId>,
	/// Completed nodes whose parent is still open.
	done: Vec<NodeId>,
	open: Vec<Open>,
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
		tokens,
		pos: 0,
		done: Vec::new(),
		open: Vec::new(),
		depth: 0,
		facts: Facts {
			carriage_return: src.contains('\r'),
			nul: src.contains('\0'),
			..Default::default()
		},
	};
	parser.parse_expr().ok()?;
	if parser.peek().is_some() {
		return None;
	}
	let root = parser.done.pop()?;
	if !parser.done.is_empty() || !parser.open.is_empty() {
		return None;
	}
	let mut parents: Vec<NodeId> = (0..parser.nodes.len() as NodeId).collect();
	for (id, node) in parser.nodes.iter().enumerate() {
		let (start, len) = node.children;
		for &child in &parser.children[start as usize..(start + len) as usize] {
			parents[child as usize] = id as NodeId;
		}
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
		parents,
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

	fn start_node(&mut self, kind: SyntaxKind) {
		self.open.push(Open {
			kind,
			mark: self.done.len() as u32,
			first: self.pos,
		});
	}

	fn start_node_at(&mut self, checkpoint: Checkpoint, kind: SyntaxKind) {
		self.open.push(Open {
			kind,
			mark: checkpoint.mark,
			first: checkpoint.token,
		});
	}

	fn finish_node(&mut self) -> Result<()> {
		let open = self.open.pop().expect("a node to finish");
		// A node without tokens only arises from an error.
		if self.pos <= open.first {
			return Err(Rejected);
		}
		let start = self.children.len() as u32;
		self.children.extend(self.done.drain(open.mark as usize..));
		let id = self.nodes.len() as NodeId;
		self.nodes.push(Node {
			kind: open.kind,
			first: open.first,
			last: self.pos - 1,
			children: (start, self.children.len() as u32 - start),
		});
		self.done.push(id);
		match open.kind {
			NODE_IDENT => {
				self.facts.or_ident |= self.tokens[open.first as usize].kind == TOKEN_OR;
			}
			NODE_ATTR_SET | NODE_LET_IN => self.facts.binding_nodes.push(id),
			_ => {}
		}
		Ok(())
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
		self.start_node(NODE_IDENT);
		self.bump()?;
		self.finish_node()
	}

	fn parse_dynamic(&mut self) -> Result<()> {
		self.start_node(NODE_DYNAMIC);
		self.bump()?;
		self.parse_expr()?;
		self.expect(TOKEN_INTERPOL_END)?;
		self.finish_node()
	}

	fn parse_string(&mut self) -> Result<()> {
		self.start_node(NODE_STRING);
		self.expect(TOKEN_STRING_START)?;
		loop {
			match self.expect_peek_any(&[
				TOKEN_STRING_END,
				TOKEN_STRING_CONTENT,
				TOKEN_INTERPOL_START,
			])? {
				TOKEN_STRING_CONTENT => self.bump()?,
				TOKEN_INTERPOL_START => {
					self.start_node(NODE_INTERPOL);
					self.bump()?;
					self.parse_expr()?;
					self.expect(TOKEN_INTERPOL_END)?;
					self.finish_node()?;
				}
				_ => break,
			}
		}
		self.expect(TOKEN_STRING_END)?;
		self.finish_node()
	}

	fn parse_attr(&mut self) -> Result<()> {
		match self.peek() {
			Some(TOKEN_INTERPOL_START) => self.parse_dynamic(),
			Some(TOKEN_STRING_START) => self.parse_string(),
			_ => {
				self.expect_peek_any(&[TOKEN_IDENT, TOKEN_OR, TOKEN_CUR_POS])?;
				self.start_node(NODE_IDENT);
				self.bump()?;
				self.finish_node()
			}
		}
	}

	fn parse_attrpath(&mut self) -> Result<()> {
		self.start_node(NODE_ATTRPATH);
		loop {
			self.parse_attr()?;
			if self.peek() == Some(TOKEN_DOT) {
				self.bump()?;
			} else {
				break;
			}
		}
		self.finish_node()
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
						self.start_node(NODE_PAT_ENTRY);
						self.expect_ident()?;
						if self.peek() == Some(TOKEN_QUESTION) {
							self.bump()?;
							self.parse_expr()?;
						}
						self.finish_node()?;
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
			self.start_node(NODE_PAT_BIND);
			self.bump()?;
			self.expect_ident()?;
			self.finish_node()?;
		}
		Ok(())
	}

	fn parse_set(&mut self, until: SyntaxKind) -> Result<()> {
		loop {
			match self.peek() {
				None => break,
				Some(token) if token == until => break,
				Some(TOKEN_INHERIT) => {
					self.start_node(NODE_INHERIT);
					self.bump()?;
					if self.peek() == Some(TOKEN_L_PAREN) {
						self.start_node(NODE_INHERIT_FROM);
						self.bump()?;
						self.parse_expr()?;
						self.expect(TOKEN_R_PAREN)?;
						self.finish_node()?;
					}
					loop {
						match self.peek() {
							Some(TOKEN_SEMICOLON) => break,
							Some(_) => self.parse_attr()?,
							None => return Err(Rejected),
						}
					}
					self.expect(TOKEN_SEMICOLON)?;
					self.finish_node()?;
				}
				Some(_) => {
					self.start_node(NODE_ATTRPATH_VALUE);
					self.parse_attrpath()?;
					self.expect(TOKEN_ASSIGN)?;
					self.parse_expr()?;
					self.expect(TOKEN_SEMICOLON)?;
					self.finish_node()?;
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
				self.start_node(NODE_PAREN);
				self.bump()?;
				self.parse_expr()?;
				self.expect(TOKEN_R_PAREN)?;
				self.finish_node()?;
			}
			TOKEN_REC => {
				self.start_node(NODE_ATTR_SET);
				self.bump()?;
				self.expect(TOKEN_L_BRACE)?;
				self.parse_set(TOKEN_R_BRACE)?;
				self.finish_node()?;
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
					self.start_node(NODE_LAMBDA);
					self.start_node(NODE_PATTERN);
					self.bump()?;
					self.parse_pattern(false)?;
					self.finish_node()?;
					self.expect(TOKEN_COLON)?;
					self.parse_expr()?;
					self.finish_node()?;
				} else {
					self.start_node(NODE_ATTR_SET);
					self.bump()?;
					self.parse_set(TOKEN_R_BRACE)?;
					self.finish_node()?;
				}
			}
			TOKEN_L_BRACK => {
				self.start_node(NODE_LIST);
				self.bump()?;
				while self.peek().is_some_and(|t| t != TOKEN_R_BRACK) {
					self.parse_simple()?;
				}
				self.bump()?;
				self.finish_node()?;
			}
			TOKEN_STRING_START => self.parse_string()?,
			TOKEN_PATH_ABS | TOKEN_PATH_REL | TOKEN_PATH_HOME | TOKEN_PATH_SEARCH => {
				let node_kind = match peek {
					TOKEN_PATH_ABS => NODE_PATH_ABS,
					TOKEN_PATH_REL => NODE_PATH_REL,
					TOKEN_PATH_HOME => NODE_PATH_HOME,
					_ => NODE_PATH_SEARCH,
				};
				self.start_node(node_kind);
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
								self.start_node(NODE_INTERPOL);
								self.bump()?;
								self.parse_expr()?;
								self.expect(TOKEN_INTERPOL_END)?;
								self.finish_node()?;
							}
							_ => break,
						}
					}
				}
				self.finish_node()?;
			}
			TOKEN_FLOAT | TOKEN_INTEGER | TOKEN_URI => {
				self.start_node(NODE_LITERAL);
				self.bump()?;
				self.finish_node()?;
			}
			TOKEN_IDENT => match self.peek_ahead(1) {
				Some(TOKEN_COLON) => {
					self.expect_ident()?;
					self.start_node_at(checkpoint, NODE_LAMBDA);
					self.start_node_at(checkpoint, NODE_IDENT_PARAM);
					self.finish_node()?;
					self.expect(TOKEN_COLON)?;
					self.parse_expr()?;
					self.finish_node()?;
				}
				Some(TOKEN_AT) => {
					self.expect_ident()?;
					self.start_node_at(checkpoint, NODE_LAMBDA);
					self.start_node_at(checkpoint, NODE_PATTERN);
					self.start_node_at(checkpoint, NODE_PAT_BIND);
					self.expect(TOKEN_AT)?;
					self.finish_node()?;
					self.expect(TOKEN_L_BRACE)?;
					self.parse_pattern(true)?;
					self.finish_node()?;
					self.expect(TOKEN_COLON)?;
					self.parse_expr()?;
					self.finish_node()?;
				}
				_ if self.text(self.pos) == "__curPos" => {
					self.start_node(NODE_CUR_POS);
					self.bump()?;
					self.finish_node()?;
				}
				_ => self.expect_ident()?,
			},
			_ => return Err(Rejected),
		}

		if self.peek() == Some(TOKEN_DOT) {
			self.start_node_at(checkpoint, NODE_SELECT);
			self.bump()?;
			self.parse_attrpath()?;
			if self.peek() == Some(TOKEN_OR) {
				self.bump()?;
				self.parse_simple()?;
			}
			self.finish_node()?;
		} else if self.peek() == Some(TOKEN_OR) {
			// As in rnix and CppNix, `a or` without a selection applies `a`
			// to the identifier `or`.
			self.start_node_at(checkpoint, NODE_APPLY);
			self.start_node(NODE_IDENT);
			self.bump()?;
			self.finish_node()?;
			self.finish_node()?;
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
			self.start_node_at(checkpoint, NODE_APPLY);
			self.parse_simple()?;
			self.finish_node()?;
		}
		Ok(checkpoint)
	}

	fn parse_negate(&mut self) -> Result<Checkpoint> {
		if self.peek() == Some(TOKEN_SUB) {
			let checkpoint = self.checkpoint();
			self.start_node(NODE_UNARY_OP);
			self.bump()?;
			self.parse_negate()?;
			self.finish_node()?;
			Ok(checkpoint)
		} else {
			self.parse_fn()
		}
	}

	fn parse_non_assoc(
		&mut self,
		next: fn(&mut Self) -> Result<Checkpoint>,
		ops: &[SyntaxKind],
	) -> Result<Checkpoint> {
		let checkpoint = next(self)?;
		if self.peek().is_some_and(|t| ops.contains(&t)) {
			self.start_node_at(checkpoint, NODE_BIN_OP);
			self.bump()?;
			next(self)?;
			self.finish_node()?;
		}
		Ok(checkpoint)
	}

	fn parse_left_assoc(
		&mut self,
		next: fn(&mut Self) -> Result<Checkpoint>,
		ops: &[SyntaxKind],
	) -> Result<Checkpoint> {
		let checkpoint = next(self)?;
		while self.peek().is_some_and(|t| ops.contains(&t)) {
			self.start_node_at(checkpoint, NODE_BIN_OP);
			self.bump()?;
			next(self)?;
			self.finish_node()?;
		}
		Ok(checkpoint)
	}

	fn parse_right_assoc(
		&mut self,
		next: fn(&mut Self) -> Result<Checkpoint>,
		ops: &[SyntaxKind],
	) -> Result<Checkpoint> {
		let checkpoint = next(self)?;
		if self.peek().is_some_and(|t| ops.contains(&t)) {
			self.start_node_at(checkpoint, NODE_BIN_OP);
			self.bump()?;
			self.parse_right_assoc(next, ops)?;
			self.finish_node()?;
		}
		Ok(checkpoint)
	}

	fn parse_hasattr(&mut self) -> Result<Checkpoint> {
		let checkpoint = self.parse_negate()?;
		while self.peek() == Some(TOKEN_QUESTION) {
			self.start_node_at(checkpoint, NODE_HAS_ATTR);
			self.bump()?;
			self.parse_attrpath()?;
			self.finish_node()?;
		}
		Ok(checkpoint)
	}

	fn parse_concat(&mut self) -> Result<Checkpoint> {
		self.parse_right_assoc(Self::parse_hasattr, &[TOKEN_CONCAT])
	}

	fn parse_mul(&mut self) -> Result<Checkpoint> {
		self.parse_left_assoc(Self::parse_concat, &[TOKEN_MUL, TOKEN_DIV])
	}

	fn parse_add(&mut self) -> Result<Checkpoint> {
		self.parse_left_assoc(Self::parse_mul, &[TOKEN_ADD, TOKEN_SUB])
	}

	fn parse_invert(&mut self) -> Result<Checkpoint> {
		if self.peek() == Some(TOKEN_INVERT) {
			let checkpoint = self.checkpoint();
			self.start_node(NODE_UNARY_OP);
			self.bump()?;
			self.parse_invert()?;
			self.finish_node()?;
			Ok(checkpoint)
		} else {
			self.parse_add()
		}
	}

	fn parse_merge(&mut self) -> Result<Checkpoint> {
		self.parse_right_assoc(Self::parse_invert, &[TOKEN_UPDATE])
	}

	fn parse_compare(&mut self) -> Result<Checkpoint> {
		self.parse_non_assoc(
			Self::parse_merge,
			&[TOKEN_LESS, TOKEN_LESS_OR_EQ, TOKEN_MORE, TOKEN_MORE_OR_EQ],
		)
	}

	fn parse_equal(&mut self) -> Result<Checkpoint> {
		self.parse_non_assoc(Self::parse_compare, &[TOKEN_EQUAL, TOKEN_NOT_EQUAL])
	}

	fn parse_and(&mut self) -> Result<Checkpoint> {
		self.parse_left_assoc(Self::parse_equal, &[TOKEN_AND_AND])
	}

	fn parse_or(&mut self) -> Result<Checkpoint> {
		self.parse_left_assoc(Self::parse_and, &[TOKEN_OR_OR])
	}

	fn parse_implication(&mut self) -> Result<Checkpoint> {
		self.parse_right_assoc(Self::parse_or, &[TOKEN_IMPLICATION])
	}

	fn parse_pipe_right(&mut self) -> Result<Checkpoint> {
		self.parse_left_assoc(Self::parse_implication, &[TOKEN_PIPE_RIGHT])
	}

	fn parse_pipe_left(&mut self) -> Result<Checkpoint> {
		self.parse_right_assoc(Self::parse_pipe_right, &[TOKEN_PIPE_LEFT])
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
					self.start_node_at(checkpoint, NODE_LEGACY_LET);
					self.bump()?;
					self.parse_set(TOKEN_R_BRACE)?;
				} else {
					self.start_node_at(checkpoint, NODE_LET_IN);
					self.parse_set(TOKEN_IN)?;
					self.parse_expr()?;
				}
				self.finish_node()?;
				Ok(checkpoint)
			}
			Some(TOKEN_WITH) => {
				let checkpoint = self.checkpoint();
				self.start_node(NODE_WITH);
				self.bump()?;
				self.parse_expr()?;
				self.expect(TOKEN_SEMICOLON)?;
				self.parse_expr()?;
				self.finish_node()?;
				Ok(checkpoint)
			}
			Some(TOKEN_IF) => {
				let checkpoint = self.checkpoint();
				self.start_node(NODE_IF_ELSE);
				self.bump()?;
				self.parse_expr()?;
				self.expect(TOKEN_THEN)?;
				self.parse_expr()?;
				self.expect(TOKEN_ELSE)?;
				self.parse_expr()?;
				self.finish_node()?;
				Ok(checkpoint)
			}
			Some(TOKEN_ASSERT) => {
				let checkpoint = self.checkpoint();
				self.start_node(NODE_ASSERT);
				self.bump()?;
				self.parse_expr()?;
				self.expect(TOKEN_SEMICOLON)?;
				self.parse_expr()?;
				self.finish_node()?;
				Ok(checkpoint)
			}
			_ => self.parse_pipe_left(),
		}
	}
}
