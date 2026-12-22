// ==============================================================================
// LineIndex — byte offset to line and column
// ==============================================================================

/// Minimal line index for converting byte offsets to 1-indexed (line, column).
/// Column is measured in UTF-8 characters (not bytes), matching editor behavior.
pub struct LineIndex {
	/// Byte offset of the start of each line.
	line_starts: Vec<u32>,
}

impl LineIndex {
	pub fn new(text: &str) -> Self {
		let mut line_starts = vec![0u32];
		for (i, byte) in text.bytes().enumerate() {
			if byte == b'\n' {
				line_starts.push((i + 1) as u32);
			}
		}
		LineIndex { line_starts }
	}

	/// The 0-indexed line containing `byte_offset`.
	pub fn line(&self, byte_offset: u32) -> u32 {
		match self.line_starts.binary_search(&byte_offset) {
			Ok(exact) => exact as u32,
			Err(insert) => insert.saturating_sub(1) as u32,
		}
	}

	/// Returns `(line, column)`, both 1-indexed.
	/// Column counts UTF-8 characters from the start of the line.
	pub fn line_col(&self, text: &str, byte_offset: u32) -> (u32, u32) {
		let byte_offset = byte_offset.min(text.len() as u32);
		let line_idx = self.line(byte_offset) as usize;
		let line_start = self.line_starts[line_idx] as usize;
		let byte_offset = byte_offset as usize;
		let col_chars = text[line_start..byte_offset].chars().count();
		((line_idx + 1) as u32, (col_chars + 1) as u32)
	}
}
