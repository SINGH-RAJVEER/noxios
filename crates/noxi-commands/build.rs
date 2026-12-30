//! Ask the linker for a build ID, by which `reuse` knows records of another
//! build. Without one it digests the whole program.

fn main() {
	println!("cargo::rerun-if-changed=build.rs");
	if std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "linux") {
		println!("cargo::rustc-link-arg-bins=-Wl,--build-id=sha1");
	}
}
