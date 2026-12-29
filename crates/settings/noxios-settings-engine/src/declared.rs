//! Which packages the user's files name, for finding out where one comes from.
//!
//! [`scan`](crate::scan) finds the entries that Settings can move or edit. This
//! reads more forms of them, such as `(pkgs.a.override { })` or a list from a
//! `let`, and follows files that are given by a literal path. What it cannot
//! read, it names: a package that was not found can be there.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use rnix::{SyntaxKind as Kind, SyntaxNode};

use crate::manifest::migration::{literal_path, resolved};
use crate::manifest::unquote;
use crate::scan::flake_package_token;

/// A package that a file names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
	/// Its attribute below `pkgs`, or the last part of another path.
	pub attr: String,
	/// The option it is a value of.
	pub place: String,
	pub file: PathBuf,
	/// One-based.
	pub line: usize,
	/// Whether it is `attr` of `pkgs`, and not only something of that name,
	/// such as a script or a package of a flake.
	pub from_pkgs: bool,
	/// The path of its option from the module that the file is, if known. That
	/// of a container begins with `containers`.
	pub option: Option<String>,
}

/// Something that may name packages and was not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unread {
	/// The option it is a value of; `None` when it is not about one.
	pub place: Option<String>,
	/// What it is: its first line, shortened, or a reason.
	pub text: String,
	pub file: PathBuf,
	/// One-based; `None` for the whole file.
	pub line: Option<usize>,
	/// The names in it.
	words: BTreeSet<String>,
}

impl Unread {
	/// Whether one of `names` is written in it.
	#[must_use]
	pub fn mentions(&self, names: &BTreeSet<String>) -> bool {
		!self.words.is_disjoint(names)
	}
}

/// What was found in the user's files.
#[derive(Debug, Clone, Default)]
pub struct Declared {
	pub named: Vec<Named>,
	pub unread: Vec<Unread>,
	/// Modules that are turned on. One usually adds a package of its name.
	pub modules: Vec<Unread>,
}

/// Reads `roots`, and the files that these and so on give by a literal path.
/// Files of Settings itself are left out, since their lists are known.
#[must_use]
pub fn read(roots: &[PathBuf]) -> Declared {
	read_with(Reader::default(), roots)
}

/// Where the package list of a target, in its `main` file or one that this
/// follows, has the package `attr` besides the entries that `managed` holds,
/// which Settings itself can take out.
#[must_use]
pub fn beside_the_managed(
	main: &Path,
	managed: &crate::ManagedFile,
	home: bool,
	attr: &str,
) -> Option<Named> {
	let options = [
		crate::PackageMode::Configuration,
		crate::PackageMode::Profile,
	]
	.map(|mode| crate::inline::package_attr(home, mode));
	let own = managed.lines_of(home, attr);
	let managed = resolved(managed.path());
	let mut reader = Reader::default();
	let mut queue = vec![resolved(main)];
	let mut seen = BTreeSet::new();
	// Only what a module imports adds to its options. A file that is named
	// elsewhere can be another system, such as a container.
	while let Some((files, _)) = queue.pop().map(|path| files_at(&path).unwrap_or_default()) {
		for file in files {
			let file = resolved(&file);
			if crate::inline::is_generated(&file) || !seen.insert(file.clone()) {
				continue;
			}
			reader.file(&file);
			if let Ok(source) = fs::read_to_string(&file) {
				let directory = file.parent().unwrap_or(Path::new("/"));
				queue.extend(crate::manifest::own_imports_in(&source, directory));
				queue.extend(variant_imports(&source, directory));
			}
		}
	}
	reader.found.named.into_iter().find(|named| {
		let option = named.option.as_deref().unwrap_or_default();
		named.from_pkgs
			&& named.attr == attr
			&& options.contains(&inherited(option))
			&& !(named.file == managed && own.contains(&named.line))
	})
}

/// The files that the specialisations and virtual machine variants in the
/// module `source`, which is in `directory`, import.
fn variant_imports(source: &str, directory: &Path) -> Vec<PathBuf> {
	rnix::Root::parse(source)
		.syntax()
		.descendants()
		.filter(|node| node.kind() == Kind::NODE_ATTRPATH_VALUE)
		.filter(|node| {
			let Some(path) = module_option(node) else {
				return false;
			};
			let mut path = path.as_slice();
			if let [first, rest @ ..] = path
				&& first == "config"
			{
				path = rest;
			}
			if let [rest @ .., last] = path
				&& last == "imports"
			{
				path = rest;
			}
			match path {
				[first, _, last] => first == "specialisation" && last == "configuration",
				[first, last] => first == "virtualisation" && last.starts_with("vmVariant"),
				_ => false,
			}
		})
		.filter_map(|node| node.children().nth(1))
		.flat_map(|value| crate::manifest::imports_of(&value, directory))
		.collect()
}

/// `option` without the part that says that it is in a specialisation or a
/// virtual machine variant. These have everything that the system has as well.
fn inherited(option: &str) -> &str {
	let plain = |option| str::strip_prefix(option, "config.").unwrap_or(option);
	let option = plain(option);
	let variant = option
		.strip_prefix("virtualisation.vmVariant.")
		.or_else(|| option.strip_prefix("virtualisation.vmVariantWithBootLoader."))
		.or_else(|| {
			let (_, rest) = option
				.strip_prefix("specialisation.")?
				.split_once(".configuration.")?;
			Some(rest)
		});
	variant.map_or(option, plain)
}

/// What [`read`] finds in one configuration: in `root`, its main file, and in
/// the parts of `flake` that make the output `set.name`. When a flake does not
/// write these out, this is less than the configuration has, never more.
#[must_use]
pub fn read_output(flake: &Path, set: &str, name: &str, root: &Path) -> Declared {
	let reader = Reader {
		output: Some((resolved(flake), [set.to_owned(), name.to_owned()])),
		..Reader::default()
	};
	read_with(reader, &[flake.to_path_buf(), root.to_path_buf()])
}

/// The nodes of a flake that make `output`: what is assigned to it, and what
/// the names in that stand for.
fn parts_of(flake: &SyntaxNode, output: &[String]) -> Vec<SyntaxNode> {
	let mut parts: Vec<SyntaxNode> = flake
		.descendants()
		.filter(|node| {
			node.kind() == Kind::NODE_ATTRPATH_VALUE
				&& option(node).is_some_and(|(path, _)| path.ends_with(output))
		})
		.collect();
	let mut at = 0;
	while let Some(part) = parts.get(at).cloned() {
		at += 1;
		for name in part.descendants() {
			// A part of a set, such as `hosts.other`, is not all of it.
			let is_name = name.kind() == Kind::NODE_IDENT
				&& name.parent().is_none_or(|parent| {
					!matches!(parent.kind(), Kind::NODE_ATTRPATH | Kind::NODE_SELECT)
				});
			if !is_name {
				continue;
			}
			if let Bound::To(value) = bound(&name, &name.to_string())
				&& !value.ancestors().any(|above| parts.contains(&above))
			{
				parts.push(value);
			}
		}
	}
	parts
}

/// Reads for [`read`] and [`read_output`].
fn read_with(mut reader: Reader, roots: &[PathBuf]) -> Declared {
	/// Far above any configuration.
	const MAX_FILES: usize = 4000;
	let mut queue: Vec<PathBuf> = roots.iter().rev().map(|root| resolved(root)).collect();
	let mut seen = BTreeSet::new();
	while let Some(path) = queue.pop() {
		let Some((files, all)) = files_at(&path) else {
			continue;
		};
		if !all {
			reader.skip(
				&path,
				"not all of the files in it could be read, or there are too many",
			);
		}
		for file in files {
			let file = resolved(&file);
			if crate::inline::is_generated(&file) || seen.contains(&file) {
				continue;
			}
			if seen.len() == MAX_FILES {
				reader.skip(&file, "there are too many files to read all of them");
				return reader.found;
			}
			seen.insert(file.clone());
			queue.extend(reader.file(&file));
		}
	}
	reader.found
}

/// The files that a path in the configuration stands for: a directory is its
/// `default.nix`, or without one, for something that imports all of it, every
/// file in it. Also says whether these are all. `None` when there is nothing
/// that can be read.
fn files_at(path: &Path) -> Option<(Vec<PathBuf>, bool)> {
	if !is_readable(path) {
		return None;
	}
	if !path.is_dir() {
		return Some((vec![path.to_path_buf()], true));
	}
	let default = path.join("default.nix");
	if default.exists() {
		return Some((vec![default], true));
	}
	let mut files = Vec::new();
	let all = collect(path, &mut { MAX_ENTRIES }, &mut files);
	Some((files, all))
}

/// Whether [`files_at`] has something for `path`.
fn is_readable(path: &Path) -> bool {
	let nix = path.extension().is_some_and(|kind| kind == "nix");
	!path.starts_with("/nix/store") && (path.is_dir() || nix && path.exists())
}

/// How many files and directories are looked at below one directory.
const MAX_ENTRIES: usize = 10_000;

/// Adds the Nix files below `dir`. False when some are missing: a directory
/// cannot be read, or there are more than `left` files and directories.
fn collect(dir: &Path, left: &mut usize, files: &mut Vec<PathBuf>) -> bool {
	let Ok(entries) = fs::read_dir(dir) else {
		return false;
	};
	let mut all = true;
	let mut entries: Vec<_> = entries.flatten().take(*left + 1).collect();
	entries.sort_by_key(fs::DirEntry::file_name);
	for entry in entries {
		if *left == 0 {
			return false;
		}
		*left -= 1;
		let path = entry.path();
		if entry.file_name().as_encoded_bytes().starts_with(b".") {
			continue;
		}
		let Ok(kind) = entry.file_type() else {
			continue;
		};
		if kind.is_dir() {
			all &= collect(&path, left, files);
		} else if path.extension().is_some_and(|kind| kind == "nix") {
			files.push(path);
		}
	}
	all
}

/// What an expression is read as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
	/// The packages of an option.
	List,
	Package,
}

/// Where an expression is.
#[derive(Clone)]
struct Context<'a> {
	place: &'a str,
	/// See [`Named::option`].
	option: Option<&'a str>,
	file: &'a Path,
	source: &'a str,
	depth: usize,
}

#[derive(Default)]
struct Reader {
	found: Declared,
	/// Expressions that were read, since a name can stand for one twice.
	read: BTreeSet<(PathBuf, usize, String)>,
	/// The flake of which only one output is read.
	output: Option<(PathBuf, [String; 2])>,
}

impl Reader {
	fn skip(&mut self, file: &Path, reason: &str) {
		self.found.unread.push(Unread {
			place: None,
			text: reason.to_owned(),
			file: file.to_path_buf(),
			line: None,
			words: BTreeSet::new(),
		});
	}

	/// Reads the options in `file`, and returns the paths in it.
	fn file(&mut self, file: &Path) -> Vec<PathBuf> {
		let source = match fs::read_to_string(file) {
			Ok(source) => source,
			Err(error) => {
				self.skip(file, &format!("it cannot be read: {error}"));
				return Vec::new();
			}
		};
		let parsed = rnix::Root::parse(&source);
		if !parsed.errors().is_empty() {
			self.skip(file, "it has a syntax error");
		}
		let directory = file.parent().unwrap_or(Path::new("/"));
		// The outputs of a flake have lists of the same names.
		let flake = file.file_name().is_some_and(|name| name == "flake.nix");
		let mut paths = Vec::new();
		let parts = match &self.output {
			Some((flake, output)) if flake == file => parts_of(&parsed.syntax(), output),
			_ => vec![parsed.syntax()],
		};
		for node in parts.iter().flat_map(SyntaxNode::descendants) {
			match node.kind() {
				Kind::NODE_PATH_REL | Kind::NODE_PATH_ABS => {
					let path = if is_computed(&node) {
						None
					} else {
						literal_path(&node, directory)
					};
					let readable = path.as_deref().is_some_and(is_readable);
					paths.extend(path.filter(|path| !is_installed(&node, path)));
					if !readable && is_imported(&node) {
						let context = Context {
							place: "imports",
							option: None,
							file,
							source: &source,
							depth: 0,
						};
						self.unread_import(&node, &context);
					}
				}
				Kind::NODE_ATTRPATH_VALUE => {
					let Some((path, value)) = option(&node) else {
						continue;
					};
					let place = path.join(".");
					let from_module = module_option(&node).map(|path| path.join("."));
					let context = Context {
						place: &place,
						option: from_module.as_deref(),
						file,
						source: &source,
						depth: 0,
					};
					let imports = path.last().is_some_and(|last| last == "imports");
					if imports || path == ["modules"] {
						self.imports(&value, &context);
						continue;
					}
					match role(&path, flake) {
						Some(role) => self.expression(&value, role, &[], &context),
						None => self.enabled(&path, &value, &context),
					}
				}
				_ => {}
			}
		}
		paths
	}

	/// Names what `node`, a list of modules, has besides literal paths, which
	/// are read, and modules that are written out in it.
	fn imports(&mut self, node: &SyntaxNode, context: &Context<'_>) {
		/// Names can stand for each other.
		const MAX_DEPTH: usize = 40;
		if context.depth == MAX_DEPTH {
			return self.unread_import(node, context);
		}
		let context = &Context {
			depth: context.depth + 1,
			..context.clone()
		};
		let is_path =
			|node: &SyntaxNode| matches!(node.kind(), Kind::NODE_PATH_REL | Kind::NODE_PATH_ABS);
		match node.kind() {
			Kind::NODE_LIST => {
				for item in node.children() {
					self.imports(&item, context);
				}
			}
			Kind::NODE_BIN_OP if operator(node) == Some(Kind::TOKEN_CONCAT) => {
				for side in node.children() {
					self.imports(&side, context);
				}
			}
			Kind::NODE_PAREN | Kind::NODE_WITH | Kind::NODE_LET_IN => {
				if let Some(body) = node.children().last() {
					self.imports(&body, context);
				}
			}
			Kind::NODE_ATTR_SET | Kind::NODE_LAMBDA => {}
			_ if is_path(node) => {}
			// A function that is given a path or a module, such as `import`.
			Kind::NODE_APPLY if node.descendants().any(|part| is_path(&part)) => {}
			Kind::NODE_IDENT => match bound(node, &node.to_string()) {
				Bound::To(value) => self.imports(&value, context),
				_ => self.unread_import(node, context),
			},
			// The modules of NixOS itself.
			_ if ["modulesPath", "<nixpkgs"]
				.iter()
				.any(|own| node.to_string().contains(own)) => {}
			_ => self.unread_import(node, context),
		}
	}

	/// [`Self::unread`], once for each line.
	fn unread_import(&mut self, node: &SyntaxNode, context: &Context<'_>) {
		let at = Some(line(node, context.source));
		let mut unread = self.found.unread.iter();
		if !unread.any(|unread| unread.file == context.file && unread.line == at) {
			self.unread(node, context);
		}
	}

	fn name(&mut self, node: &SyntaxNode, attr: String, from_pkgs: bool, context: &Context<'_>) {
		let line = line(node, context.source);
		let known = self.found.named.iter().any(|named| {
			named.attr == attr
				&& named.from_pkgs == from_pkgs
				&& named.line == line
				&& named.file == context.file
				&& named.place == context.place
				&& named.option.as_deref() == context.option
		});
		if !known {
			self.found.named.push(Named {
				attr,
				place: context.place.to_owned(),
				file: context.file.to_path_buf(),
				line,
				from_pkgs,
				option: context.option.map(str::to_owned),
			});
		}
	}

	fn unread(&mut self, node: &SyntaxNode, context: &Context<'_>) {
		let text = node.to_string();
		let first = text.lines().next().unwrap_or_default();
		let mut shown: String = first.chars().take(60).collect();
		if shown.len() < text.len() {
			shown.push_str("...");
		}
		let words = node
			.descendants_with_tokens()
			.filter_map(|part| part.into_token())
			.filter(|token| matches!(token.kind(), Kind::TOKEN_IDENT | Kind::TOKEN_STRING_CONTENT))
			.map(|token| token.text().to_owned())
			.collect();
		let unread = Unread {
			place: Some(context.place.to_owned()),
			text: shown,
			file: context.file.to_path_buf(),
			line: Some(line(node, context.source)),
			words,
		};
		if !self.found.unread.contains(&unread) {
			self.found.unread.push(unread);
		}
	}

	/// `node` is part of a package that was named, such as its script or its
	/// changes. It is unread if it can bring in other packages.
	fn aside(&mut self, node: &SyntaxNode, context: &Context<'_>) {
		let brings = node.descendants().any(|part| {
			let is_name = part.kind() == Kind::NODE_IDENT
				&& part.parent().is_some_and(|above| {
					!matches!(
						above.kind(),
						Kind::NODE_ATTRPATH
							| Kind::NODE_IDENT_PARAM
							| Kind::NODE_PAT_ENTRY
							| Kind::NODE_PAT_BIND
							| Kind::NODE_INHERIT
					)
				});
			let name = part.to_string();
			is_name
				&& (name == "pkgs"
					|| match bound(&part, &name) {
						Bound::To(_) | Bound::From(_) => true,
						Bound::Argument => false,
						Bound::No => {
							!matches!(name.as_str(), "true" | "false" | "null" | "builtins")
								&& !scopes_of(&part).is_empty()
						}
					})
		});
		if brings {
			self.unread(node, context);
		}
	}

	/// `programs.NAME.enable` and the like, whose module usually adds a
	/// package of that name.
	fn enabled(&mut self, path: &[String], value: &SyntaxNode, context: &Context<'_>) {
		let [.., name, last] = path else { return };
		if last != "enable" || value.to_string() == "false" {
			return;
		}
		let line = line(value, context.source);
		self.found.modules.push(Unread {
			place: None,
			text: format!("{} turns on a module", context.place),
			file: context.file.to_path_buf(),
			line: Some(line),
			words: BTreeSet::from([name.clone()]),
		});
	}

	/// Reads `node`. `scopes` are what `with` brought into it, innermost last.
	fn expression(
		&mut self,
		node: &SyntaxNode,
		role: Role,
		scopes: &[String],
		context: &Context<'_>,
	) {
		/// Names can stand for each other.
		const MAX_DEPTH: usize = 40;
		if context.depth == MAX_DEPTH {
			return self.unread(node, context);
		}
		let context = &Context {
			depth: context.depth + 1,
			..context.clone()
		};
		let children: Vec<SyntaxNode> = node.children().collect();
		match (node.kind(), children.as_slice()) {
			(Kind::NODE_PAREN, [inner]) => self.expression(inner, role, scopes, context),
			(Kind::NODE_LIST, items) if role == Role::List => {
				for item in items {
					self.expression(item, Role::Package, scopes, context);
				}
			}
			(Kind::NODE_WITH, [namespace, body]) => {
				let mut scopes = scopes.to_vec();
				scopes.push(namespace.to_string());
				self.expression(body, role, &scopes, context);
			}
			(Kind::NODE_LET_IN, [.., body]) => self.expression(body, role, scopes, context),
			(Kind::NODE_IF_ELSE, [_, one, other]) => {
				self.expression(one, role, scopes, context);
				self.expression(other, role, scopes, context);
			}
			(Kind::NODE_BIN_OP, [one, other])
				if role == Role::List && operator(node) == Some(Kind::TOKEN_CONCAT) =>
			{
				self.expression(one, role, scopes, context);
				self.expression(other, role, scopes, context);
			}
			(Kind::NODE_IDENT, _) => self.ident(node, role, scopes, context),
			(Kind::NODE_SELECT, _) => self.select(node, role, scopes, context),
			(Kind::NODE_APPLY, _) => self.apply(node, role, scopes, context),
			(Kind::NODE_LITERAL, _) => {}
			_ => self.unread(node, context),
		}
	}

	fn ident(&mut self, node: &SyntaxNode, role: Role, scopes: &[String], context: &Context<'_>) {
		let name = node.to_string();
		if name == "null" {
			return;
		}
		// A name that is bound wins over one from `with`.
		match bound(node, &name) {
			Bound::To(value) => {
				let key = (
					context.file.to_path_buf(),
					usize::from(value.text_range().start()),
					context.place.to_owned(),
				);
				if self.read.insert(key) {
					let scopes = scopes_of(&value);
					self.expression(&value, role, &scopes, context);
				}
			}
			Bound::From(namespace) if role == Role::Package => {
				let from_pkgs = package_set(&namespace);
				self.name(node, below(&namespace, &name), from_pkgs, context);
			}
			Bound::No if role == Role::Package && !scopes.is_empty() => {
				let set = scopes.iter().rev().find(|scope| package_set(scope));
				let attr = set.map_or_else(|| name.clone(), |scope| below(scope, &name));
				self.name(node, attr, set.is_some(), context);
			}
			_ => self.unread(node, context),
		}
	}

	fn select(&mut self, node: &SyntaxNode, role: Role, scopes: &[String], context: &Context<'_>) {
		let text = node.to_string();
		if let Some((input, package)) = flake_package_token(&text)
			&& role == Role::Package
		{
			let name = if package == "default" { input } else { package };
			return self.name(node, unquote(&name), false, context);
		}
		let Some((base, path)) = selected(node) else {
			return self.unread(node, context);
		};
		if role == Role::List {
			return self.unread(node, context);
		}
		if base.kind() != Kind::NODE_IDENT {
			// `(pkgs.a.override { }).dev`.
			return if path.iter().all(|part| is_output(part)) {
				self.expression(&base, role, scopes, context)
			} else {
				self.unread(node, context)
			};
		}
		let base = base.to_string();
		let mut path = path;
		while path.len() > 1 && path.last().is_some_and(|part| is_output(part)) {
			path.pop();
		}
		let mut from_pkgs = base == "pkgs";
		let attr = if from_pkgs {
			path.join(".")
		} else if scopes.is_empty() || matches!(base.as_str(), "config" | "inputs" | "self") {
			// Such as `unstable.a`: the attribute has the name.
			path.pop().unwrap_or_default()
		} else {
			from_pkgs = scopes.iter().any(|scope| scope == "pkgs");
			format!("{base}.{}", path.join("."))
		};
		self.name(node, attr, from_pkgs, context);
	}

	fn apply(&mut self, node: &SyntaxNode, role: Role, scopes: &[String], context: &Context<'_>) {
		let mut function = node.clone();
		let mut arguments = Vec::new();
		while function.kind() == Kind::NODE_APPLY {
			let mut parts = function.children();
			let (Some(head), Some(argument)) = (parts.next(), parts.next()) else {
				return self.unread(node, context);
			};
			arguments.push(argument);
			function = head;
			while function.kind() == Kind::NODE_PAREN {
				match function.children().next() {
					Some(inner) => function = inner,
					None => return self.unread(node, context),
				}
			}
		}
		// The last one comes first.
		let Some(last) = arguments.first().cloned() else {
			return self.unread(node, context);
		};
		let count = arguments.len();
		let selected = selected(&function);
		let name = selected
			.as_ref()
			.and_then(|(_, path)| path.last().cloned())
			.unwrap_or_else(|| function.to_string());
		match (name.as_str(), role, count) {
			("optionals", Role::List, 2)
			| ("mkBefore" | "mkAfter" | "mkForce" | "mkDefault" | "unique", Role::List, 1)
			| ("mkIf" | "mkOrder" | "mkOverride", Role::List, 2) => {
				self.expression(&last, role, scopes, context);
			}
			("optional", Role::List, 2) => {
				self.expression(&last, Role::Package, scopes, context);
			}
			("mkMerge" | "concatLists" | "flatten", Role::List, 1)
				if last.kind() == Kind::NODE_LIST =>
			{
				for item in last.children() {
					let role = match (name.as_str(), item.kind()) {
						("flatten", Kind::NODE_LIST) => Role::List,
						("flatten", _) => Role::Package,
						_ => Role::List,
					};
					self.expression(&item, role, scopes, context);
				}
			}
			("attrValues", Role::List, 1) if last.kind() == Kind::NODE_ATTR_SET => {
				self.values(&last, scopes, context);
			}
			("import", Role::List, _) => self.imported(node, &arguments, context),
			("hiPrio" | "lowPrio" | "getBin" | "getDev" | "getLib", Role::Package, 1)
			| ("setPrio", Role::Package, 2) => self.expression(&last, role, scopes, context),
			("override" | "overrideAttrs" | "overrideDerivation", Role::Package, 1) => {
				self.aside(&last, context);
				let base = function.children().next();
				match (base, selected) {
					(Some(base), Some((_, path))) if path.len() == 1 => {
						self.expression(&base, role, scopes, context);
					}
					(_, Some((base, mut path))) if base.kind() == Kind::NODE_IDENT => {
						path.pop();
						let from_pkgs = base.to_string() == "pkgs";
						let attr = if from_pkgs {
							path.join(".")
						} else {
							path.last().cloned().unwrap_or_default()
						};
						self.name(node, attr, from_pkgs, context);
					}
					_ => self.unread(node, context),
				}
			}
			("writeShellScriptBin" | "writeScriptBin", Role::Package, 2) => {
				match literal(&arguments[1]) {
					Some(name) => {
						self.name(node, name, false, context);
						self.aside(&last, context);
					}
					None => self.unread(node, context),
				}
			}
			_ => self.unread(node, context),
		}
	}

	/// The values of `{ inherit (pkgs) a b; c = pkgs.d; }`.
	fn values(&mut self, set: &SyntaxNode, scopes: &[String], context: &Context<'_>) {
		for part in set.children() {
			match part.kind() {
				Kind::NODE_INHERIT => {
					let from = part
						.children()
						.find(|child| child.kind() == Kind::NODE_INHERIT_FROM)
						.and_then(|from| from.children().next())
						.map(|from| from.to_string());
					for name in part.children() {
						if name.kind() == Kind::NODE_INHERIT_FROM {
							continue;
						}
						match &from {
							Some(from) => {
								let attr = below(from, &unquote(&name.to_string()));
								self.name(&name, attr, package_set(from), context);
							}
							None => self.ident(&name, Role::Package, scopes, context),
						}
					}
				}
				Kind::NODE_ATTRPATH_VALUE => match part.children().last() {
					Some(value) => self.expression(&value, Role::Package, scopes, context),
					None => self.unread(&part, context),
				},
				_ => self.unread(&part, context),
			}
		}
	}

	/// The list in a file: `import ./packages.nix { inherit pkgs; }`.
	fn imported(&mut self, node: &SyntaxNode, arguments: &[SyntaxNode], context: &Context<'_>) {
		let directory = context.file.parent().unwrap_or(Path::new("/"));
		let file = arguments
			.last()
			.and_then(|path| literal_path(path, directory))
			.map(|path| {
				if path.is_dir() {
					path.join("default.nix")
				} else {
					path
				}
			});
		let Some((file, source)) = file
			.and_then(|file| Some((fs::read_to_string(&file).ok()?, file)).map(|(s, f)| (f, s)))
		else {
			return self.unread(node, context);
		};
		let parsed = rnix::Root::parse(&source);
		let mut body = parsed.syntax().children().next();
		while let Some(function) = body
			.as_ref()
			.filter(|body| body.kind() == Kind::NODE_LAMBDA)
		{
			body = function.children().last();
		}
		match body {
			Some(body) if parsed.errors().is_empty() => {
				let context = Context {
					file: &file,
					source: &source,
					..context.clone()
				};
				self.expression(&body, Role::List, &[], &context);
			}
			_ => self.unread(node, context),
		}
	}
}

/// Whether something is added to the path at `node` during the evaluation.
fn is_computed(node: &SyntaxNode) -> bool {
	let above = node
		.ancestors()
		.skip(1)
		.find(|above| above.kind() != Kind::NODE_PAREN);
	node.to_string().contains("${")
		|| above.is_some_and(|above| {
			above.kind() == Kind::NODE_BIN_OP && operator(&above) == Some(Kind::TOKEN_ADD)
		})
}

/// Whether `node`, for the directory `path`, is the value of an option that is
/// not about modules, such as one that puts the directory somewhere.
fn is_installed(node: &SyntaxNode, path: &Path) -> bool {
	let is_value = node.parent().is_some_and(|binding| {
		binding.kind() == Kind::NODE_ATTRPATH_VALUE
			&& binding
				.parent()
				.is_some_and(|set| set.kind() == Kind::NODE_ATTR_SET)
	});
	is_value && path.is_dir() && !path.join("default.nix").exists() && !is_imported(node)
}

/// Whether the path at `node` is one that is imported, and not a source or a
/// file that is installed.
fn is_imported(node: &SyntaxNode) -> bool {
	node.ancestors().skip(1).any(|above| match above.kind() {
		Kind::NODE_ATTRPATH_VALUE => above.children().next().is_some_and(|path| {
			let last = path.children().last();
			last.is_some_and(|last| matches!(last.to_string().as_str(), "imports" | "modules"))
		}),
		Kind::NODE_APPLY => above
			.children()
			.next()
			.is_some_and(|function| function.to_string().ends_with("import")),
		_ => false,
	})
}

/// The path of the option that `node` binds, with the sets around it, and its
/// value. `None` for a name that is computed.
fn option(node: &SyntaxNode) -> Option<(Vec<String>, SyntaxNode)> {
	let path = |node: &SyntaxNode| -> Option<Vec<String>> {
		let path = node.children().next()?;
		path.children().map(|part| part_name(&part)).collect()
	};
	let value = node.children().nth(1)?;
	let mut full = path(node)?;
	let mut at = node.clone();
	loop {
		let set = at
			.parent()
			.filter(|set| set.kind() == Kind::NODE_ATTR_SET)?;
		// `lib.mkIf x { ... }` has options in it too.
		let mut around = set.parent();
		while let Some(node) = around
			.clone()
			.filter(|node| matches!(node.kind(), Kind::NODE_PAREN | Kind::NODE_APPLY))
		{
			if node.kind() == Kind::NODE_APPLY {
				let function = node.children().next()?.to_string();
				if !["mkIf", "mkMerge", "mkDefault", "mkForce"]
					.iter()
					.any(|known| function.contains(known))
				{
					return Some((full, value));
				}
			}
			around = node.parent();
		}
		match around.filter(|node| node.kind() == Kind::NODE_ATTRPATH_VALUE) {
			Some(outer) => {
				let mut longer = path(&outer)?;
				longer.append(&mut full);
				full = longer;
				at = outer;
			}
			None => return Some((full, value)),
		}
	}
}

/// The path of the option that `node` binds, from the module that the file is.
/// A module that is written out in `imports` is a part of that one. `None` when
/// a function gets the set, or a `let` binds it.
fn module_option(node: &SyntaxNode) -> Option<Vec<String>> {
	let mut full: Vec<String> = Vec::new();
	let mut at = node.clone();
	loop {
		let path = at.children().next()?;
		let mut longer: Vec<String> = path
			.children()
			.map(|part| part_name(&part))
			.collect::<Option<_>>()?;
		if !full.is_empty() && longer.last().is_some_and(|last| last == "imports") {
			longer.pop();
		}
		longer.append(&mut full);
		full = longer;
		let set = at
			.parent()
			.filter(|set| set.kind() == Kind::NODE_ATTR_SET)?;
		let mut around = set.parent();
		at = loop {
			let Some(above) = around else {
				return Some(full);
			};
			match above.kind() {
				Kind::NODE_ATTRPATH_VALUE => break above,
				Kind::NODE_APPLY => {
					let mut function = above.clone();
					while function.kind() == Kind::NODE_APPLY {
						function = function.children().next()?;
					}
					let function = function.to_string();
					let known = [
						"mkIf",
						"mkMerge",
						"mkDefault",
						"mkForce",
						"mkBefore",
						"mkAfter",
						"mkOverride",
						"optional",
						"optionals",
						"optionalAttrs",
						"flatten",
					];
					if !known.contains(&function.rsplit('.').next()?) {
						return None;
					}
				}
				_ => {}
			}
			around = above.parent();
		};
	}
}

/// What the value of the option `path` is, if packages.
fn role(path: &[String], flake: bool) -> Option<Role> {
	let last = path.last()?;
	if flake
		&& (path.len() == 1 && last != "systemPackages"
			|| path[0] == "outputs"
			|| path[0] == "packages")
	{
		return None;
	}
	if last == "package" && path.len() > 1 {
		return Some(Role::Package);
	}
	let lower = last.to_ascii_lowercase();
	// `excludePackages` and the like are those that are left out.
	let list = ["ackages", "ortals", "hemes"]
		.iter()
		.any(|end| last.ends_with(end))
		&& !lower.contains("exclude")
		&& !lower.contains("disable");
	list.then_some(Role::List)
}

fn part_name(part: &SyntaxNode) -> Option<String> {
	match part.kind() {
		Kind::NODE_IDENT => Some(part.to_string()),
		Kind::NODE_STRING => literal(part),
		_ => None,
	}
}

/// The text of a string without an interpolation.
fn literal(node: &SyntaxNode) -> Option<String> {
	(node.kind() == Kind::NODE_STRING && node.children().next().is_none())
		.then(|| unquote(&node.to_string()))
}

fn operator(node: &SyntaxNode) -> Option<Kind> {
	node.children_with_tokens()
		.filter_map(|part| part.into_token())
		.map(|token| token.kind())
		.find(|kind| !matches!(kind, Kind::TOKEN_WHITESPACE | Kind::TOKEN_COMMENT))
}

/// The base and the attributes of `base.a.b`, when none is computed and there
/// is no `or`.
fn selected(node: &SyntaxNode) -> Option<(SyntaxNode, Vec<String>)> {
	(node.kind() == Kind::NODE_SELECT).then_some(())?;
	let mut parts = node.children();
	let (base, path) = (parts.next()?, parts.next()?);
	if parts.next().is_some() {
		return None;
	}
	let path: Option<Vec<String>> = path.children().map(|part| part_name(&part)).collect();
	Some((base, path?))
}

fn is_output(name: &str) -> bool {
	matches!(
		name,
		"out" | "bin" | "dev" | "lib" | "man" | "doc" | "info" | "devdoc" | "terminfo"
	)
}

fn package_set(scope: &str) -> bool {
	scope == "pkgs" || scope.starts_with("pkgs.")
}

/// The attribute `name` of `scope`, below `pkgs`.
fn below(scope: &str, name: &str) -> String {
	scope
		.strip_prefix("pkgs.")
		.map_or_else(|| name.to_owned(), |set| format!("{set}.{name}"))
}

/// What a name stands for in its file.
enum Bound {
	To(SyntaxNode),
	/// Inherited from this.
	From(String),
	/// An argument of a function, whatever it is given.
	Argument,
	No,
}

fn bound(node: &SyntaxNode, name: &str) -> Bound {
	for above in node.ancestors().skip(1) {
		let binds = match above.kind() {
			Kind::NODE_LET_IN => true,
			Kind::NODE_ATTR_SET => above
				.children_with_tokens()
				.any(|part| part.kind() == Kind::TOKEN_REC),
			Kind::NODE_LAMBDA => {
				let arguments = above.children().next();
				let takes = arguments.is_some_and(|arguments| {
					arguments.descendants().any(|part| {
						part.kind() == Kind::NODE_IDENT
							&& part.to_string() == name
							// Not one in a default value.
							&& part.parent().is_some_and(|parent| {
								parent.kind() != Kind::NODE_PAT_ENTRY
									|| parent.children().next().as_ref() == Some(&part)
							})
					})
				});
				if takes {
					return Bound::Argument;
				}
				false
			}
			_ => false,
		};
		if !binds {
			continue;
		}
		for part in above.children() {
			match part.kind() {
				Kind::NODE_ATTRPATH_VALUE => {
					let mut children = part.children();
					let is_it = children.next().is_some_and(|path| {
						let path: Vec<_> = path.children().map(|part| part_name(&part)).collect();
						path == [Some(name.to_owned())]
					});
					if is_it && let Some(value) = children.next() {
						return Bound::To(value);
					}
				}
				Kind::NODE_INHERIT => {
					let mut from = None;
					for child in part.children() {
						if child.kind() == Kind::NODE_INHERIT_FROM {
							from = child.children().next();
						} else if part_name(&child).as_deref() == Some(name) {
							match from {
								Some(from) => return Bound::From(from.to_string()),
								// It is the one further out.
								None => break,
							}
						}
					}
				}
				_ => {}
			}
		}
	}
	Bound::No
}

/// What every `with` around `node` brings, innermost last.
fn scopes_of(node: &SyntaxNode) -> Vec<String> {
	let mut scopes: Vec<String> = node
		.ancestors()
		.skip(1)
		.filter(|above| above.kind() == Kind::NODE_WITH)
		.filter_map(|with| Some(with.children().next()?.to_string()))
		.collect();
	scopes.reverse();
	scopes
}

fn line(node: &SyntaxNode, source: &str) -> usize {
	let start = usize::from(node.text_range().start());
	source[..start].matches('\n').count() + 1
}

/// `unread` in words, for a list of what was not checked: those that mention
/// one of `names` first, and not more than a few.
#[must_use]
pub fn describe(unread: &[Unread], names: &BTreeSet<String>) -> Vec<String> {
	const SHOWN: usize = 6;
	let (mentions, others): (Vec<&Unread>, Vec<&Unread>) =
		unread.iter().partition(|unread| unread.mentions(names));
	let mut lines: Vec<String> = mentions
		.iter()
		.take(SHOWN)
		.map(|unread| format!("{}, which has the name you asked for", unread.at()))
		.collect();
	// Those of one file go together.
	let mut files: BTreeMap<&Path, Vec<&Unread>> = BTreeMap::new();
	for unread in others {
		files.entry(&unread.file).or_default().push(unread);
	}
	let left = mentions.len().saturating_sub(SHOWN);
	let mut rest = files.values().map(Vec::len).sum::<usize>() + left;
	for unread in files.values().flatten() {
		if lines.len() >= SHOWN {
			break;
		}
		lines.push(unread.at());
		rest -= 1;
	}
	if rest > 0 {
		lines.push(format!("{rest} more like these."));
	}
	lines
}

impl Unread {
	/// Where it is and what it says.
	#[must_use]
	pub fn at(&self) -> String {
		let file = self.file.display();
		match (self.line, &self.place) {
			(Some(line), Some(place)) => {
				format!(
					"{file}:{line} was not fully read: {place} has `{}`",
					self.text
				)
			}
			(Some(line), None) => format!("{file}:{line}: {}", self.text),
			(None, _) => format!("{file} was not fully read: {}", self.text),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn read_files(files: &[(&str, &str)]) -> (Vec<(String, String, usize)>, Vec<String>) {
		let dir = tempfile::tempdir().unwrap();
		for (name, text) in files {
			let path = dir.path().join(name);
			fs::create_dir_all(path.parent().unwrap()).unwrap();
			fs::write(path, text).unwrap();
		}
		let found = read(&[dir.path().join(files[0].0)]);
		let named = found
			.named
			.into_iter()
			.map(|named| (named.attr, named.place, named.line))
			.collect();
		let unread = found.unread.into_iter().map(|unread| unread.text);
		(named, unread.collect())
	}

	#[test]
	fn plain_forms_of_a_package_are_read() {
		for value in [
			"[ pkgs.a ]",
			"[ (pkgs.a) ]",
			"[ pkgs.a.dev ]",
			"[ (pkgs.a.override { x = 1; }) ]",
			"[ (pkgs.a.overrideAttrs (_: { })) ]",
			"[ ((pkgs.a.override { }).overrideAttrs (_: { })) ]",
			"[ (lib.hiPrio pkgs.a) ]",
			"[ (pkgs.writeShellScriptBin \"a\" ''true'') ]",
			"with pkgs; [ (a) ]",
			"with pkgs; [ (a.override { }) ]",
			"[ unstable.a ]",
			"[ inputs.a.packages.${pkgs.system}.default ]",
			"[ (inputs.x.packages.x86_64-linux.a) ]",
			"builtins.attrValues { inherit (pkgs) a; }",
			"lib.attrValues { b = pkgs.a; }",
			"[ ] ++ lib.optionals x [ pkgs.a ]",
			"lib.optional x pkgs.a",
			"lib.mkIf x (lib.mkBefore [ pkgs.a ])",
			"lib.mkMerge [ [ pkgs.a ] ]",
			"if x then [ pkgs.a ] else [ ]",
			"let mine = with pkgs; [ a ]; in mine",
			"outer",
			"[ one ]",
			"[ inherited ]",
		] {
			let text = format!(
				"{{ pkgs, lib, x, unstable, inputs, ... }}:\nlet outer = [ one ]; one = pkgs.a; inherited = same; same = pkgs.a; in {{\n\thome.packages = {value};\n}}\n"
			);
			let (named, unread) = read_files(&[("home.nix", &text)]);
			assert_eq!(unread, [""; 0], "{value}");
			assert!(!named.is_empty(), "{value}");
			for (attr, place, _) in named {
				assert_eq!(
					(attr.as_str(), place.as_str()),
					("a", "home.packages"),
					"{value}"
				);
			}
		}
	}

	#[test]
	fn packages_inside_a_named_package_are_unread() {
		for value in [
			"[ (pkgs.writeShellScriptBin \"x\" \"${pkgs.orphan}/bin/orphan\") ]",
			"with pkgs; [ (writeShellScriptBin \"x\" ''${orphan}/bin/orphan'') ]",
			"[ (pkgs.x.override { a = pkgs.orphan; }) ]",
			"with pkgs; [ (x.overrideAttrs (old: { buildInputs = old.buildInputs ++ [ orphan ]; })) ]",
		] {
			let dir = tempfile::tempdir().unwrap();
			let home = dir.path().join("home.nix");
			fs::write(
				&home,
				format!("{{ pkgs, ... }}: {{ home.packages = {value}; }}"),
			)
			.unwrap();
			let found = read(&[home]);
			assert_eq!(found.named.len(), 1, "{value}");
			let orphan = BTreeSet::from(["orphan".to_owned()]);
			assert!(
				found.unread.iter().any(|unread| unread.mentions(&orphan)),
				"{value}"
			);
		}
	}

	#[test]
	fn what_cannot_be_read_is_named() {
		for value in [
			"[ (pkgs.python3.withPackages (ps: [ ps.a ])) ]",
			"map (name: pkgs.${name}) [ \"a\" ]",
			"import ./gone.nix pkgs",
			"config.my.packages",
			"extra",
			"[ (pkgs.callPackage ./a.nix { }) ]",
			"loop",
		] {
			let text = format!(
				"{{ pkgs, extra, config, ... }}: let loop = loop ++ [ given ]; given = extra; in {{ home.packages = {value}; }}"
			);
			let (named, unread) = read_files(&[("home.nix", &text)]);
			assert!(named.is_empty(), "{value}: {named:?}");
			assert_eq!(unread.len(), 1, "{value}: {unread:?}");
		}
	}

	#[test]
	fn the_name_of_an_unread_part_is_found_in_it() {
		let dir = tempfile::tempdir().unwrap();
		let home = dir.path().join("home.nix");
		let text = "{ pkgs, ... }: {\n\thome.packages = [ (pkgs.python3.withPackages (ps: [ ps.black ])) ];\n\tprograms.git.enable = true;\n\tprograms.fish.enable = false;\n}";
		fs::write(&home, text).unwrap();
		let found = read(&[home]);
		let lines = |name: &str| {
			let name = BTreeSet::from([name.to_owned()]);
			let mut lines = describe(&found.unread, &name);
			let modules = found.modules.iter().filter(|module| module.mentions(&name));
			lines.extend(modules.map(Unread::at));
			lines
		};
		assert!(
			lines("black")[0].contains("home.nix:2"),
			"{:?}",
			lines("black")
		);
		assert!(lines("black")[0].contains("the name you asked for"));
		assert!(
			lines("git")[1].contains("programs.git.enable turns on a module"),
			"{:?}",
			lines("git")
		);
		assert_eq!(lines("fish").len(), 1);
	}

	#[test]
	fn a_directory_that_is_too_large_is_said_to_be_read_in_part() {
		let dir = tempfile::tempdir().unwrap();
		for name in 0..MAX_ENTRIES {
			fs::write(dir.path().join(name.to_string()), "").unwrap();
		}
		assert!(files_at(dir.path()).is_some_and(|(_, all)| all));
		fs::write(dir.path().join("one.nix"), "{ }").unwrap();
		assert!(files_at(dir.path()).is_some_and(|(_, all)| !all));
		assert_eq!(read(&[dir.path().to_path_buf()]).unread.len(), 1);
	}

	#[test]
	fn one_output_of_a_flake_is_told_from_the_others() {
		let dir = tempfile::tempdir().unwrap();
		let write = |name: &str, text: &str| fs::write(dir.path().join(name), text).unwrap();
		for name in ["main", "a", "common", "b", "picked", "other"] {
			write(
				&format!("{name}.nix"),
				&format!("{{ environment.systemPackages = f \"{name}\"; }}"),
			);
		}
		for outputs in [
			"{ nixosConfigurations.a = mk [ ./a.nix ]; nixosConfigurations.b = mk [ ./b.nix hosts.x ]; }",
			"{ nixosConfigurations = { a = mk [ ./a.nix ]; b = mk [ ./b.nix ]; }; }",
			"parts { flake.nixosConfigurations = { a = mk [ ./a.nix hosts.x ]; b = mk [ ./b.nix ]; }; }",
		] {
			write(
				"flake.nix",
				&format!(
					"{{ outputs = {{ self, parts }}: let shared = [ ./common.nix ]; hosts = {{ x = ./picked.nix; }}; mk = modules: build {{ modules = shared ++ modules; }}; unused = ./other.nix; in {outputs}; }}"
				),
			);
			let flake = dir.path().join("flake.nix");
			let main = dir.path().join("main.nix");
			let found = read_output(&flake, "nixosConfigurations", "a", &main);
			let mut files: Vec<_> = found
				.unread
				.iter()
				.filter(|unread| unread.file != resolved(&flake))
				.map(|unread| unread.text.as_str())
				.collect();
			files.sort_unstable();
			assert_eq!(
				files,
				["f \"a\"", "f \"common\"", "f \"main\""],
				"{outputs}"
			);
		}
	}

	#[test]
	fn files_given_by_a_path_are_read() {
		let (named, unread) = read_files(&[
			(
				"flake.nix",
				"{ outputs = { self }: { packages.x = [ no ]; nixosConfigurations.h = f { modules = [ ./host { environment.systemPackages = [ pkgs.inline ]; } ]; }; }; }",
			),
			(
				"host/default.nix",
				"{ imports = [ ../parts/a.nix ./gone.nix ]; users.users.me.packages = import ./list.nix { inherit pkgs; }; }",
			),
			("host/list.nix", "{ pkgs }: with pkgs; [\n\tlisted\n]"),
			(
				"parts/a.nix",
				"{ pkgs, ... }: { config = lib.mkIf true { fonts = { packages = [ pkgs.font ]; }; }; }",
			),
		]);
		let named: Vec<_> = named
			.iter()
			.map(|(attr, place, line)| (attr.as_str(), place.as_str(), *line))
			.collect();
		assert_eq!(
			named,
			[
				("inline", "environment.systemPackages", 1),
				("listed", "users.users.me.packages", 2),
				("font", "config.fonts.packages", 1),
			]
		);
		assert_eq!(unread, ["./gone.nix"]);
		for (imports, wanted) in [
			("[ ./${name}.nix ]", 1),
			("[ (./. + \"/${name}.nix\") ]", 1),
			("map (name: ./all + \"/${name}\") names", 1),
			("map (name: dir + \"/${name}\") names", 1),
			("[ inputs.other.homeModules.default ] ++ extra", 1),
			(
				"[ (modulesPath + \"/x.nix\") <nixpkgs/nixos/x.nix> { a = 1; } (_: { }) ]",
				0,
			),
			("[ (import ./all/a.nix { }) ]", 0),
			("lib.optional true ./all/a.nix", 0),
			("mine", 0),
		] {
			let text = format!(
				"{{ inputs, ... }}: let mine = [ ./all/a.nix ]; in {{ imports = {imports}; }}"
			);
			let (named, unread) = read_files(&[
				("home.nix", &text),
				("all/a.nix", "{ home.packages = [ pkgs.a ]; }"),
			]);
			assert_eq!(unread.len(), wanted, "{imports}: {unread:?}");
			assert_eq!(named.len(), 1, "{imports}: {named:?}");
		}
		// What is only put somewhere is no part of the configuration.
		let (named, unread) = read_files(&[
			("home.nix", "{ home.file.x.source = ./files; }"),
			("files/a.nix", "{ home.packages = [ pkgs.a ]; }"),
		]);
		assert_eq!((named.len(), unread.len()), (0, 0));
		let (named, unread) = read_files(&[
			("home.nix", "{ imports = [ (import-tree ./all) ]; }"),
			(
				"all/a/b/c/d/e/f/g/h.nix",
				"{ home.packages = [ pkgs.deep ]; }",
			),
		]);
		assert_eq!((named.len(), unread.len()), (1, 0), "{unread:?}");
		let (_, unread) = read_files(&[("home.nix", "{ home.packages = [")]);
		assert_eq!(unread, ["it has a syntax error"]);
	}
}
