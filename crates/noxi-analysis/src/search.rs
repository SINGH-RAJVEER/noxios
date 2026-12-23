//! Where `<nixpkgs>` leads, for the editor: the entries of `NIX_PATH`, or
//! the channels an evaluation without it searches. Entries that would have
//! to be downloaded are skipped.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use noxi_eval::{NixSearchPathEntry, parse_nix_path};

/// The entries of the search path that name a directory or file.
fn entries() -> &'static [NixSearchPathEntry] {
	static ENTRIES: OnceLock<Vec<NixSearchPathEntry>> = OnceLock::new();
	ENTRIES.get_or_init(|| {
		if let Some(path) = std::env::var_os("NIX_PATH") {
			return parse_nix_path(&path.to_string_lossy())
				.iter()
				.map(|element| NixSearchPathEntry::parse(element))
				.collect();
		}
		let home = std::env::var_os("HOME").map(PathBuf::from);
		let channels = Path::new("/nix/var/nix/profiles/per-user/root/channels");
		let mut entries = Vec::new();
		let mut push = |prefix: &str, path: PathBuf| {
			entries.push(NixSearchPathEntry {
				prefix: prefix.to_owned(),
				path: path.to_string_lossy().into_owned(),
			});
		};
		if let Some(home) = home {
			push("", home.join(".nix-defexpr/channels"));
		}
		push("nixpkgs", channels.join("nixpkgs"));
		push("", channels.to_owned());
		entries
	})
}

/// The path `<name>` stands for, if it exists on this machine.
pub fn find(name: &str) -> Option<PathBuf> {
	find_in(entries(), name)
}

fn find_in(entries: &[NixSearchPathEntry], name: &str) -> Option<PathBuf> {
	entries.iter().find_map(|entry| {
		let rest = match entry.prefix.as_str() {
			"" => name,
			prefix => {
				let rest = name.strip_prefix(prefix)?;
				if !rest.is_empty() && !rest.starts_with('/') {
					return None;
				}
				rest.trim_start_matches('/')
			}
		};
		// A URL or a `flake:` reference is not an absolute path either.
		let path = Path::new(&entry.path);
		if !path.is_absolute() {
			return None;
		}
		let found = if rest.is_empty() {
			path.to_owned()
		} else {
			path.join(rest)
		};
		found.exists().then_some(found)
	})
}
