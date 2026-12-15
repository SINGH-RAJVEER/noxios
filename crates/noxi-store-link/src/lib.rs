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
/// The offset is the ELF virtual address relative to the load bias.
pub struct ResolvedFunction {
	pub library: PathBuf,
	pub offset: u64,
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
///
/// The relative offsets need no dynamic relocations. A runtime such as
/// [`GLIBC_RUNTIME`] must fill the bases before the first call.
pub fn x86_64_call_stubs(imports: &[ResolvedFunction]) -> CallStubs {
	let mut libraries = Vec::new();
	let mut slots = BTreeMap::<&Path, usize>::new();
	let mut assembly = String::from("\t.text\n");

	for (index, import) in imports.iter().enumerate() {
		let slot = *slots.entry(&import.library).or_insert_with(|| {
			let slot = libraries.len();
			libraries.push(import.library.clone());
			slot
		});
		let slot_offset = slot * 8;
		let offset = import.offset;
		// Both scratch registers are caller-saved in the SysV x86-64 ABI.
		// Keep %rax intact because %al carries the variadic vector argument count.
		write!(
			assembly,
			"\t.globl __noxi_store_link_call_{index}\n\
			 \t.hidden __noxi_store_link_call_{index}\n\
			 \t.type __noxi_store_link_call_{index}, @function\n\
			 __noxi_store_link_call_{index}:\n\
			 \tmovq __noxi_store_link_bases+{slot_offset}(%rip), %r11\n\
			 \tmovabsq ${offset:#x}, %r10\n\
			 \taddq %r10, %r11\n\
			 \tjmp *%r11\n\
			 \t.size __noxi_store_link_call_{index}, .-__noxi_store_link_call_{index}\n"
		)
		.unwrap();
	}

	let count = libraries.len();
	let size = count * 8;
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
		 \t.section .rodata\n\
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
			},
			ResolvedFunction {
				library: "/nix/store/a/lib/liba.so".into(),
				offset: 32,
			},
			ResolvedFunction {
				library: "/nix/store/b/lib/libb.so".into(),
				offset: 0x8000_0000,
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
	fn escapes_library_paths_for_the_assembler() {
		use std::ffi::OsStr;

		let library = PathBuf::from(OsStr::from_bytes(b"/lib/a\"b\\c\nd\xff.so"));
		let stubs = x86_64_call_stubs(&[ResolvedFunction { library, offset: 0 }]);
		assert!(
			stubs
				.assembly
				.contains("\t.asciz \"/lib/a\\\"b\\\\c\\012d\\377.so\"\n")
		);
	}
}
