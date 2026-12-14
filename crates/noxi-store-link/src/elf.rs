use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use object::read::elf::{Dyn, ElfFile64, Sym};
use object::{Endianness, Object, ObjectKind, elf};

use crate::ResolvedFunction;

/// One exported definition of a name. `version` is `None` for an
/// unversioned export and `hidden` marks a non-default (`name@VER`) version.
struct Export<'data> {
	version: Option<&'data [u8]>,
	hidden: bool,
	address: u64,
	ifunc: bool,
}

/// Resolve named functions against an explicitly selected Linux x86-64 DSO.
///
/// A plain `name` selects the export a static link would bind: the
/// unversioned definition or the default (`name@@VER`) version. `name@VER`
/// selects that exact version, including non-default ones. Global, weak,
/// default-visibility and protected functions are supported. GNU indirect
/// functions are rejected because their target is chosen at load time.
/// Provider selection and interposition across libraries are the
/// responsibility of the caller.
pub fn resolve_functions(library: &Path, names: &[&str]) -> io::Result<Vec<ResolvedFunction>> {
	let invalid = |message: &str| {
		io::Error::new(
			io::ErrorKind::InvalidData,
			format!("{}: {message}", library.display()),
		)
	};
	let bytes = fs::read(library)?;
	let data = bytes.as_slice();
	let file = ElfFile64::<Endianness>::parse(data).map_err(|err| invalid(&err.to_string()))?;
	let endian = file.endian();
	let sections = file.elf_section_table();
	// An interpreter alone does not make an executable: glibc's libc.so.6
	// has one so it can print its version. PIE executables set DF_1_PIE.
	let pie = sections
		.dynamic(endian, data)
		.map_err(|err| invalid(&err.to_string()))?
		.into_iter()
		.flat_map(|(entries, _)| entries)
		.any(|entry| {
			entry.d_tag(endian) == u64::from(elf::DT_FLAGS_1)
				&& entry.d_val(endian) & u64::from(elf::DF_1_PIE) != 0
		});
	if file.elf_header().e_machine.get(endian) != elf::EM_X86_64
		|| file.kind() != ObjectKind::Dynamic
		|| !file.is_little_endian()
		|| pie
	{
		return Err(invalid("expected an x86-64 ELF shared object"));
	}
	let versions = sections
		.versions(endian, data)
		.map_err(|err| invalid(&err.to_string()))?;
	let symbols = file.elf_dynamic_symbol_table();
	let strings = symbols.strings();

	let mut exports = BTreeMap::<&[u8], Vec<Export>>::new();
	for (index, symbol) in symbols.enumerate() {
		let binding = symbol.st_bind();
		let kind = symbol.st_type();
		if !matches!(binding, elf::STB_GLOBAL | elf::STB_WEAK)
			|| !matches!(kind, elf::STT_FUNC | elf::STT_GNU_IFUNC)
			|| !matches!(
				symbol.st_visibility(),
				elf::STV_DEFAULT | elf::STV_PROTECTED
			) {
			continue;
		}
		let (version, hidden) = match &versions {
			Some(versions) => {
				let version_index = versions.version_index(endian, index);
				if version_index.is_local() {
					continue;
				}
				let version = versions
					.version(version_index)
					.map_err(|err| invalid(&err.to_string()))?
					.map(|version| version.name());
				(version, version_index.is_hidden())
			}
			None => (None, false),
		};
		let address = symbol.st_value(endian);
		let Some(section) = symbols
			.symbol_section(endian, symbol, index)
			.map_err(|err| invalid(&err.to_string()))?
			.and_then(|index| sections.section(index).ok())
		else {
			continue;
		};
		let required = u64::from(elf::SHF_ALLOC | elf::SHF_EXECINSTR);
		let start = section.sh_addr.get(endian);
		if section.sh_flags.get(endian) & required != required
			|| address
				.checked_sub(start)
				.is_none_or(|offset| offset >= section.sh_size.get(endian))
		{
			continue;
		}
		let name = symbol
			.name(endian, strings)
			.map_err(|err| invalid(&err.to_string()))?;
		let definitions = exports.entry(name).or_default();
		if let Some(previous) = definitions.iter().find(|export| export.version == version) {
			if previous.address != address {
				return Err(invalid(&format!(
					"ambiguous export {:?}",
					String::from_utf8_lossy(name)
				)));
			}
			continue;
		}
		definitions.push(Export {
			version,
			hidden,
			address,
			ifunc: kind == elf::STT_GNU_IFUNC,
		});
	}

	names
		.iter()
		.map(|request| {
			let (name, version) = match request.split_once('@') {
				Some((name, version)) => (name, Some(version.as_bytes())),
				None => (*request, None),
			};
			let mut candidates =
				exports
					.get(name.as_bytes())
					.into_iter()
					.flatten()
					.filter(|export| match version {
						Some(version) => export.version == Some(version),
						None => !export.hidden,
					});
			let export = candidates.next().ok_or_else(|| {
				invalid(&format!("no supported function export named {request:?}"))
			})?;
			if candidates.next().is_some() {
				return Err(invalid(&format!("ambiguous export {request:?}")));
			}
			if export.ifunc {
				return Err(invalid(&format!(
					"{request:?} is an indirect function and needs load-time resolution"
				)));
			}
			Ok(ResolvedFunction {
				library: library.to_owned(),
				offset: export.address,
			})
		})
		.collect()
}
