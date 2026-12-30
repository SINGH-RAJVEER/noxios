use crate::opcode::{CodeIdx, ConstantIdx, Op, OpArg, Position};
use crate::upvalues::CaptureHeader;
use crate::value::{Leaf, Value};
use crate::{CoercionKind, SourceCode};
use std::io::Write;

/// Maximum size of a u64 encoded in the vu128 varint encoding.
const U64_VARINT_SIZE: usize = 9;

/// Largest contents, in bytes, that [`take_exact`] copies out of a buffer.
const MAX_COPIED_BYTES: usize = 16 * 1024;

/// Move the contents of `buffer` into an allocation of their size, leaving
/// `buffer` empty with its capacity. Long contents take the buffer with them
/// instead of being copied.
fn take_exact<T>(buffer: &mut Vec<T>) -> Vec<T> {
	if std::mem::size_of_val(buffer.as_slice()) > MAX_COPIED_BYTES {
		let mut taken = std::mem::take(buffer);
		taken.shrink_to_fit();
		return taken;
	}

	let mut exact = Vec::with_capacity(buffer.len());
	exact.append(buffer);
	exact
}

/// Represents a source location from which one or more operations
/// were compiled.
///
/// The span itself is an index into a [codemap::CodeMap], and the
/// structure tracks the number of operations that were yielded from
/// the same span.
///
/// At error reporting time, it becomes possible to either just fetch
/// the textual representation of that span from the codemap, or to
/// even re-parse the AST using rnix to create more semantically
/// interesting errors.
#[derive(Clone, Debug, PartialEq)]
struct SourceSpan {
	/// Span into the [codemap::CodeMap].
	span: codemap::Span,

	/// Index of the first operation covered by this span.
	start: u32,
}

/// A chunk is a representation of a sequence of bytecode
/// instructions, associated constants and additional metadata as
/// emitted by the compiler.
#[derive(Debug, Default)]
pub struct Chunk {
	pub(crate) code: Vec<u8>,
	pub constants: Vec<Value>,

	/// Spans for AttrSet's keys. Needed for `unsafeGetAttrPos` builtin.
	///
	/// This code assumes that each Chunk can contain at most one AttrSet.
	///
	/// This assumption is based on how AttrSets compiled now. Each
	/// AttrSet emits its own thunk and each thunk creates its own Chunk.
	/// Most chunks construct no attribute set, so the spans are boxed to keep
	/// the empty case to one word.
	#[allow(
		clippy::box_collection,
		reason = "a boxed vector keeps the field one word"
	)]
	attrsets_pos_spans: Option<Box<Vec<codemap::Span>>>,

	/// The positions of the attributes of the first set constructed from that
	/// AttrSet, for later sets with the same attributes to share.
	pub(crate) attrset_positions: std::cell::OnceCell<crate::value::AttrPositions>,

	spans: Vec<SourceSpan>,

	/// Whether this chunk constructs an attribute set, whose positions are then
	/// the ones above.
	pub(crate) constructs_attrset: bool,

	/// Index of the last operation (i.e. not data) written to the code vector.
	/// Some operations (e.g. jump patching) need to know this.
	last_op: u32,
}

impl Chunk {
	/// An empty chunk with exact room for this many bytes of code, constants
	/// and spans. Operations in a row with the same span share one.
	pub(crate) fn with_capacity(code: usize, constants: usize, spans: usize) -> Self {
		Self {
			code: Vec::with_capacity(code),
			constants: Vec::with_capacity(constants),
			spans: Vec::with_capacity(spans),
			..Self::default()
		}
	}

	pub fn push_op(&mut self, op: Op, span: codemap::Span) -> usize {
		let last_op = self.code.len();
		self.last_op = u32::try_from(last_op).expect("chunk code exceeds 4 GiB");
		self.code.push(op as u8);
		self.push_span(span, self.last_op);
		last_op
	}

	pub fn push_uvarint(&mut self, data: u64) {
		let mut encoded = [0u8; U64_VARINT_SIZE];
		let bytes_written = vu128::encode_u64(&mut encoded, data);
		self.code.extend_from_slice(&encoded[..bytes_written]);
	}

	pub fn read_uvarint(&self, idx: usize) -> (u64, usize) {
		debug_assert!(
			idx < self.code.len(),
			"invalid bytecode (missing varint operand)",
		);

		if self.code.len() - idx >= U64_VARINT_SIZE {
			vu128::decode_u64(
				&self.code[idx..idx + U64_VARINT_SIZE]
					.try_into()
					.expect("size statically checked"),
			)
		} else {
			let mut tmp = [0u8; U64_VARINT_SIZE];
			tmp[..self.code.len() - idx].copy_from_slice(&self.code[idx..]);
			vu128::decode_u64(&tmp)
		}
	}

	/// Write the capture operands of a thunk or closure: a [`CaptureHeader`],
	/// then the list it describes.
	pub(crate) fn push_captures(&mut self, positions: &[Position], captures_with: bool) {
		let header = CaptureHeader::new(positions, captures_with);
		self.push_uvarint(header.into_raw());
		for position in positions {
			self.code
				.extend_from_slice(&position.0.to_le_bytes()[..header.width()]);
		}
	}

	/// Recognise the bodies described at [`Leaf`] in a finished chunk.
	pub(crate) fn leaf(&self) -> Leaf {
		let op = |idx: usize| self.code.get(idx).map_or(Op::Invalid, |op| (*op).into());
		match op(0) {
			Op::Constant => {
				let mut next = 1 + self.read_uvarint(1).1;
				if op(next) == Op::Force {
					next += 1;
				}
				if op(next) == Op::Return {
					return Leaf::Selection;
				}
			}
			Op::GetUpvalue => {
				let next = 1 + self.read_uvarint(1).1;
				if op(next) == Op::Force
					&& op(next + 1) == Op::Constant
					&& matches!(
						op(next + 2 + self.read_uvarint(next + 2).1),
						Op::AttrsSelect | Op::AttrsTrySelect | Op::HasAttr
					) {
					return Leaf::Selection;
				}
			}
			Op::Closure => {
				let (header, list) = self.read_capture_header(1 + self.read_uvarint(1).1);
				let next = list + header.size();
				match op(next) {
					Op::Return => return Leaf::Closure,
					Op::Force
						if op(next + 1) == Op::CloseScope
							&& self.read_uvarint(next + 2) == (1, 1)
							&& op(next + 3) == Op::Return =>
					{
						return Leaf::Curried;
					}
					_ => {}
				}
			}
			_ => {}
		}
		Leaf::None
	}

	/// The header of the capture operands at `idx`, and where its list starts.
	pub(crate) fn read_capture_header(&self, idx: usize) -> (CaptureHeader, usize) {
		let (raw, size) = self.read_uvarint(idx);
		(CaptureHeader::from_raw(raw), idx + size)
	}

	pub fn push_u32(&mut self, data: u32) {
		self.code.extend_from_slice(&data.to_le_bytes())
	}

	/// Patches the argument to the jump operand of the jump at the given index
	/// to point to the *next* instruction that will be emitted.
	pub fn patch_jump(&mut self, idx: usize) {
		let offset = self.code.len() - idx - /* arg idx = */ 1 - /* jump arg size = */ 4;
		let offset = u32::try_from(offset).expect("a jump exceeds 4 GiB");
		self.code[idx + 1..idx + 5].copy_from_slice(&offset.to_le_bytes())
	}

	pub fn read_u32(&self, idx: usize) -> u32 {
		if idx + 4 > self.code.len() {
			panic!("noxi bug: invalid bytecode (expected u32 operand not found)")
		}

		let byte_array: &[u8; 4] = &self.code[idx..idx + 4]
			.try_into()
			.expect("fixed-size slice can not fail to convert to array");

		u32::from_le_bytes(*byte_array)
	}

	/// Get the first span of a chunk, no questions asked.
	pub fn first_span(&self) -> codemap::Span {
		self.spans[0].span
	}

	/// Return the last op in the chunk together with its index, if any.
	pub fn last_op(&self) -> Option<(Op, usize)> {
		if self.code.is_empty() {
			return None;
		}

		let last_op = self.last_op as usize;
		Some((self.code[last_op].into(), last_op))
	}

	/// Move the finished chunk out, leaving this one empty with its buffers
	/// for the next chunk to be built in.
	///
	/// A finished chunk stays alive as long as its lambda, so it must not keep
	/// spare capacity. Shrinking its vectors does not ensure that: mimalloc
	/// leaves a reallocation in place while it fills at least half its block.
	pub(crate) fn take_finished(&mut self) -> Chunk {
		let mut attrsets_pos_spans = self.attrsets_pos_spans.take();
		if let Some(spans) = &mut attrsets_pos_spans
			&& spans.len() < spans.capacity()
		{
			**spans = take_exact(spans);
		}

		Chunk {
			code: take_exact(&mut self.code),
			constants: take_exact(&mut self.constants),
			attrsets_pos_spans,
			attrset_positions: std::mem::take(&mut self.attrset_positions),
			spans: take_exact(&mut self.spans),
			constructs_attrset: std::mem::take(&mut self.constructs_attrset),
			last_op: std::mem::take(&mut self.last_op),
		}
	}

	/// Release the spare capacity of a finished chunk, which stays alive as
	/// long as its lambda.
	pub fn shrink_to_fit(&mut self) {
		self.code.shrink_to_fit();
		self.constants.shrink_to_fit();
		if let Some(spans) = &mut self.attrsets_pos_spans {
			spans.shrink_to_fit();
		}
		self.spans.shrink_to_fit();
	}

	/// Spans of the keys of this chunk's attribute set literal, if any.
	pub fn attrsets_pos_spans(&self) -> &[codemap::Span] {
		self.attrsets_pos_spans
			.as_deref()
			.map_or(&[], Vec::as_slice)
	}

	pub fn push_attrsets_pos_span(&mut self, span: codemap::Span) {
		self.attrsets_pos_spans.get_or_insert_default().push(span);
	}

	/// The bytes of this chunk's allocations: its code, constants, spans and
	/// the spans of its attributes.
	#[cfg(feature = "eval-diagnostics")]
	pub(crate) fn storage(&self) -> [(&'static str, usize); 4] {
		let attributes = self.attrsets_pos_spans.as_ref().map_or(0, |spans| {
			std::mem::size_of_val(&**spans)
				+ spans.capacity() * std::mem::size_of::<codemap::Span>()
		});
		[
			("code_bytes", self.code.capacity()),
			(
				"code_constants",
				self.constants.capacity() * std::mem::size_of::<Value>(),
			),
			(
				"code_spans",
				self.spans.capacity() * std::mem::size_of::<SourceSpan>(),
			),
			("code_attribute_spans", attributes),
		]
	}

	pub fn push_constant(&mut self, data: Value) -> ConstantIdx {
		let idx = self.constants.len();
		self.constants.push(data);
		ConstantIdx(idx)
	}

	/// Return a reference to the constant at the given [`ConstantIdx`]
	pub fn get_constant(&self, constant: ConstantIdx) -> Option<&Value> {
		self.constants.get(constant.0)
	}

	fn push_span(&mut self, span: codemap::Span, start: u32) {
		match self.spans.last_mut() {
			// We do not need to insert the same span again, as this
			// instruction was compiled from the same span as the last
			// one.
			Some(last) if last.span == span => {}

			// In all other cases, this is a new source span.
			_ => self.spans.push(SourceSpan { span, start }),
		}
	}

	/// Retrieve the [codemap::Span] from which the instruction at
	/// `offset` was compiled.
	pub fn get_span(&self, offset: CodeIdx) -> codemap::Span {
		let position = self
			.spans
			.binary_search_by(|span| (span.start as usize).cmp(&offset.0));

		let span = match position {
			Ok(index) => &self.spans[index],
			Err(index) => {
				if index == 0 {
					&self.spans[0]
				} else {
					&self.spans[index - 1]
				}
			}
		};

		span.span
	}

	/// Write the disassembler representation of the operation at
	/// `idx` to the specified writer, and return how many bytes in the code to
	/// skip for the next op.
	///
	/// # Format
	///
	/// The format of the disassembly is shown in the diagram below.
	///
	/// ```text
	/// 0x0  1  OpClosure(BP @ 0, 1 upvalues)
	/// ^    ^  ^        ^
	/// |    |  |        |
	/// |    |  |        \ One of the following, depending on the operation:
	/// |    |  |          * Nothing
	/// |    |  |          * Single argument
	/// |    |  |          * Blueprint's index, whether `with`
	/// |    |  |            was captured and number of upvalues
	/// |    |  |
	/// |    |  \ Operation identifier
	/// |    \ Line number in source code, or continuation character (`|`)
	/// \ Index of the instruction in the code chunk
	/// ```
	pub fn disassemble_op<W: Write>(
		&self,
		writer: &mut W,
		source: &SourceCode,
		width: usize,
		idx: CodeIdx,
	) -> Result<usize, std::io::Error> {
		write!(writer, "{:#width$x}\t ", idx.0, width = width)?;

		// Print continuation character if the previous operation was at
		// the same line, otherwise print the line.
		let line = source.get_line(self.get_span(idx));
		if idx.0 > 0 && source.get_line(self.get_span(idx - 1)) == line {
			write!(writer, "   |\t")?;
		} else {
			write!(writer, "{line:4}\t")?;
		}

		let _fmt_constant = |idx: ConstantIdx| match &self.constants[idx.0] {
			Value::Thunk(t) => t.debug_repr(),
			Value::Closure(c) => format!("closure({:p})", c.lambda),
			Value::Blueprint(b) => format!("blueprint({b:p})"),
			val => format!("{val}"),
		};

		let op: Op = self.code[idx.0].into();

		match op.arg_type() {
			OpArg::None => {
				writeln!(writer, "Op{op:?}")?;
				Ok(1)
			}

			OpArg::Fixed => {
				let arg = self.read_u32(idx.0 + 1);
				writeln!(writer, "Op{op:?}({arg})")?;
				Ok(5)
			}

			OpArg::Uvarint => {
				let (arg, size) = self.read_uvarint(idx.0 + 1);
				write!(writer, "Op{op:?}({arg})")?;
				if let Op::Constant = &op {
					write!(writer, " (={})", self.constants[arg as usize])?;
				}
				writeln!(writer)?;
				Ok(1 + size)
			}

			OpArg::Custom => match op {
				Op::CoerceToString => {
					let kind: CoercionKind = self.code[idx.0 + 1].into();
					writeln!(writer, "Op{op:?}({kind:?})")?;
					Ok(2)
				}

				Op::Closure | Op::ThunkClosure | Op::ThunkSuspended => {
					let mut cidx = idx.0 + 1;

					let (bp_idx, size) = self.read_uvarint(cidx);
					cidx += size;

					let (header, list) = self.read_capture_header(cidx);
					cidx = list + header.size();

					write!(writer, "Op{op:?}(BP @ {bp_idx}, ")?;
					if header.captures_with() {
						write!(writer, "captures with, ")?;
					}
					writeln!(writer, "{} upvalues)", header.count())?;

					Ok(cidx - idx.0)
				}
				_ => panic!("noxi bug: don't know how to format argument for Op{op:?}"),
			},
		}
	}

	/// Count the number of Opcodes. This function has O(n) time complexity.
	pub fn op_count(&self) -> usize {
		if self.code.is_empty() {
			return 0;
		}

		let mut idx = 0;
		let mut count = 0;
		while idx <= self.last_op as usize {
			let op: Op = self.code[idx].into();
			let op_len = match op.arg_type() {
				OpArg::None => 1,
				OpArg::Uvarint => {
					let (_, len) = self.read_uvarint(idx + 1);
					len + 1
				}
				OpArg::Fixed => 5,
				OpArg::Custom => match op {
					Op::CoerceToString => 2,

					Op::Closure | Op::ThunkClosure | Op::ThunkSuspended => {
						let (_, size) = self.read_uvarint(idx + 1);
						let (header, list) = self.read_capture_header(idx + 1 + size);
						list + header.size() - idx
					}
					_ => panic!("noxi bug: arg_type returned Custom for wrong Op"),
				},
			};
			idx += op_len;
			count += 1;
		}
		count
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::test_utils::dummy_span;

	// Note: These tests are about the functionality of the `Chunk` type, the
	// opcodes used below do *not* represent valid, executable noxi code (and
	// don't need to).

	#[test]
	fn push_op() {
		let mut chunk = Chunk::default();
		let idx = chunk.push_op(Op::Add, dummy_span());
		assert_eq!(*chunk.code.last().unwrap(), Op::Add as u8);
		assert_eq!(chunk.code[idx], Op::Add as u8);
	}

	#[test]
	fn push_op_with_arg() {
		let mut chunk = Chunk::default();
		let mut idx = chunk.push_op(Op::Constant, dummy_span());
		chunk.push_uvarint(42);

		assert_eq!(chunk.code[idx], Op::Constant as u8);

		idx += 1;
		let (arg, size) = chunk.read_uvarint(idx);
		assert_eq!(idx + size, chunk.code.len());
		assert_eq!(arg, 42);
	}

	#[test]
	fn push_jump() {
		let mut chunk = Chunk::default();

		chunk.push_op(Op::Constant, dummy_span());
		chunk.push_uvarint(0);

		let idx = chunk.push_op(Op::Jump, dummy_span());
		chunk.push_u32(0);

		chunk.push_op(Op::Constant, dummy_span());
		chunk.push_uvarint(1);

		chunk.patch_jump(idx);
		chunk.push_op(Op::Return, dummy_span());

		#[rustfmt::skip]
        let expected: Vec<u8> = vec![
            Op::Constant as u8, 0,
            Op::Jump as u8, 2, 0, 0, 0,
            Op::Constant as u8, 1,
            Op::Return as u8,
        ];

		assert_eq!(chunk.code, expected);
	}

	#[test]
	fn take_finished_leaves_an_empty_chunk() {
		let mut chunk = Chunk::default();
		for value in 0..5 {
			let idx = chunk.push_constant(Value::Integer(value));
			chunk.push_op(Op::Constant, dummy_span());
			chunk.push_uvarint(idx.0 as u64);
			chunk.push_attrsets_pos_span(dummy_span());
		}
		let code = chunk.code.clone();

		let finished = chunk.take_finished();
		assert_eq!(finished.code, code);
		assert_eq!(finished.code.capacity(), code.len());
		assert_eq!(finished.constants.len(), 5);
		assert_eq!(finished.constants.capacity(), 5);
		assert_eq!(finished.attrsets_pos_spans().len(), 5);
		assert_eq!(finished.last_op(), Some((Op::Constant, 8)));
		assert_eq!(finished.first_span(), dummy_span());

		assert!(chunk.code.is_empty() && chunk.code.capacity() > 0);
		assert!(chunk.constants.is_empty() && chunk.spans.is_empty());
		assert!(chunk.attrsets_pos_spans().is_empty());
		assert_eq!(chunk.last_op(), None);

		// Nothing of the finished chunk reaches the next one.
		chunk.push_op(Op::Return, dummy_span());
		let next = chunk.take_finished();
		assert_eq!(next.code, [Op::Return as u8]);
		assert_eq!(next.first_span(), dummy_span());
	}

	#[test]
	fn op_count_skips_capture_lists() {
		use crate::opcode::{StackIdx, UpvalueIdx};

		for last in [1, 100, 70_000] {
			let mut chunk = Chunk::default();
			chunk.push_op(Op::ThunkSuspended, dummy_span());
			chunk.push_uvarint(0);
			let positions = [
				Position::stack_index(StackIdx(0)),
				Position::upvalue_index(UpvalueIdx(last)),
			];
			chunk.push_captures(&positions, false);
			chunk.push_op(Op::Return, dummy_span());

			assert_eq!(chunk.op_count(), 2);
			let (header, list) = chunk.read_capture_header(2);
			assert_eq!(header.position(&chunk.code[list..], 1).0, positions[1].0);
		}
	}

	#[test]
	fn op_count() {
		let mut chunk = Chunk::default();
		assert_eq!(chunk.op_count(), 0);

		chunk.push_op(Op::Constant, dummy_span());
		chunk.push_uvarint(0);

		let idx = chunk.push_op(Op::Jump, dummy_span());
		chunk.push_u32(0);

		chunk.push_op(Op::Constant, dummy_span());
		chunk.push_uvarint(1);

		chunk.patch_jump(idx);
		chunk.push_op(Op::Return, dummy_span());

		assert_eq!(chunk.op_count(), 4);
		assert_eq!(chunk.code.len(), 10);
	}
}
