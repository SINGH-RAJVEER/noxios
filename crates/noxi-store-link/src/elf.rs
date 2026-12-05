use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use object::{
	Architecture, BinaryFormat, Object, ObjectKind, ObjectSection, ObjectSymbol, SymbolFlags, elf,
};

use crate::ResolvedFunction;

/// Resolve named functions against an explicitly selected Linux x86-64 DSO.
///
/// This supports ordinary, unversioned global function exports. Provider
/// selection and ELF interposition rules are the responsibility of the caller.
pub fn resolve_functions(library: &Path, names: &[&str]) -> io::Result<Vec<ResolvedFunction>> {
	let invalid = |message: &str| {
		io::Error::new(
			io::ErrorKind::InvalidData,
			format!("{}: {message}", library.display()),
		)
	};
	let bytes = fs::read(library)?;
	let file = object::File::parse(bytes.as_slice()).map_err(|err| invalid(&err.to_string()))?;
	if file.format() != BinaryFormat::Elf
		|| file.kind() != ObjectKind::Dynamic
		|| file.architecture() != Architecture::X86_64
		|| !file.is_little_endian()
		|| file.section_by_name(".interp").is_some()
	{
		return Err(invalid("expected an x86-64 ELF shared object"));
	}
	let versions = file
		.section_by_name(".gnu.version")
		.map(|section| section.data())
		.transpose()
		.map_err(|err| invalid(&err.to_string()))?;

	let mut exports = BTreeMap::new();
	for symbol in file.dynamic_symbols() {
		let SymbolFlags::Elf { st_info, st_other } = symbol.flags() else {
			continue;
		};
		if !symbol.is_definition()
			|| st_info != (elf::STB_GLOBAL << 4) | elf::STT_FUNC
			|| st_other & 3 != elf::STV_DEFAULT
		{
			continue;
		}
		if let Some(versions) = versions {
			let index = symbol.index().0.saturating_mul(2);
			let version = versions
				.get(index..)
				.and_then(|entry| entry.first_chunk::<2>())
				.ok_or_else(|| invalid("truncated GNU symbol version table"))?;
			if u16::from_le_bytes(*version) != 1 {
				continue;
			}
		}
		let Some(section) = symbol
			.section_index()
			.and_then(|index| file.section_by_index(index).ok())
		else {
			continue;
		};
		let object::SectionFlags::Elf { sh_flags } = section.flags() else {
			continue;
		};
		let required = (elf::SHF_ALLOC | elf::SHF_EXECINSTR) as u64;
		if sh_flags & required != required
			|| symbol
				.address()
				.checked_sub(section.address())
				.is_none_or(|offset| offset >= section.size())
		{
			continue;
		}
		let name = symbol
			.name_bytes()
			.map_err(|err| invalid(&err.to_string()))?;
		if let Some(previous) = exports.insert(name, symbol.address())
			&& previous != symbol.address()
		{
			return Err(invalid(&format!(
				"ambiguous export {:?}",
				String::from_utf8_lossy(name)
			)));
		}
	}

	names
		.iter()
		.map(|name| {
			let offset = exports
				.get(name.as_bytes())
				.copied()
				.ok_or_else(|| invalid(&format!("no supported function export named {name:?}")))?;
			Ok(ResolvedFunction {
				library: library.to_owned(),
				offset,
			})
		})
		.collect()
}
