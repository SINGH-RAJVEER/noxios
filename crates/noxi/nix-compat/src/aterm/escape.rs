/// The replacement for a byte ATerm strings escape.
fn replacement(byte: u8) -> Option<&'static [u8]> {
	match byte {
		b'\\' => Some(b"\\\\"),
		b'\n' => Some(b"\\n"),
		b'\r' => Some(b"\\r"),
		b'\t' => Some(b"\\t"),
		b'"' => Some(b"\\\""),
		_ => None,
	}
}

/// The offset of the first byte in `bytes` that has a [`replacement`]. Few
/// strings have one, so this first tests whole blocks for any candidate.
fn next_escape(bytes: &[u8]) -> Option<usize> {
	const BLOCK: usize = 16;
	let mut offset = 0;
	for block in bytes.chunks_exact(BLOCK) {
		// No branch, so that the compiler can test all bytes at once.
		let candidate = block.iter().fold(false, |found, &byte| {
			found | (byte < b' ') | (byte == b'"') | (byte == b'\\')
		});
		if candidate && let Some(at) = block.iter().position(|b| replacement(*b).is_some()) {
			return Some(offset + at);
		}
		offset += BLOCK;
	}
	let rest = &bytes[offset..];
	let at = rest.iter().position(|b| replacement(*b).is_some())?;
	Some(offset + at)
}

/// Given a byte sequence, writes it in escaped form to the passed writer.
/// Does not add surrounding quotes.
pub fn write_escaped<P: AsRef<[u8]>>(s: P, w: &mut impl std::io::Write) -> std::io::Result<()> {
	let mut rest = s.as_ref();
	while let Some(at) = next_escape(rest) {
		w.write_all(&rest[..at])?;
		w.write_all(replacement(rest[at]).unwrap_or_default())?;
		rest = &rest[at + 1..];
	}
	w.write_all(rest)
}

#[cfg(test)]
mod tests {
	use super::write_escaped;
	use rstest::rstest;

	#[rstest]
	#[case::empty(b"", b"")]
	#[case::doublequote(b"\"", b"\\\"")]
	#[case::colon(b":", b":")]
	#[case::complex(b"foo\n\rbar\\baz", b"foo\\n\\rbar\\\\baz")]
	#[case::blocks(
		b"0123456789abcde\"0123\x0156789abcdef\t",
		b"0123456789abcde\\\"0123\x0156789abcdef\\t"
	)]
	fn escape(#[case] input: &[u8], #[case] expected: &[u8]) {
		let mut buf = Vec::new();
		write_escaped(input, &mut buf).unwrap();

		assert_eq!(expected, buf.as_slice());
	}
}
