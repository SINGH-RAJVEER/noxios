//! Build-time call stub generation for store-path-linked Linux executables.
#![forbid(unsafe_code)]

mod elf;
pub use elf::resolve_functions;

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};

/// An imported function resolved against the exact file that provides it.
///
/// The offset is the ELF virtual address relative to the load bias.
pub struct ResolvedFunction {
	pub library: PathBuf,
	pub offset: u64,
}

/// One slot per library, with one call stub per imported function.
///
/// The caller must keep the library order when emitting runtime metadata.
/// Imports are numbered in input order, starting at zero.
pub struct CallStubs {
	pub libraries: Vec<PathBuf>,
	pub assembly: String,
}

/// Emit x86-64 tail calls. The final link must define a contiguous array
/// of 64-bit load biases at `__noxi_store_link_bases`.
pub fn x86_64_call_stubs(imports: &[ResolvedFunction]) -> CallStubs {
	let mut libraries = Vec::new();
	let mut slots = BTreeMap::<&Path, usize>::new();
	let mut assembly = String::from("\t.text\n\t.hidden __noxi_store_link_bases\n");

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
	}
}
