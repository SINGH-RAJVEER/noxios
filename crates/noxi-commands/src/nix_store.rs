//! `nix-store`, following CppNix 2.35.2's `src/nix/nix-store/nix-store.cc`.
//!
//! Supported operations: `--realise` (with `--dry-run` and
//! `--ignore-unknown`) and `--query` with `--outputs`, `--requisites`
//! (`--include-outputs`), `--references`, `--referrers`,
//! `--referrers-closure`, `--deriver`, `--valid-derivers`, `--binding`,
//! `--hash`, `--size` and `--tree`, plus `--use-output` and `--force-realise`.
//! Maintenance: `--gc` with live/dead/root listings and `--max-freed`,
//! `--delete`, `--query --roots`, and `--optimise`/`--optimize`, locally
//! or through the owning daemon.
//! General flags: `--add-root`, `--indirect`, `--no-output`,
//! `--no-gc-warning`, `--stdin` and settings flags. Other operations fail
//! explicitly.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nix_compat::nixbase32;
use nix_compat::nixcpp::settings::Settings;
use nix_compat::store_path::StorePath;
use noxi_store::gc::{GcAction, GcOptions, render_size};
use noxi_store::{BuildMode, DerivedPath, Store};

use crate::cli::{Failure, print_setting_warnings};
use crate::paths::{print_missing, topo_sort};
use crate::store;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
	Init,
	Realise,
	Query,
	Gc,
	Delete,
	Optimise,
	Verify,
	Serve,
	Other(crate::nix_store_ops::Op),
}

/// State of one `nix-store` invocation.
struct NixStore<'a> {
	store: &'a dyn Store,
	gc_root: Option<PathBuf>,
	root_nr: Cell<usize>,
	no_output: bool,
	gc_warning: bool,
	warned: Cell<bool>,
	cwd: PathBuf,
}

/// Run `nix-store` with the arguments after the program name.
pub fn main(mut settings: Settings, args: Vec<String>) -> Result<ExitCode, Failure> {
	let mut op = None;
	let mut op_flags = Vec::new();
	let mut op_args = Vec::new();
	let mut gc_root = None;
	let mut no_output = false;
	let mut gc_warning = true;
	let mut read_stdin = false;
	let mut store_uri = None;
	let cwd = std::env::current_dir()?;

	let mut args = crate::cli::ArgStream::new(args);
	while let Some(arg) = args.next_arg() {
		if let Some(result) = crate::cli::apply_common_flag(&arg, &mut args, &mut settings) {
			result?;
			continue;
		}
		let previous = op;
		match arg.as_str() {
			"--init" => op = Some(Operation::Init),
			"--version" => {
				println!("nix-store (Nix) 2.35.2");
				return Ok(ExitCode::SUCCESS);
			}
			"--realise" | "--realize" | "-r" => op = Some(Operation::Realise),
			"--query" | "-q" => op = Some(Operation::Query),
			"--gc" => op = Some(Operation::Gc),
			"--delete" => op = Some(Operation::Delete),
			"--optimise" | "--optimize" => op = Some(Operation::Optimise),
			"--verify" => op = Some(Operation::Verify),
			other if crate::nix_store_ops::Op::parse(other).is_some() => {
				op = crate::nix_store_ops::Op::parse(other).map(Operation::Other);
			}
			"--help" => return Err(crate::cli::show_man_page("nix-store")),
			"--serve" => op = Some(Operation::Serve),
			"--add-root" => {
				let root = args
					.next()
					.ok_or_else(|| Failure::Usage(format!("flag '{arg}' requires 1 argument")))?;
				gc_root = Some(absolute(&cwd, Path::new(&root)));
			}
			"--stdin" => read_stdin = !io::stdin().is_terminal(),
			"--indirect" => {}
			"--no-output" => no_output = true,
			"--no-gc-warning" => gc_warning = false,
			"--" => op_args.extend(args.by_ref()),
			"--store" => {
				store_uri =
					Some(args.next().ok_or_else(|| {
						Failure::Usage(format!("flag '{arg}' requires 1 argument"))
					})?)
			}
			flag if flag.starts_with('-') && flag.len() > 1 => {
				match settings.apply_flag(flag, || args.next()) {
					Some(result) => result.map_err(|e| Failure::Usage(e.to_string()))?,
					None => {
						op_flags.push(arg.clone());
						if matches!(flag, "--max-freed" | "--max-links" | "--max-atime") {
							op_flags.extend(args.next());
						}
					}
				}
			}
			_ => op_args.push(arg),
		}
		if previous.is_some() && previous != op {
			return Err(Failure::Usage(
				"only one operation may be specified".to_owned(),
			));
		}
	}
	print_setting_warnings(&mut settings);
	let stdin_is_input = op == Some(Operation::Serve);
	if read_stdin
		&& !stdin_is_input
		&& !matches!(op, Some(Operation::Other(other)) if !other.reads_stdin_words())
	{
		for line in io::stdin().lock().lines() {
			op_args.extend(line?.split_whitespace().map(str::to_owned));
		}
	}
	let op = op.ok_or_else(|| Failure::Usage("no operation specified".to_owned()))?;

	let uri = store::store_uri(store_uri.as_deref(), &settings);
	if op == Operation::Init && (!op_flags.is_empty() || !op_args.is_empty()) {
		return Err(Failure::Usage("no arguments expected".into()));
	}
	if op == Operation::Serve {
		crate::serve::run(&op_flags, &op_args, &uri, &settings)?;
		return Ok(ExitCode::SUCCESS);
	}
	if let Operation::Other(other) = op {
		return crate::nix_store_ops::run(other, &op_flags, &op_args, &uri, &settings, &cwd);
	}
	let opened = store::open(&uri, &settings)?
		.ok_or_else(|| Failure::Error(format!("store '{uri}' cannot hold store paths")))?;
	let command = NixStore {
		store: opened.store.as_ref(),
		gc_root,
		root_nr: Cell::new(0),
		no_output,
		gc_warning,
		warned: Cell::new(false),
		cwd,
	};
	let mut stdout = io::stdout().lock();
	match op {
		Operation::Init => {}
		Operation::Other(_) | Operation::Serve => unreachable!("dispatched above"),
		Operation::Realise => command.realise(&op_flags, &op_args, &mut stdout)?,
		Operation::Query => command.query(&op_flags, op_args, &settings, &mut stdout)?,
		Operation::Gc | Operation::Delete => {
			command.collect_garbage(op, &op_flags, &op_args, &settings, &mut stdout)?;
		}
		Operation::Optimise => {
			if !op_flags.is_empty() || !op_args.is_empty() {
				return Err(Failure::Usage("no arguments expected".into()));
			}
			command.store.optimise_store(&mut |message| {
				if nix_compat::log::log_enabled(nix_compat::log::VerbosityLevel::Info) {
					eprintln!("{message}");
				}
			})?;
		}
		Operation::Verify => {
			if !op_args.is_empty() {
				return Err(Failure::Usage("no arguments expected".into()));
			}
			let (mut check_contents, mut repair) = (false, false);
			for flag in &op_flags {
				match flag.as_str() {
					"--check-contents" => check_contents = true,
					"--repair" => repair = true,
					_ => return Err(Failure::Usage(format!("unknown flag '{flag}'"))),
				}
			}
			let errors =
				command
					.store
					.verify_store(check_contents, repair, &mut |level, message| {
						nix_compat::log::logger::log(level, message);
					})?;
			if errors {
				if nix_compat::log::log_enabled(nix_compat::log::VerbosityLevel::Warn) {
					eprintln!("warning: not all store errors were fixed");
				}
				return Ok(ExitCode::FAILURE);
			}
		}
	}
	Ok(ExitCode::SUCCESS)
}

fn absolute(cwd: &Path, path: &Path) -> PathBuf {
	let joined = cwd.join(path);
	// CppNix's `absPath` canonicalises lexically.
	let mut out = PathBuf::new();
	for component in joined.components() {
		match component {
			std::path::Component::ParentDir => {
				out.pop();
			}
			std::path::Component::CurDir => {}
			c => out.push(c),
		}
	}
	out
}

fn print(path: &StorePath) -> String {
	path.to_absolute_path()
}

/// The paths of a derivation's outputs, which must be known in advance.
fn output_paths(
	store: &dyn Store,
	drv_path: &StorePath,
) -> Result<BTreeMap<String, StorePath>, Failure> {
	let drv = store.read_build_derivation(drv_path)?.basic;
	if drv.outputs().is_deferred() {
		return Err(Failure::Usage(
			"Cannot use output path of floating content-addressing derivation until we know what it is (e.g. by building it)".to_owned(),
		));
	}
	Ok(drv
		.outputs()
		.iter()
		.map(|(name, path)| (name.to_string(), path.clone()))
		.collect())
}

impl NixStore<'_> {
	fn collect_garbage(
		&self,
		op: Operation,
		flags: &[String],
		args: &[String],
		settings: &Settings,
		stdout: &mut dyn Write,
	) -> Result<(), Failure> {
		let mut options = GcOptions::new(if op == Operation::Delete {
			GcAction::DeleteSpecific
		} else {
			GcAction::DeleteDead
		});
		options.keep_outputs = settings.get_bool("keep-outputs", false);
		options.keep_derivations = settings.get_bool("keep-derivations", true);
		let mut print_roots = false;
		let mut flags = flags.iter();
		while let Some(flag) = flags.next() {
			match (op, flag.as_str()) {
				(Operation::Delete, "--ignore-liveness") => options.ignore_liveness = true,
				(Operation::Delete, _) => {
					return Err(Failure::Usage(format!("unknown flag '{flag}'")));
				}
				(_, "--print-roots") => print_roots = true,
				(_, "--print-live") => options.action = GcAction::ReturnLive,
				(_, "--print-dead") => options.action = GcAction::ReturnDead,
				(_, "--max-freed") => {
					let value = flags
						.next()
						.ok_or_else(|| Failure::Usage(format!("'{flag}' requires an argument")))?;
					options.max_freed = crate::cli::parse_int_with_unit(value)
						.map_err(Failure::Usage)?
						.max(0) as u64;
				}
				_ => return Err(Failure::Usage(format!("bad sub-operation '{flag}' in GC"))),
			}
		}
		if op == Operation::Delete {
			options.paths = Some(
				args.iter()
					.map(|arg| self.follow_links(arg))
					.collect::<Result<_, _>>()?,
			);
		} else if !args.is_empty() {
			return Err(Failure::Usage("no arguments expected".into()));
		}
		if options.max_freed != u64::MAX
			&& (matches!(options.action, GcAction::ReturnLive | GcAction::ReturnDead)
				|| print_roots)
		{
			return Err(Failure::Usage("option --max-freed cannot be combined with --print-live, --print-dead, or --print-roots".into()));
		}
		let mut log = |message: &str| {
			if nix_compat::log::log_enabled(nix_compat::log::VerbosityLevel::Info) {
				eprintln!("{message}");
			}
		};
		if print_roots {
			let roots = self.store.find_roots(false, &mut log)?;
			let mut sorted = BTreeSet::new();
			for (path, links) in roots {
				for link in links {
					sorted.insert((link, path.clone()));
				}
			}
			for (link, path) in sorted {
				// C++ filesystem paths print quoted, escaping quotes and backslashes.
				let link = link.replace('\\', "\\\\").replace('"', "\\\"");
				writeln!(stdout, "\"{link}\" -> {}", path.to_absolute_path())?;
			}
		} else {
			// CppNix's finalizer prints the summary even if collection fails.
			let mut results = Default::default();
			let result = self
				.store
				.collect_garbage_into(&options, &mut results, &mut log);
			if matches!(options.action, GcAction::ReturnLive | GcAction::ReturnDead) {
				for path in results.paths {
					writeln!(stdout, "{path}")?;
				}
			} else {
				writeln!(
					stdout,
					"{} store paths deleted, {} freed",
					results.paths.len(),
					render_size(results.bytes_freed as i64, false)
				)?;
			}
			result?;
		}
		Ok(())
	}

	fn follow_links(&self, arg: &str) -> Result<StorePath, Failure> {
		crate::paths::follow_links_to_store_path(&self.cwd, arg)
	}

	/// CppNix's `printTree`: each reference below its referrer, dependencies
	/// first, with paths already printed marked `[...]`. References are read
	/// once into `references`, since sorting each level queries them again.
	fn print_graph(
		&self,
		mut pending: BTreeSet<StorePath>,
		graphml: bool,
		out: &mut dyn Write,
	) -> Result<(), Failure> {
		const GRAPHML_HEADER: &str = concat!(
			"<?xml version='1.0' encoding='utf-8'?>\n",
			"<graphml xmlns='http://graphml.graphdrawing.org/xmlns'\n",
			"    xmlns:xsi='http://www.w3.org/2001/XMLSchema-instance'\n",
			"    xsi:schemaLocation='http://graphml.graphdrawing.org/xmlns/1.0/graphml.xsd'>\n",
			"<key id='narSize' for='node' attr.name='narSize' attr.type='long'/>",
			"<key id='name' for='node' attr.name='name' attr.type='string'/>",
			"<key id='type' for='node' attr.name='type' attr.type='string'/>",
			"<graph id='G' edgedefault='directed'>\n",
		);
		let mut colours = ["black", "red", "green", "blue", "magenta", "burlywood"]
			.into_iter()
			.cycle();
		let mut visited = BTreeSet::new();
		if graphml {
			out.write_all(GRAPHML_HEADER.as_bytes())?;
		} else {
			writeln!(out, "digraph G {{")?;
		}
		while let Some(path) = pending.pop_first() {
			if !visited.insert(path.clone()) {
				continue;
			}
			let name = path.name();
			if !graphml {
				writeln!(
					out,
					"\"{path}\" [label = \"{name}\", shape = box, style = filled, fillcolor = \"#ff0000\"];"
				)?;
			}
			let info = self.info(&path)?;
			if graphml {
				let symbolic_name = name.find('-').map_or("", |index| &name[..=index]);
				let kind = if name.ends_with(".drv") {
					"derivation"
				} else {
					"output-path"
				};
				writeln!(
					out,
					"  <node id=\"{path}\">\n    <data key=\"narSize\">{}</data>\n    <data key=\"name\">{symbolic_name}</data>\n    <data key=\"type\">{kind}</data>\n  </node>",
					info.nar_size,
				)?;
			}
			for reference in info.references {
				if reference == path {
					continue;
				}
				if graphml {
					writeln!(out, "  <edge source=\"{path}\" target=\"{reference}\"/>")?;
				} else {
					let colour = colours.next().expect("nonempty colour cycle");
					writeln!(out, "\"{reference}\" -> \"{path}\" [color = \"{colour}\"];")?;
				}
				pending.insert(reference);
			}
		}
		if graphml {
			writeln!(out, "</graph>\n</graphml>")?;
		} else {
			writeln!(out, "}}")?;
		}
		Ok(())
	}

	fn print_tree(
		&self,
		path: &StorePath,
		first_pad: &str,
		tail_pad: &str,
		done: &mut BTreeSet<StorePath>,
		references: &mut BTreeMap<StorePath, BTreeSet<StorePath>>,
		out: &mut dyn Write,
	) -> Result<(), Failure> {
		if !done.insert(path.clone()) {
			writeln!(out, "{first_pad}{} [...]", print(path))?;
			return Ok(());
		}
		writeln!(out, "{first_pad}{}", print(path))?;
		let mut lookup = |path: &StorePath| -> Result<BTreeSet<StorePath>, Failure> {
			if let Some(references) = references.get(path) {
				return Ok(references.clone());
			}
			let found = self.info(path)?.references;
			references.insert(path.clone(), found.clone());
			Ok(found)
		};
		let children = lookup(path)?;
		let sorted = crate::paths::topo_sort_by(&children, |path| {
			Ok(match lookup(path) {
				Ok(references) => references,
				Err(_) => BTreeSet::new(),
			})
		})?;
		for (n, child) in sorted.iter().rev().enumerate() {
			let last = n + 1 == sorted.len();
			self.print_tree(
				child,
				&format!("{tail_pad}{}", if last { "└───" } else { "├───" }),
				&format!("{tail_pad}{}", if last { "    " } else { "│   " }),
				done,
				references,
				out,
			)?;
		}
		Ok(())
	}

	fn gc_warning(&self) {
		if self.gc_warning && !self.warned.replace(true) {
			nix_compat::log::logger::warn(
				"you did not specify '--add-root'; the result might be removed by the garbage collector",
			);
		}
	}

	fn root_name(&self, output: Option<&str>) -> Option<PathBuf> {
		let mut name = self.gc_root.clone()?.into_os_string();
		let nr = self.root_nr.get();
		if nr > 1 {
			name.push(format!("-{nr}"));
		}
		if let Some(output) = output.filter(|o| *o != "out") {
			name.push(format!("-{output}"));
		}
		Some(PathBuf::from(name))
	}

	/// CppNix's `realisePath`: realise (if `build`) and return the output
	/// paths, or the GC roots made for them with `--add-root`.
	fn realise_path(
		&self,
		path: &StorePath,
		outputs: &BTreeSet<String>,
		build: bool,
	) -> Result<BTreeSet<PathBuf>, Failure> {
		if path.name().ends_with(".drv") {
			if build {
				self.store.build_paths(&[DerivedPath::Built {
					drv: path.clone(),
					outputs: outputs.clone(),
				}])?;
			}
			let output_paths = self.store.known_derivation_outputs(path)?;
			let all = output_paths_or_derivation(self.store, path, output_paths)?;
			self.root_nr.set(self.root_nr.get() + 1);
			let wanted: BTreeSet<String> = if outputs.is_empty() {
				all.keys().cloned().collect()
			} else {
				outputs.clone()
			};
			let mut result = BTreeSet::new();
			for name in &wanted {
				let out_path = all.get(name).ok_or_else(|| {
					Failure::Error(format!(
						"derivation '{}' does not have an output named '{name}'",
						print(path)
					))
				})?;
				match self.root_name(Some(name)) {
					Some(root) => {
						result.insert(self.store.add_perm_root(out_path, &root)?);
					}
					None => {
						self.gc_warning();
						result.insert(PathBuf::from(print(out_path)));
					}
				}
			}
			Ok(result)
		} else {
			if build {
				self.store.ensure_path(path)?;
			} else if !self.store.is_valid_path(path)? {
				return Err(Failure::Error(format!(
					"path '{}' does not exist and cannot be created",
					print(path)
				)));
			}
			if self.gc_root.is_some() {
				self.root_nr.set(self.root_nr.get() + 1);
				let root = self.root_name(None).expect("gc root");
				return Ok([self.store.add_perm_root(path, &root)?].into());
			}
			self.gc_warning();
			Ok([PathBuf::from(print(path))].into())
		}
	}

	fn realise(
		&self,
		flags: &[String],
		args: &[String],
		out: &mut dyn Write,
	) -> Result<(), Failure> {
		let mut dry_run = false;
		let mut ignore_unknown = false;
		let mut mode = BuildMode::Normal;
		for flag in flags {
			match flag.as_str() {
				"--dry-run" => dry_run = true,
				"--ignore-unknown" => ignore_unknown = true,
				"--repair" => mode = BuildMode::Repair,
				"--check" => mode = BuildMode::Check,
				_ => return Err(Failure::Usage(format!("unknown flag '{flag}'"))),
			}
		}
		let mut paths = Vec::new();
		for arg in args {
			let (path, outputs) = match arg.split_once('!') {
				Some((path, outputs)) => (
					path,
					outputs
						.split(',')
						.filter(|o| !o.is_empty())
						.map(str::to_owned)
						.collect(),
				),
				None => (arg.as_str(), BTreeSet::new()),
			};
			paths.push((self.follow_links(path)?, outputs));
		}
		let derived = |paths: &[(StorePath, BTreeSet<String>)]| -> Vec<DerivedPath> {
			paths
				.iter()
				.map(|(path, outputs)| {
					if path.name().ends_with(".drv") {
						DerivedPath::Built {
							drv: path.clone(),
							outputs: outputs.clone(),
						}
					} else {
						DerivedPath::Opaque(path.clone())
					}
				})
				.collect()
		};
		let mut missing = self.store.query_missing(&derived(&paths))?;
		if ignore_unknown {
			paths.retain(|(path, _)| !missing.unknown.contains(path));
			missing.unknown.clear();
		}
		print_missing(self.store, &missing)?;
		if dry_run {
			return Ok(());
		}
		self.store.build_paths_with_mode(&derived(&paths), mode)?;
		if !ignore_unknown {
			for (path, outputs) in &paths {
				for result in self.realise_path(path, outputs, false)? {
					if !self.no_output {
						writeln!(out, "{}", result.display())?;
					}
				}
			}
		}
		Ok(())
	}

	/// CppNix's `maybeUseOutputs`.
	fn maybe_use_outputs(
		&self,
		path: StorePath,
		use_output: bool,
		force_realise: bool,
	) -> Result<BTreeSet<StorePath>, Failure> {
		if force_realise {
			self.realise_path(&path, &BTreeSet::new(), true)?;
		}
		if use_output && path.name().ends_with(".drv") {
			if force_realise {
				return Ok(self
					.store
					.known_derivation_outputs(&path)?
					.into_values()
					.collect());
			}
			return Ok(output_paths(self.store, &path)?.into_values().collect());
		}
		Ok([path].into())
	}

	fn query(
		&self,
		flags: &[String],
		mut args: Vec<String>,
		settings: &Settings,
		out: &mut dyn Write,
	) -> Result<(), Failure> {
		#[derive(Clone, Copy, PartialEq, Eq)]
		enum Query {
			Outputs,
			Requisites,
			References,
			Referrers,
			ReferrersClosure,
			Deriver,
			ValidDerivers,
			Binding,
			Hash,
			Size,
			Roots,
			Tree,
			Graph,
			GraphMl,
			Resolve,
		}
		let mut query = None;
		let mut use_output = false;
		let mut include_outputs = false;
		let mut force_realise = false;
		let mut binding = String::new();
		for flag in flags {
			let previous = query;
			match flag.as_str() {
				"--outputs" => query = Some(Query::Outputs),
				"--requisites" | "-R" => query = Some(Query::Requisites),
				"--references" => query = Some(Query::References),
				"--referrers" | "--referers" => query = Some(Query::Referrers),
				"--referrers-closure" | "--referers-closure" => {
					query = Some(Query::ReferrersClosure)
				}
				"--deriver" | "-d" => query = Some(Query::Deriver),
				"--valid-derivers" => query = Some(Query::ValidDerivers),
				"--binding" | "-b" => {
					if args.is_empty() {
						return Err(Failure::Usage("expected binding name".to_owned()));
					}
					binding = args.remove(0);
					query = Some(Query::Binding);
				}
				"--hash" => query = Some(Query::Hash),
				"--size" => query = Some(Query::Size),
				"--roots" => query = Some(Query::Roots),
				"--tree" => query = Some(Query::Tree),
				"--resolve" => query = Some(Query::Resolve),
				"--graph" => query = Some(Query::Graph),
				"--graphml" => query = Some(Query::GraphMl),
				"--use-output" | "-u" => use_output = true,
				"--force-realise" | "--force-realize" | "-f" => force_realise = true,
				"--include-outputs" => include_outputs = true,
				_ => return Err(Failure::Usage(format!("unknown flag '{flag}'"))),
			}
			if previous.is_some() && previous != query {
				return Err(Failure::Usage(format!(
					"query type '{flag}' conflicts with earlier flag"
				)));
			}
		}
		let print_sorted =
			|paths: BTreeSet<StorePath>, out: &mut dyn Write| -> Result<(), Failure> {
				for path in topo_sort(self.store, &paths)?.iter().rev() {
					writeln!(out, "{}", print(path))?;
				}
				Ok(())
			};

		match query.unwrap_or(Query::Outputs) {
			Query::Resolve => {
				for arg in &args {
					writeln!(out, "{}", print(&self.follow_links(arg)?))?;
				}
			}
			Query::Outputs => {
				for arg in &args {
					let path = self.follow_links(arg)?;
					for output in self.maybe_use_outputs(path, true, force_realise)? {
						writeln!(out, "{}", print(&output))?;
					}
				}
			}
			query @ (Query::Requisites
			| Query::References
			| Query::Referrers
			| Query::ReferrersClosure) => {
				let mut paths = BTreeSet::new();
				for arg in &args {
					let path = self.follow_links(arg)?;
					for path in self.maybe_use_outputs(path, use_output, force_realise)? {
						match query {
							Query::Requisites => {
								paths.extend(self.closure(&path, false, include_outputs, false)?)
							}
							Query::References => paths.extend(self.info(&path)?.references),
							Query::Referrers => paths.extend(self.referrers(&path)?),
							_ => paths.extend(self.closure(&path, true, false, false)?),
						}
					}
				}
				print_sorted(paths, out)?;
			}
			query @ (Query::Graph | Query::GraphMl) => {
				let mut roots = BTreeSet::new();
				for arg in &args {
					let path = self.follow_links(arg)?;
					roots.extend(self.maybe_use_outputs(path, use_output, force_realise)?);
				}
				self.print_graph(roots, query == Query::GraphMl, out)?;
			}
			Query::Tree => {
				let mut references = BTreeMap::new();
				let mut done = BTreeSet::new();
				for arg in &args {
					let path = self.follow_links(arg)?;
					self.print_tree(&path, "", "", &mut done, &mut references, out)?;
				}
			}
			Query::Roots => {
				let mut referrers = BTreeSet::new();
				for arg in &args {
					let path = self.follow_links(arg)?;
					for path in self.maybe_use_outputs(path, use_output, force_realise)? {
						referrers.extend(self.closure(
							&path,
							true,
							settings.get_bool("keep-outputs", false),
							settings.get_bool("keep-derivations", true),
						)?);
					}
				}
				let roots = self.store.find_roots(false, &mut |message| {
					if nix_compat::log::log_enabled(nix_compat::log::VerbosityLevel::Info) {
						eprintln!("{message}");
					}
				})?;
				for (path, links) in roots {
					if referrers.contains(&path) {
						for link in links {
							writeln!(out, "{link} -> {}", print(&path))?;
						}
					}
				}
			}
			Query::Deriver => {
				for arg in &args {
					let info = self.info(&self.follow_links(arg)?)?;
					match info.deriver {
						Some(deriver) => writeln!(out, "{}", print(&deriver))?,
						None => writeln!(out, "unknown-deriver")?,
					}
				}
			}
			Query::ValidDerivers => {
				let mut result = BTreeSet::new();
				for arg in &args {
					let path = self.follow_links(arg)?;
					result.extend(self.valid_derivers(&path)?);
				}
				print_sorted(result, out)?;
			}
			Query::Binding => {
				for arg in &args {
					let mut path = self.follow_links(arg)?;
					if !path.name().ends_with(".drv") {
						path = self.info(&path)?.deriver.ok_or_else(|| {
							Failure::Error(format!(
								"deriver of path '{}' is not known",
								print(&path)
							))
						})?;
					}
					let drv = self.store.read_build_derivation(&path)?.basic;
					let value = drv.environment().get(binding.as_bytes()).ok_or_else(|| {
						Failure::Error(format!(
							"derivation '{}' has no environment binding named '{binding}'",
							print(&path)
						))
					})?;
					out.write_all(value)?;
					out.write_all(b"\n")?;
				}
			}
			query @ (Query::Hash | Query::Size) => {
				for arg in &args {
					let path = self.follow_links(arg)?;
					for path in self.maybe_use_outputs(path, use_output, force_realise)? {
						let info = self.info(&path)?;
						if query == Query::Hash {
							writeln!(out, "sha256:{}", nixbase32::encode(&info.nar_hash))?;
						} else {
							writeln!(out, "{}", info.nar_size)?;
						}
					}
				}
			}
		}
		Ok(())
	}

	fn info(&self, path: &StorePath) -> Result<noxi_store::ValidPathInfo, Failure> {
		self.store
			.query_path_info(path)?
			.ok_or_else(|| Failure::Error(format!("path '{}' is not valid", print(path))))
	}

	fn referrers(&self, path: &StorePath) -> Result<BTreeSet<StorePath>, Failure> {
		self.store
			.query_referrers(path)
			.map_err(|e| Failure::Error(e.to_string()))
	}

	fn valid_derivers(&self, path: &StorePath) -> Result<BTreeSet<StorePath>, Failure> {
		self.store
			.query_valid_derivers(path)
			.map_err(|e| Failure::Error(e.to_string()))
	}

	/// CppNix's `computeFSClosure`, following referrers when `flip`, and
	/// adding the valid outputs of derivations with `include_outputs`.
	fn closure(
		&self,
		start: &StorePath,
		flip: bool,
		include_outputs: bool,
		include_derivers: bool,
	) -> Result<BTreeSet<StorePath>, Failure> {
		let mut done = BTreeSet::new();
		let mut pending = vec![start.clone()];
		while let Some(path) = pending.pop() {
			if !done.insert(path.clone()) {
				continue;
			}
			let mut next: Vec<StorePath> = if flip {
				self.referrers(&path)?.into_iter().collect()
			} else {
				self.info(&path)?.references.into_iter().collect()
			};
			if include_outputs && !flip && path.name().ends_with(".drv") {
				for output in self.store.query_derivation_outputs(&path)?.into_values() {
					if self.store.is_valid_path(&output)? {
						next.push(output);
					}
				}
			}
			if include_outputs && flip {
				next.extend(self.valid_derivers(&path)?);
			}
			if include_derivers && flip && path.name().ends_with(".drv") {
				for output in self.store.query_derivation_outputs(&path)?.into_values() {
					if self.store.is_valid_path(&output)? {
						next.push(output);
					}
				}
			}
			pending.extend(next.into_iter().filter(|p| !done.contains(p)));
		}
		Ok(done)
	}
}

/// The output paths of a derivation from the database, or from the
/// derivation itself for outputs the database does not list.
fn output_paths_or_derivation(
	store: &dyn Store,
	drv_path: &StorePath,
	registered: BTreeMap<String, StorePath>,
) -> Result<BTreeMap<String, StorePath>, Failure> {
	let mut all = match output_paths(store, drv_path) {
		Ok(paths) => paths,
		Err(_) if !registered.is_empty() => BTreeMap::new(),
		Err(e) => return Err(e),
	};
	all.extend(registered);
	Ok(all)
}
