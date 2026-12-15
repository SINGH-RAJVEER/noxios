//! Build-time call stub generation for store-path-linked Linux executables.
#![forbid(unsafe_code)]

mod elf;
pub use elf::resolve_functions;

use std::collections::BTreeMap;
use std::fmt::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Startup code that fills the load-bias slots through glibc's `dlopen`.
///
/// Compile and link it with the generated assembly. It loads each library
/// by its exact path before default-priority constructors run, checks that
/// the loader mapped that file, and exits with status 127 otherwise.
pub const GLIBC_RUNTIME: &str = include_str!("glibc_runtime.c");

/// An imported function resolved against the exact file that provides it.
///
/// The offset is the ELF virtual address relative to the load bias. For an
/// indirect function (`STT_GNU_IFUNC`) it locates the resolver, which the
/// runtime calls once at startup to choose the implementation.
pub struct ResolvedFunction {
	pub library: PathBuf,
	pub offset: u64,
	pub indirect: bool,
}

/// One slot per library, with one call stub per imported function.
///
/// Imports are numbered in input order, starting at zero. Slots follow the
/// order of `libraries`, which is also the order of the path table.
pub struct CallStubs {
	pub libraries: Vec<PathBuf>,
	pub assembly: String,
}

/// Emit x86-64 tail calls and the runtime metadata they read.
///
/// The assembly defines these hidden symbols:
///
/// - `__noxi_store_link_bases`: one zeroed 64-bit load bias per library.
/// - `__noxi_store_link_count`: the number of libraries, as a 64-bit value.
/// - `__noxi_store_link_paths`: one 32-bit offset per library, relative to
///   the table itself, to the library's NUL-terminated path.
/// - `__noxi_store_link_targets`: one zeroed 64-bit address per indirect
///   import, in import order.
/// - `__noxi_store_link_indirect_count`: the number of indirect imports.
/// - `__noxi_store_link_indirect`: per indirect import, the 64-bit resolver
///   offset followed by the 64-bit library slot.
///
/// The relative offsets need no dynamic relocations. A runtime such as
/// [`GLIBC_RUNTIME`] must fill the bases, then call each resolver and store
/// its result in the matching target, before the first call.
pub fn x86_64_call_stubs(imports: &[ResolvedFunction]) -> CallStubs {
	let mut libraries = Vec::new();
	let mut slots = BTreeMap::<&Path, usize>::new();
	let mut indirect = Vec::new();
	let mut assembly = String::from("\t.text\n");

	for (index, import) in imports.iter().enumerate() {
		let slot = *slots.entry(&import.library).or_insert_with(|| {
			let slot = libraries.len();
			libraries.push(import.library.clone());
			slot
		});
		let slot_offset = slot * 8;
		let offset = import.offset;
		write!(
			assembly,
			"\t.globl __noxi_store_link_call_{index}\n\
			 \t.hidden __noxi_store_link_call_{index}\n\
			 \t.type __noxi_store_link_call_{index}, @function\n\
			 __noxi_store_link_call_{index}:\n"
		)
		.unwrap();
		if import.indirect {
			let target_offset = indirect.len() * 8;
			indirect.push((offset, slot));
			writeln!(
				assembly,
				"\tjmp *__noxi_store_link_targets+{target_offset}(%rip)"
			)
			.unwrap();
		} else {
			// Both scratch registers are caller-saved in the SysV x86-64 ABI.
			// Keep %rax intact because %al carries the variadic vector argument count.
			write!(
				assembly,
				"\tmovq __noxi_store_link_bases+{slot_offset}(%rip), %r11\n\
				 \tmovabsq ${offset:#x}, %r10\n\
				 \taddq %r10, %r11\n\
				 \tjmp *%r11\n"
			)
			.unwrap();
		}
		writeln!(
			assembly,
			"\t.size __noxi_store_link_call_{index}, .-__noxi_store_link_call_{index}"
		)
		.unwrap();
	}

	let count = libraries.len();
	let size = count * 8;
	let indirect_count = indirect.len();
	let targets = indirect_count * 8;
	let indirect_size = indirect_count * 16;
	let entries: String = indirect
		.iter()
		.map(|(offset, slot)| format!("\t.quad {offset:#x}\n\t.quad {slot}\n"))
		.collect();
	write!(
		assembly,
		"\t.bss\n\
		 \t.balign 8\n\
		 \t.globl __noxi_store_link_bases\n\
		 \t.hidden __noxi_store_link_bases\n\
		 \t.type __noxi_store_link_bases, @object\n\
		 __noxi_store_link_bases:\n\
		 \t.zero {size}\n\
		 \t.size __noxi_store_link_bases, {size}\n\
		 \t.globl __noxi_store_link_targets\n\
		 \t.hidden __noxi_store_link_targets\n\
		 \t.type __noxi_store_link_targets, @object\n\
		 __noxi_store_link_targets:\n\
		 \t.zero {targets}\n\
		 \t.size __noxi_store_link_targets, {targets}\n\
		 \t.section .rodata\n\
		 \t.balign 8\n\
		 \t.globl __noxi_store_link_indirect_count\n\
		 \t.hidden __noxi_store_link_indirect_count\n\
		 \t.type __noxi_store_link_indirect_count, @object\n\
		 __noxi_store_link_indirect_count:\n\
		 \t.quad {indirect_count}\n\
		 \t.size __noxi_store_link_indirect_count, 8\n\
		 \t.globl __noxi_store_link_indirect\n\
		 \t.hidden __noxi_store_link_indirect\n\
		 \t.type __noxi_store_link_indirect, @object\n\
		 __noxi_store_link_indirect:\n\
		 {entries}\
		 \t.size __noxi_store_link_indirect, {indirect_size}\n\
		 \t.balign 8\n\
		 \t.globl __noxi_store_link_count\n\
		 \t.hidden __noxi_store_link_count\n\
		 \t.type __noxi_store_link_count, @object\n\
		 __noxi_store_link_count:\n\
		 \t.quad {count}\n\
		 \t.size __noxi_store_link_count, 8\n\
		 \t.balign 4\n\
		 \t.globl __noxi_store_link_paths\n\
		 \t.hidden __noxi_store_link_paths\n\
		 \t.type __noxi_store_link_paths, @object\n\
		 __noxi_store_link_paths:\n"
	)
	.unwrap();
	for slot in 0..count {
		writeln!(
			assembly,
			"\t.long .Lnoxi_store_link_path_{slot} - __noxi_store_link_paths"
		)
		.unwrap();
	}
	writeln!(assembly, "\t.size __noxi_store_link_paths, {}", count * 4).unwrap();
	for (slot, library) in libraries.iter().enumerate() {
		write!(assembly, ".Lnoxi_store_link_path_{slot}:\n\t.asciz \"").unwrap();
		for &byte in library.as_os_str().as_bytes() {
			match byte {
				b'"' | b'\\' => write!(assembly, "\\{}", char::from(byte)),
				b' '..=b'~' => write!(assembly, "{}", char::from(byte)),
				_ => write!(assembly, "\\{byte:03o}"),
			}
			.unwrap();
		}
		assembly.push_str("\"\n");
	}

	assembly.push_str("\t.section .note.GNU-stack,\"\",@progbits\n");
	CallStubs {
		libraries,
		assembly,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn reuses_one_slot_per_library_in_first_use_order() {
		let imports = [
			ResolvedFunction {
				library: "/nix/store/b/lib/libb.so".into(),
				offset: 16,
				indirect: false,
			},
			ResolvedFunction {
				library: "/nix/store/a/lib/liba.so".into(),
				offset: 32,
				indirect: false,
			},
			ResolvedFunction {
				library: "/nix/store/b/lib/libb.so".into(),
				offset: 0x8000_0000,
				indirect: false,
			},
		];
		let stubs = x86_64_call_stubs(&imports);
		assert_eq!(
			stubs.libraries,
			[
				PathBuf::from("/nix/store/b/lib/libb.so"),
				PathBuf::from("/nix/store/a/lib/liba.so"),
			]
		);
		assert_eq!(
			stubs
				.assembly
				.matches("__noxi_store_link_bases+0(%rip)")
				.count(),
			2
		);
		assert_eq!(
			stubs
				.assembly
				.matches("__noxi_store_link_bases+8(%rip)")
				.count(),
			1
		);
		assert!(stubs.assembly.contains("movabsq $0x80000000, %r10"));
		assert!(stubs.assembly.contains("\t.zero 16\n"));
		assert!(stubs.assembly.contains("\t.quad 2\n"));
		assert!(
			stubs
				.assembly
				.contains(".Lnoxi_store_link_path_1:\n\t.asciz \"/nix/store/a/lib/liba.so\"\n")
		);
	}

	#[test]
	fn indirect_imports_jump_through_resolved_targets() {
		let library = PathBuf::from("/nix/store/c/lib/libc.so.6");
		let import = |offset, indirect| ResolvedFunction {
			library: library.clone(),
			offset,
			indirect,
		};
		let stubs =
			x86_64_call_stubs(&[import(0x10, true), import(0x20, false), import(0x30, true)]);
		let assembly = &stubs.assembly;
		assert!(
			assembly
				.contains("__noxi_store_link_call_0:\n\tjmp *__noxi_store_link_targets+0(%rip)\n")
		);
		assert!(
			assembly
				.contains("__noxi_store_link_call_2:\n\tjmp *__noxi_store_link_targets+8(%rip)\n")
		);
		assert!(
			assembly.contains("__noxi_store_link_call_1:\n\tmovq __noxi_store_link_bases+0(%rip)")
		);
		assert!(assembly.contains(
			"__noxi_store_link_indirect:\n\t.quad 0x10\n\t.quad 0\n\t.quad 0x30\n\t.quad 0\n"
		));
	}

	#[test]
	fn escapes_library_paths_for_the_assembler() {
		use std::ffi::OsStr;

		let library = PathBuf::from(OsStr::from_bytes(b"/lib/a\"b\\c\nd\xff.so"));
		let stubs = x86_64_call_stubs(&[ResolvedFunction {
			library,
			offset: 0,
			indirect: false,
		}]);
		assert!(
			stubs
				.assembly
				.contains("\t.asciz \"/lib/a\\\"b\\\\c\\012d\\377.so\"\n")
		);
	}
}
