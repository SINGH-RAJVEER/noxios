//! Doc comments (RFC 145) as CppNix 2.35.2 attaches them.
//!
//! CppNix's lexer keys a doc comment, `/** ... */`, to the start of the first
//! token after it, skipping whitespace and other comments. A lambda takes the
//! comment keyed to its first token. Failing that, a lambda that is the value
//! of a binding takes the comment keyed to the binding's attribute path, and
//! a lambda that is the body of another lambda takes that lambda's comment,
//! so curried functions share it and the innermost comment wins.
//! `:doc` reads them from the source the evaluator keeps.

use rustc_hash::FxHashMap;

use rnix::{SyntaxKind, SyntaxNode, TextRange, ast};
use rowan::ast::AstNode;

/// Whether `text` is a doc comment: `/**` followed by anything but `/` or
/// `*`, which keeps `/**/` and `/***` ordinary comments.
fn is_doc_comment(text: &str) -> bool {
	let bytes = text.as_bytes();
	bytes.len() >= 5
		&& text.starts_with("/**")
		&& !matches!(bytes[3], b'/' | b'*')
		&& text.ends_with("*/")
}

/// Each doc comment's range, by the offset of the token it documents.
fn comments(root: &SyntaxNode) -> FxHashMap<usize, TextRange> {
	let mut keyed = FxHashMap::default();
	let mut pending = None;
	for token in root
		.descendants_with_tokens()
		.filter_map(|element| element.into_token())
	{
		match token.kind() {
			SyntaxKind::TOKEN_COMMENT if is_doc_comment(token.text()) => {
				pending = Some(token.text_range());
			}
			SyntaxKind::TOKEN_COMMENT | SyntaxKind::TOKEN_WHITESPACE => {}
			_ => {
				if let Some(range) = pending.take() {
					keyed.insert(usize::from(token.text_range().start()), range);
				}
			}
		}
	}
	keyed
}

/// The parent of `node` and the child of that parent `node` stands for,
/// looking through parentheses as CppNix's grammar does.
fn parent(node: &SyntaxNode) -> Option<(SyntaxNode, SyntaxNode)> {
	let mut child = node.clone();
	let mut parent = node.parent()?;
	while parent.kind() == SyntaxKind::NODE_PAREN {
		child = parent;
		parent = child.parent()?;
	}
	Some((parent, child))
}

/// `ExprLambda::setDocComment` as the parser calls it for `lambda`.
fn lambda_comment(lambda: &SyntaxNode, keyed: &FxHashMap<usize, TextRange>) -> Option<TextRange> {
	if let Some(range) = keyed.get(&usize::from(lambda.text_range().start())) {
		return Some(*range);
	}
	let (parent, child) = parent(lambda)?;
	if let Some(outer) = ast::Lambda::cast(parent.clone()) {
		return (outer.body()?.syntax() == &child)
			.then(|| lambda_comment(&parent, keyed))
			.flatten();
	}
	let binding = ast::AttrpathValue::cast(parent)?;
	if binding.value()?.syntax() != &child {
		return None;
	}
	keyed
		.get(&usize::from(
			binding.attrpath()?.syntax().text_range().start(),
		))
		.copied()
}

/// The syntax of `text` and the offset of `text` in it. A REPL binding line
/// is not an expression on its own; it is read as the set CppNix's
/// `parseReplBindings` reads.
fn parse(text: &str) -> (SyntaxNode, usize) {
	let parsed = rnix::Root::parse(text);
	if parsed.errors().is_empty() {
		return (parsed.syntax(), 0);
	}
	for wrapped in [format!("{{{text}\n}}"), format!("{{{text}\n;}}")] {
		let bindings = rnix::Root::parse(&wrapped);
		if bindings.errors().is_empty() {
			return (bindings.syntax(), 1);
		}
	}
	(parsed.syntax(), 0)
}

/// The doc comment of the lambda that starts at `offset` in `text`, or of
/// the attribute whose path starts there.
pub(crate) fn find(text: &str, offset: usize, lambda: bool) -> Option<String> {
	let (root, shift) = parse(text);
	let offset = offset + shift;
	let keyed = comments(&root);
	let range = if lambda {
		let token = root
			.token_at_offset(rnix::TextSize::try_from(offset).ok()?)
			.right_biased()?;
		let node = token
			.parent_ancestors()
			.filter(|node| node.kind() == SyntaxKind::NODE_LAMBDA)
			.find(|node| usize::from(node.text_range().start()) == offset)?;
		lambda_comment(&node, &keyed)?
	} else {
		*keyed.get(&offset)?
	};
	let comment = root.text().slice(range).to_string();
	Some(inner_text(&comment))
}

/// `DocComment::getInnerText`.
fn inner_text(comment: &str) -> String {
	let inner = &comment[3..comment.len() - 2];
	if inner.is_empty() {
		return String::new();
	}
	// The removed `/**` becomes indentation.
	strip_indentation(&format!("   {inner}"))
}

/// CppNix's `stripIndentation`: the smallest indentation of a line with
/// text is removed from every line, and each line ends with a newline. A
/// line of only spaces raises the smallest indentation to its own width.
pub fn strip_indentation(s: &str) -> String {
	let mut min_indent = 10000;
	let mut indent = 0;
	let mut start_of_line = true;
	for c in s.bytes() {
		if start_of_line && c == b' ' {
			indent += 1;
		} else if c == b'\n' {
			if start_of_line {
				min_indent = min_indent.max(indent);
			}
			indent = 0;
			start_of_line = true;
		} else if start_of_line {
			min_indent = min_indent.min(indent);
			start_of_line = false;
		}
	}
	let mut out = String::new();
	let mut pos = 0;
	while pos < s.len() {
		let eol = s[pos..].find('\n').map_or(s.len(), |n| pos + n);
		if eol - pos > min_indent {
			out.push_str(&s[pos + min_indent..eol]);
		}
		out.push('\n');
		pos = eol + 1;
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	fn doc(text: &str, needle: &str, lambda: bool) -> Option<String> {
		find(text, text.find(needle).unwrap(), lambda)
	}

	#[test]
	fn comments_attach_as_cppnix_attaches_them() {
		let source = "{\n  /** outer */\n  f =\n    /** own */\n    x: y: x;\n  /** binding */\n  g = (a: b: a);\n  h = p: /** inner */ q: p;\n  /**/ k = z: z;\n}";
		assert_eq!(doc(source, "x:", true).as_deref(), Some("own \n"));
		assert_eq!(doc(source, "y:", true).as_deref(), Some("own \n"));
		assert_eq!(doc(source, "a:", true).as_deref(), Some("binding \n"));
		assert_eq!(doc(source, "b:", true).as_deref(), Some("binding \n"));
		assert_eq!(doc(source, "p:", true), None);
		assert_eq!(doc(source, "q:", true).as_deref(), Some("inner \n"));
		assert_eq!(doc(source, "z:", true), None);
		assert_eq!(doc(source, "g =", false).as_deref(), Some("binding \n"));
		assert_eq!(doc(source, "f =", false).as_deref(), Some("outer \n"));
	}

	#[test]
	fn inner_text_strips_indentation_like_cppnix() {
		assert_eq!(
			inner_text("/**\n      This also works.\n    */"),
			"\nThis also works.\n\n"
		);
		assert_eq!(inner_text("/**\n  A doc\n*/"), " \nA doc\n");
	}

	#[test]
	fn repl_bindings_are_read_as_a_set() {
		let line = "/** doc */ f = x: x";
		assert_eq!(
			find(line, line.find("x:").unwrap(), true).as_deref(),
			Some("doc \n")
		);
	}
}
