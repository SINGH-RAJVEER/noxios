//! Utilities for dealing with span tracking in the compiler and in
//! error reporting.

use codemap::{File, Span};

use crate::syntax::ast;

/// Trait implemented by all types from which we can retrieve a span.
pub trait ToSpan {
	fn span_for(&self, file: &File) -> Span;
}

impl ToSpan for Span {
	fn span_for(&self, _: &File) -> Span {
		*self
	}
}

impl ToSpan for rnix::TextRange {
	fn span_for(&self, file: &File) -> Span {
		file.span
			.subspan(u32::from(self.start()) as u64, u32::from(self.end()) as u64)
	}
}

impl ToSpan for ast::SyntaxToken<'_> {
	fn span_for(&self, file: &File) -> Span {
		self.text_range().span_for(file)
	}
}

impl<'a, T: ast::AstNode<'a>> ToSpan for T {
	fn span_for(&self, file: &File) -> Span {
		self.text_range().span_for(file)
	}
}

/// A placeholder [`ToSpan`] implementation covering the entire source file.
#[derive(Debug, Clone, Copy)]
pub struct EntireFile;

impl ToSpan for EntireFile {
	fn span_for(&self, file: &File) -> Span {
		file.span
	}
}

/// A placeholder [`ToSpan`] implementation which falls back to the entire file if its wrapped value
/// is [`None`]
#[derive(Debug, Clone, Copy)]
pub struct OrEntireFile<T>(pub Option<T>);

impl<T> ToSpan for OrEntireFile<T>
where
	T: ToSpan,
{
	fn span_for(&self, file: &File) -> Span {
		match &self.0 {
			Some(t) => t.span_for(file),
			None => EntireFile.span_for(file),
		}
	}
}
