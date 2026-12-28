//! A lazy abstract evaluator over the syntax tree.
//!
//! Values are shapes: the kind of a value (integer, string, set, function,
//! ...) and, for attribute sets, which attributes they have. Anything the
//! evaluator cannot know without running the program is `Unknown`: the
//! arguments of a function being checked, the attributes a `with` set
//! supplies, most dynamic attribute names. Of a builtin's result it knows the
//! kind, and the value where that takes no more than the shapes it has.
//!
//! In strict mode every answer is sound: a value is a known kind only if it
//! has that kind in every evaluation, and a set is complete only if it has
//! no other attributes. The static checks report errors from strict answers
//! alone. Lenient mode, for completion and navigation, also guesses: it
//! takes the fixed point of an unknown function applied to `self: { ... }`,
//! keeps the known attributes of a set merged with an unknown one and looks
//! up `<nixpkgs>`, which depends on the environment.
//!
//! Evaluation is bounded by fuel and depth. Running out yields `Unknown`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use noxi_eval::syntax::ast::{self, AstNode, BinOpKind, HasEntry, UnaryOpKind};
use rnix::TextRange;

use crate::builtins::{self, Kind};
use crate::db::{Db, FileId, normalize};
use crate::scope::{is_global, static_attr};

pub type EnvId = u32;
pub type ThunkId = u32;
pub type SetId = u32;

/// The root environment: the builtins.
pub const ROOT: EnvId = 0;

const MAX_DEPTH: u32 = 300;

/// Evaluation steps to find out whether a call is one of `throw`.
const STOPS: u64 = 1_000;

/// How many elements of a list builtins such as `any` look at.
const MAX_ELEMENTS: usize = 64;

/// A source location.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Loc {
	pub file: FileId,
	pub range: TextRange,
}

#[derive(Clone, Debug)]
pub enum Value<'a> {
	Unknown,
	Null,
	/// A Boolean, with its value when every evaluation gives the same one.
	Bool(Option<bool>),
	/// An integer, with its value when every evaluation gives the same one.
	Int(Option<i64>),
	Float,
	/// A string, with its text when it is a literal.
	Str(Option<Rc<str>>),
	/// A path, resolved when it is a literal.
	Path(Option<Rc<Path>>),
	/// A list, with its elements when they are written out.
	List(Option<Rc<[ThunkId]>>),
	Lambda(ast::Lambda<'a>, EnvId),
	/// A builtin function by name, with the arguments it has so far.
	Builtin(&'static str, Rc<[ThunkId]>),
	Set(SetId),
}

impl Value<'_> {
	/// The kind of the value as error messages name it, if it is known.
	pub fn describe(&self) -> Option<&'static str> {
		Some(match self {
			Value::Unknown => return None,
			Value::Null => "null",
			Value::Bool(_) => "a Boolean",
			Value::Int(_) => "an integer",
			Value::Float => "a float",
			Value::Str(_) => "a string",
			Value::Path(_) => "a path",
			Value::List(_) => "a list",
			Value::Lambda(..) | Value::Builtin(..) => "a function",
			Value::Set(_) => "a set",
		})
	}

	pub fn is_number(&self) -> bool {
		matches!(self, Value::Int(_) | Value::Float)
	}
}

/// What a dynamic attribute name evaluates to.
enum DynamicName {
	Known(String),
	/// `null`: the attribute is left out.
	Absent,
	Unknown,
}

#[derive(Clone, Debug)]
pub struct Field {
	pub thunk: ThunkId,
	/// Where the attribute is defined, if it is written in a file.
	pub loc: Option<Loc>,
}

#[derive(Clone, Debug, Default)]
pub struct SetData {
	pub fields: BTreeMap<String, Field>,
	/// No attributes besides `fields`.
	pub complete: bool,
}

enum EnvData {
	Root,
	Names {
		names: HashMap<String, ThunkId>,
		parent: EnvId,
	},
	With {
		set: ThunkId,
		parent: EnvId,
	},
}

#[derive(Clone)]
enum Code<'a> {
	Expr(ast::Expr<'a>, EnvId),
	/// Attribute `name` of `from`; else `default` in its environment.
	Attr {
		from: ThunkId,
		name: String,
		default: Option<(ast::Expr<'a>, EnvId)>,
	},
	/// `inherit name;`: the name looked up in an environment.
	Lookup(String, EnvId),
	/// Attribute paths that share a first attribute, merged into one set.
	/// `complete` is false when a definition could not be expanded; `rec`
	/// is the recursive scope to fill with the set's attributes.
	Merge {
		items: Vec<Item<'a>>,
		complete: bool,
		rec: Option<EnvId>,
	},
	/// The value of a flake input, read when first needed.
	Input(Rc<Path>, bool),
	/// A function applied to an argument.
	Apply(ThunkId, ThunkId),
}

enum State<'a> {
	Pending(Code<'a>),
	Forcing,
	Done(Value<'a>),
}

/// One entry of a set under construction.
#[derive(Clone)]
enum Item<'a> {
	Path {
		path: ast::Attrpath<'a>,
		skip: usize,
		value: ast::Expr<'a>,
		env: EnvId,
		/// Dynamic names may be evaluated: the set is not recursive, so its
		/// names do not depend on its own attributes.
		dynamic: bool,
	},
	Inherit {
		inherit: ast::Inherit<'a>,
		/// Where `inherit (e)` evaluates `e`.
		values: EnvId,
		/// Where `inherit x;` looks up `x`.
		inherits: EnvId,
	},
}

/// A flake input, bound to the arguments of a flake's `outputs`.
#[derive(Clone, Debug)]
pub struct Input {
	pub name: String,
	/// The locked store path, if it is in the store.
	pub path: Option<PathBuf>,
	pub flake: bool,
}

pub struct Eval<'a, 'd> {
	pub db: &'d Db<'a>,
	envs: Vec<EnvData>,
	thunks: Vec<State<'a>>,
	sets: Vec<SetData>,
	imports: HashMap<PathBuf, ThunkId>,
	/// Attributes read by `inherit (from) name;`: `from` and `name`.
	origins: HashMap<ThunkId, (ThunkId, String)>,
	pub lenient: bool,
	fuel: u64,
	depth: u32,
	deepest: u32,
	/// Inputs of the flake whose `flake.nix` is analysed, in lenient mode.
	pub inputs: Option<Vec<Input>>,
	/// Definitions merged into `rec` literals, filled in by the walk.
	pub merges: crate::merge::Merges<'a>,
	/// The set `builtins`, built when first needed.
	builtins: Option<SetId>,
}

impl<'a, 'd> Eval<'a, 'd> {
	pub fn new(db: &'d Db<'a>, lenient: bool) -> Self {
		Self {
			db,
			envs: vec![EnvData::Root],
			thunks: Vec::new(),
			sets: Vec::new(),
			imports: HashMap::new(),
			origins: HashMap::new(),
			lenient,
			fuel: 0,
			depth: 0,
			deepest: 0,
			inputs: None,
			merges: Default::default(),
			builtins: None,
		}
	}

	/// Allow `fuel` more evaluation steps.
	pub fn refuel(&mut self, fuel: u64) {
		self.fuel = fuel;
	}

	pub fn set(&self, id: SetId) -> &SetData {
		&self.sets[id as usize]
	}

	fn thunk(&mut self, code: Code<'a>) -> ThunkId {
		self.thunks.push(State::Pending(code));
		(self.thunks.len() - 1) as ThunkId
	}

	pub fn value_thunk(&mut self, value: Value<'a>) -> ThunkId {
		self.thunks.push(State::Done(value));
		(self.thunks.len() - 1) as ThunkId
	}

	pub fn expr_thunk(&mut self, expr: ast::Expr<'a>, env: EnvId) -> ThunkId {
		self.thunk(Code::Expr(expr, env))
	}

	fn env(&mut self, data: EnvData) -> EnvId {
		self.envs.push(data);
		(self.envs.len() - 1) as EnvId
	}

	pub fn new_set(&mut self, data: SetData) -> SetId {
		self.sets.push(data);
		(self.sets.len() - 1) as SetId
	}

	pub fn loc(&self, node: &impl AstNode<'a>) -> Option<Loc> {
		Some(Loc {
			file: self.db.file_of(node.tree())?,
			range: node.text_range(),
		})
	}

	/// Where the attribute a thunk reads through `inherit (from)` is
	/// defined, following further `inherit`s.
	pub fn origin(&mut self, thunk: ThunkId) -> Option<Loc> {
		let mut current = thunk;
		let mut found = None;
		for _ in 0..32 {
			let Some((from, name)) = self.origins.get(&current).cloned() else {
				break;
			};
			let Value::Set(set) = self.force(from) else {
				break;
			};
			let Some(field) = self.set(set).fields.get(&name).cloned() else {
				break;
			};
			found = field.loc.or(found);
			current = field.thunk;
		}
		found
	}

	/// Force a thunk to a value.
	pub fn force(&mut self, id: ThunkId) -> Value<'a> {
		match &self.thunks[id as usize] {
			State::Done(value) => return value.clone(),
			State::Forcing => return Value::Unknown,
			State::Pending(_) => {}
		}
		if self.fuel == 0 || self.depth >= MAX_DEPTH || crate::interrupt::requested() {
			return Value::Unknown;
		}
		let State::Pending(code) = std::mem::replace(&mut self.thunks[id as usize], State::Forcing)
		else {
			unreachable!()
		};
		self.depth += 1;
		let value = self.run(code);
		self.depth -= 1;
		self.thunks[id as usize] = State::Done(value.clone());
		value
	}

	fn run(&mut self, code: Code<'a>) -> Value<'a> {
		match code {
			Code::Expr(expr, env) => self.eval(expr, env),
			Code::Lookup(name, env) => self.lookup(&name, env),
			Code::Attr {
				from,
				name,
				default,
			} => {
				let from = self.force(from);
				let known_absent = match &from {
					Value::Set(set) => {
						let set = self.set(*set);
						if let Some(field) = set.fields.get(&name) {
							let thunk = field.thunk;
							return self.force(thunk);
						}
						set.complete
					}
					Value::Unknown => false,
					_ => true,
				};
				match default {
					Some((expr, env)) if known_absent || self.lenient => self.eval(expr, env),
					_ => Value::Unknown,
				}
			}
			Code::Merge {
				items,
				complete,
				rec,
			} => {
				let set = self.build(items);
				if !complete {
					self.sets[set as usize].complete = false;
				}
				if rec.is_some() {
					self.apply_overrides(set);
				}
				if let Some(inner) = rec {
					let names = self.sets[set as usize]
						.fields
						.iter()
						.map(|(name, field)| (name.clone(), field.thunk))
						.collect();
					let EnvData::Names { parent, .. } = self.envs[inner as usize] else {
						unreachable!("a recursive scope is a scope of names");
					};
					self.envs[inner as usize] = EnvData::Names { names, parent };
				}
				Value::Set(set)
			}
			Code::Input(path, flake) => self.input(&path, flake),
			Code::Apply(function, arg) => {
				let function = self.force(function);
				self.apply(function, arg)
			}
		}
	}

	/// Look `name` up from `env`: lexical bindings, then the builtins, then
	/// the `with` scopes, innermost first.
	pub fn lookup(&mut self, name: &str, env: EnvId) -> Value<'a> {
		let mut withs = Vec::new();
		let mut current = env;
		loop {
			match &self.envs[current as usize] {
				EnvData::Root => break,
				EnvData::Names { names, parent } => {
					if let Some(&thunk) = names.get(name) {
						return self.force(thunk);
					}
					current = *parent;
				}
				EnvData::With { set, parent } => {
					withs.push(*set);
					current = *parent;
				}
			}
		}
		if is_global(name) {
			return match name {
				"true" => Value::Bool(Some(true)),
				"false" => Value::Bool(Some(false)),
				"null" => Value::Null,
				"builtins" => Value::Set(self.builtins()),
				_ => match builtins::function(name.strip_prefix("__").unwrap_or(name)) {
					Some((name, _)) => Value::Builtin(name, Rc::from([])),
					None => Value::Unknown,
				},
			};
		}
		for with in withs {
			match self.force(with) {
				Value::Set(set) => {
					let set = self.set(set);
					if let Some(field) = set.fields.get(name) {
						let thunk = field.thunk;
						return self.force(thunk);
					}
					if !set.complete && !self.lenient {
						return Value::Unknown;
					}
				}
				_ if self.lenient => {}
				_ => return Value::Unknown,
			}
		}
		Value::Unknown
	}

	/// The set `builtins`. It is not complete: which builtins there are
	/// depends on the settings of the evaluation.
	fn builtins(&mut self) -> SetId {
		if let Some(set) = self.builtins {
			return set;
		}
		let mut data = SetData::default();
		for name in builtins::functions() {
			let thunk = self.value_thunk(Value::Builtin(name, Rc::from([])));
			data.fields
				.insert(name.to_owned(), Field { thunk, loc: None });
		}
		if self.lenient {
			let unknown = self.value_thunk(Value::Unknown);
			for name in crate::scope::builtin_names() {
				data.fields.entry(name.to_owned()).or_insert(Field {
					thunk: unknown,
					loc: None,
				});
			}
		}
		let set = self.new_set(data);
		self.builtins = Some(set);
		set
	}

	/// The thunk bound to `name` in `env` by a binding, if any.
	pub fn binding(&self, name: &str, env: EnvId) -> Option<ThunkId> {
		let mut current = env;
		loop {
			match &self.envs[current as usize] {
				EnvData::Root => return None,
				EnvData::Names { names, parent } => {
					if let Some(&thunk) = names.get(name) {
						return Some(thunk);
					}
					current = *parent;
				}
				EnvData::With { parent, .. } => current = *parent,
			}
		}
	}

	/// Whether a binding replaces a function that the operator calls:
	/// `let __sub = a: b: 9; in 1 - 2` is 9.
	pub fn is_rebound(&self, operator: ast::Expr<'a>, env: EnvId) -> bool {
		crate::guard::operator_names(operator.any())
			.iter()
			.any(|name| self.binding(name, env).is_some())
	}

	/// The sets of the `with` scopes around `env`, innermost first.
	pub fn with_sets(&self, env: EnvId) -> Vec<ThunkId> {
		let mut out = Vec::new();
		let mut current = env;
		loop {
			match &self.envs[current as usize] {
				EnvData::Root => return out,
				EnvData::Names { parent, .. } => current = *parent,
				EnvData::With { set, parent } => {
					out.push(*set);
					current = *parent;
				}
			}
		}
	}

	/// Every name bound from `env` outwards, innermost first.
	pub fn bound_names(&self, env: EnvId) -> Vec<String> {
		let mut out = Vec::new();
		let mut current = env;
		loop {
			match &self.envs[current as usize] {
				EnvData::Root => return out,
				EnvData::Names { names, parent } => {
					let mut here: Vec<_> = names.keys().cloned().collect();
					here.sort();
					out.extend(here);
					current = *parent;
				}
				EnvData::With { parent, .. } => current = *parent,
			}
		}
	}

	fn items_of(node: &impl HasEntry<'a>, values: EnvId, inherits: EnvId) -> Vec<Item<'a>> {
		let dynamic = values == inherits;
		node.entries()
			.filter_map(|entry| match entry {
				ast::Entry::AttrpathValue(binding) => Some(Item::Path {
					path: binding.attrpath()?,
					skip: 0,
					value: binding.value()?,
					env: values,
					dynamic,
				}),
				ast::Entry::Inherit(inherit) => Some(Item::Inherit {
					inherit,
					values,
					inherits,
				}),
			})
			.collect()
	}

	/// Build a set from its entries.
	fn build(&mut self, items: Vec<Item<'a>>) -> SetId {
		let mut data = SetData {
			fields: BTreeMap::new(),
			complete: true,
		};
		// Contributions to each attribute, merged when there are several.
		let mut groups: BTreeMap<String, (Vec<Item<'a>>, Option<Loc>)> = BTreeMap::new();
		for item in items {
			match item {
				Item::Path {
					path,
					skip,
					value,
					env,
					dynamic,
				} => {
					let mut attrs = path.attrs().skip(skip);
					let Some(first) = attrs.next() else { continue };
					let name = match self.attribute_name(&first, dynamic.then_some(env)) {
						DynamicName::Known(name) => name,
						DynamicName::Absent => continue,
						DynamicName::Unknown => {
							data.complete = false;
							continue;
						}
					};
					let loc = self.loc(&first);
					let rest = attrs.next().is_some();
					let group = groups.entry(name).or_insert_with(|| (Vec::new(), loc));
					group.0.push(Item::Path {
						path,
						skip: if rest { skip + 1 } else { usize::MAX },
						value,
						env,
						dynamic,
					});
				}
				Item::Inherit {
					inherit,
					values,
					inherits,
				} => {
					let from = inherit
						.from()
						.and_then(|from| from.expr())
						.map(|expr| self.expr_thunk(expr, values));
					for attr in inherit.attrs() {
						let Some(name) = static_attr(&attr) else {
							data.complete = false;
							continue;
						};
						let code = match from {
							Some(from) => Code::Attr {
								from,
								name: name.clone(),
								default: None,
							},
							None => Code::Lookup(name.clone(), inherits),
						};
						let thunk = self.thunk(code);
						if let Some(from) = from {
							self.origins.insert(thunk, (from, name.clone()));
						}
						let loc = self.loc(&attr);
						data.fields.entry(name).or_insert(Field { thunk, loc });
					}
				}
			}
		}
		for (name, (group, loc)) in groups {
			let thunk = match group.as_slice() {
				[
					Item::Path {
						skip: usize::MAX,
						value,
						env,
						..
					},
				] => self.expr_thunk(*value, *env),
				_ => {
					// Several definitions: expand literal sets into their
					// entries and merge them, as the parser does. When the
					// first definition is a `rec` set, every merged entry
					// joins its recursive scope.
					let rec = match group.first() {
						Some(Item::Path {
							skip: usize::MAX,
							value,
							env,
							..
						}) => match strip_parens(*value) {
							ast::Expr::AttrSet(set) if set.rec_token().is_some() => {
								Some(self.env(EnvData::Names {
									names: HashMap::new(),
									parent: *env,
								}))
							}
							_ => None,
						},
						_ => None,
					};
					let mut merged = Vec::new();
					let mut complete = true;
					for item in group {
						match item {
							Item::Path {
								skip: usize::MAX,
								value,
								env,
								..
							} => match strip_parens(value) {
								ast::Expr::AttrSet(set) => {
									merged.extend(Self::items_of(&set, rec.unwrap_or(env), env));
								}
								_ => complete = false,
							},
							Item::Path {
								path,
								skip,
								value,
								env,
								dynamic,
							} => merged.push(Item::Path {
								path,
								skip,
								value,
								env: rec.unwrap_or(env),
								dynamic: dynamic && rec.is_none(),
							}),
							other => merged.push(other),
						}
					}
					self.thunk(Code::Merge {
						items: merged,
						complete,
						rec,
					})
				}
			};
			data.fields.entry(name).or_insert(Field { thunk, loc });
		}
		self.new_set(data)
	}

	/// The name an attribute has, evaluating a dynamic one in `env`.
	fn attribute_name(&mut self, attr: &ast::Attr<'a>, env: Option<EnvId>) -> DynamicName {
		if let Some(name) = static_attr(attr) {
			return DynamicName::Known(name);
		}
		let (ast::Attr::Dynamic(dynamic), Some(env)) = (attr, env) else {
			return DynamicName::Unknown;
		};
		match dynamic.expr().map(|name| self.eval(name, env)) {
			Some(Value::Str(Some(text))) => DynamicName::Known(text.to_string()),
			Some(Value::Null) => DynamicName::Absent,
			_ => DynamicName::Unknown,
		}
	}

	/// The attributes of `__overrides` in a recursive set replace those of
	/// the set, and the names in its scope, and add new ones.
	fn apply_overrides(&mut self, set: SetId) {
		if self.lenient || !self.set(set).fields.contains_key("__overrides") {
			return;
		}
		let unknown = self.value_thunk(Value::Unknown);
		let data = &mut self.sets[set as usize];
		data.complete = false;
		for field in data.fields.values_mut() {
			field.thunk = unknown;
		}
	}

	/// An environment that binds `names` to unknown values.
	pub fn unknown_env(&mut self, names: Vec<String>, env: EnvId) -> EnvId {
		let unknown = self.value_thunk(Value::Unknown);
		self.env(EnvData::Names {
			names: names.into_iter().map(|name| (name, unknown)).collect(),
			parent: env,
		})
	}

	/// The environment of a `let` body.
	pub fn let_env(&mut self, node: &impl HasEntry<'a>, env: EnvId) -> EnvId {
		self.recursive_env(node, env, false).0
	}

	/// The environment of a `rec` set's values, and the set.
	pub fn rec_env(&mut self, node: &impl HasEntry<'a>, env: EnvId) -> (EnvId, SetId) {
		self.recursive_env(node, env, true)
	}

	fn recursive_env(
		&mut self,
		node: &impl HasEntry<'a>,
		env: EnvId,
		overrides: bool,
	) -> (EnvId, SetId) {
		let inner = self.env(EnvData::Names {
			names: HashMap::new(),
			parent: env,
		});
		let items = Self::items_of(node, inner, env);
		let set = self.build(items);
		if overrides {
			self.apply_overrides(set);
		}
		let names = self.sets[set as usize]
			.fields
			.iter()
			.map(|(name, field)| (name.clone(), field.thunk))
			.collect();
		self.envs[inner as usize] = EnvData::Names { names, parent: env };
		(inner, set)
	}

	pub fn with_env(&mut self, with: &ast::With<'a>, env: EnvId) -> EnvId {
		let set = match with.namespace() {
			Some(namespace) => self.expr_thunk(namespace, env),
			None => self.value_thunk(Value::Unknown),
		};
		self.env(EnvData::With { set, parent: env })
	}

	/// The environment of a function's body for an argument `arg`.
	pub fn lambda_env(&mut self, lambda: &ast::Lambda<'a>, env: EnvId, arg: ThunkId) -> EnvId {
		let inner = self.env(EnvData::Names {
			names: HashMap::new(),
			parent: env,
		});
		let mut names = HashMap::new();
		match lambda.param() {
			Some(ast::Param::IdentParam(param)) => {
				if let Some(ident) = param.ident() {
					names.insert(ident.text().to_owned(), arg);
				}
			}
			Some(ast::Param::Pattern(pattern)) => {
				if let Some(ident) = pattern.pat_bind().and_then(|b| b.ident()) {
					names.insert(ident.text().to_owned(), arg);
				}
				for entry in pattern.pat_entries() {
					let Some(ident) = entry.ident() else { continue };
					let name = ident.text().to_owned();
					let thunk = self.thunk(Code::Attr {
						from: arg,
						name: name.clone(),
						default: entry.default().map(|d| (d, inner)),
					});
					names.insert(name, thunk);
				}
			}
			None => {}
		}
		self.envs[inner as usize] = EnvData::Names { names, parent: env };
		inner
	}

	/// The environment of a function's body when it is checked on its
	/// own: every argument is unknown, except the inputs of a flake's
	/// `outputs` in lenient mode.
	pub fn static_lambda_env(&mut self, lambda: &ast::Lambda<'a>, env: EnvId) -> EnvId {
		let arg = match self.flake_outputs_arg(lambda) {
			Some(arg) => arg,
			None => self.value_thunk(Value::Unknown),
		};
		self.lambda_env(lambda, env, arg)
	}

	/// For the `outputs` function of the analysed `flake.nix`, the set of
	/// its inputs.
	fn flake_outputs_arg(&mut self, lambda: &ast::Lambda<'a>) -> Option<ThunkId> {
		let inputs = self.inputs.clone()?;
		if !self.lenient {
			return None;
		}
		let binding = lambda.parent()?.cast::<ast::AttrpathValue>()?;
		let path = binding.attrpath()?;
		let mut attrs = path.attrs();
		if attrs.next().and_then(|a| static_attr(&a)).as_deref() != Some("outputs")
			|| attrs.next().is_some()
		{
			return None;
		}
		let set = binding.parent()?;
		if set.parent().is_some() {
			return None;
		}
		let mut data = SetData::default();
		for input in inputs {
			let thunk = match &input.path {
				Some(path) => self.thunk(Code::Input(Rc::from(path.as_path()), input.flake)),
				None => self.value_thunk(Value::Unknown),
			};
			data.fields.insert(input.name, Field { thunk, loc: None });
		}
		let set = self.new_set(data);
		Some(self.value_thunk(Value::Set(set)))
	}

	/// The value of a locked flake input: the outputs of its `flake.nix`
	/// with `outPath`, or a source tree with only `outPath`.
	fn input(&mut self, path: &Path, flake: bool) -> Value<'a> {
		let mut data = SetData::default();
		if flake
			&& let Some(file) = self.db.load(&path.join("flake.nix"))
			&& let Some(tree) = self.db.file(file).tree
		{
			let top = self.eval(tree.expr(), ROOT);
			if let Value::Set(top) = top
				&& let Some(outputs) = self.set(top).fields.get("outputs").map(|f| f.thunk)
			{
				// `self` is the result itself.
				let result = self.thunk(Code::Lookup(String::new(), ROOT));
				let mut args = SetData::default();
				args.fields.insert(
					"self".to_owned(),
					Field {
						thunk: result,
						loc: None,
					},
				);
				let args = self.new_set(args);
				let args = self.value_thunk(Value::Set(args));
				self.thunks[result as usize] = State::Pending(Code::Apply(outputs, args));
				let value = self.force(result);
				if let Value::Set(set) = value {
					data = self.set(set).clone();
				}
			}
		}
		data.complete = false;
		let out = self.value_thunk(Value::Path(Some(Rc::from(path))));
		data.fields.insert(
			"outPath".to_owned(),
			Field {
				thunk: out,
				loc: None,
			},
		);
		Value::Set(self.new_set(data))
	}

	/// The value of `import path`.
	pub fn import(&mut self, path: &Path) -> Value<'a> {
		let path = crate::db::import_target(path);
		if let Some(&thunk) = self.imports.get(&path) {
			return self.force(thunk);
		}
		let Some(file) = self.db.load(&path) else {
			return Value::Unknown;
		};
		let Some(tree) = self.db.file(file).tree else {
			return Value::Unknown;
		};
		let thunk = self.expr_thunk(tree.expr(), ROOT);
		self.imports.insert(path, thunk);
		self.force(thunk)
	}

	/// Apply a function to an argument.
	pub fn apply(&mut self, function: Value<'a>, arg: ThunkId) -> Value<'a> {
		match function {
			Value::Lambda(lambda, env) => {
				let inner = self.lambda_env(&lambda, env, arg);
				match lambda.body() {
					Some(body) => self.eval(body, inner),
					None => Value::Unknown,
				}
			}
			Value::Builtin(name, args) => {
				let args: Rc<[ThunkId]> = args.iter().copied().chain([arg]).collect();
				match builtins::function(name) {
					Some((_, arity)) if args.len() < arity => Value::Builtin(name, args),
					Some(_) => self.builtin(name, &args),
					None => Value::Unknown,
				}
			}
			Value::Set(set) => {
				let Some(functor) = self.set(set).fields.get("__functor").map(|f| f.thunk) else {
					return Value::Unknown;
				};
				let functor = self.force(functor);
				let this = self.value_thunk(Value::Set(set));
				let function = self.nested_apply(functor, this);
				self.nested_apply(function, arg)
			}
			Value::Unknown if self.lenient => {
				// Guess that an unknown function applied to `self: ...`
				// returns its fixed point, as `makeExtensible` and `fix` do.
				let Value::Lambda(lambda, env) = self.force(arg) else {
					return Value::Unknown;
				};
				let result = self.thunk(Code::Lookup(String::new(), ROOT));
				let inner = self.lambda_env(&lambda, env, result);
				let Some(body) = lambda.body() else {
					return Value::Unknown;
				};
				self.thunks[result as usize] = State::Pending(Code::Expr(body, inner));
				self.force(result)
			}
			_ => Value::Unknown,
		}
	}

	/// Apply a function to an argument within the bounds of the evaluation.
	fn nested_apply(&mut self, function: Value<'a>, arg: ThunkId) -> Value<'a> {
		if self.fuel == 0 || self.depth >= MAX_DEPTH {
			return Value::Unknown;
		}
		self.fuel -= 1;
		self.depth += 1;
		let value = self.apply(function, arg);
		self.depth -= 1;
		value
	}

	/// The elements of a list of up to [`MAX_ELEMENTS`], if they are known.
	fn elements(&mut self, list: ThunkId) -> Option<Rc<[ThunkId]>> {
		match self.force(list) {
			Value::List(Some(items)) if items.len() <= MAX_ELEMENTS => Some(items),
			_ => None,
		}
	}

	/// The text of a string argument, if it is known.
	fn text(&mut self, string: ThunkId) -> Option<Rc<str>> {
		match self.force(string) {
			Value::Str(text) => text,
			_ => None,
		}
	}

	/// `predicate` applied to each element, if every result is known.
	fn tested(&mut self, predicate: ThunkId, items: &[ThunkId]) -> Vec<Option<bool>> {
		let predicate = self.force(predicate);
		items
			.iter()
			.map(|item| match self.nested_apply(predicate.clone(), *item) {
				Value::Bool(value) => value,
				_ => None,
			})
			.collect()
	}

	/// Whether a call of builtin `name` with `arguments`, which are all it
	/// takes, evaluates argument `index` whatever else happens.
	pub fn certainly_evaluates(&mut self, name: &str, index: usize, arguments: &[ThunkId]) -> bool {
		match builtins::argument(name, index).0 {
			builtins::When::Always => true,
			builtins::When::NonEmpty(list) => arguments.get(list).is_some_and(
				|list| matches!(self.force(*list), Value::List(Some(items)) if !items.is_empty()),
			),
			builtins::When::Unknown => false,
		}
	}

	/// Whether evaluating `expr` certainly ends in a `throw` or an `abort`, so
	/// that nothing after it is evaluated. A `tryEval` may catch it.
	pub fn stops(&mut self, expr: ast::Expr<'a>, env: EnvId) -> bool {
		let ast::Expr::Apply(apply) = strip_parens(expr) else {
			return false;
		};
		self.refuel(STOPS);
		apply.lambda().is_some_and(|function| {
			matches!(
				self.eval(function, env),
				Value::Builtin("throw" | "abort", given) if given.is_empty()
			)
		})
	}

	/// A call that a builtin makes, not evaluated yet.
	pub fn apply_thunk(&mut self, function: ThunkId, argument: ThunkId) -> ThunkId {
		self.thunk(Code::Apply(function, argument))
	}

	/// The result of a builtin called with all its arguments.
	fn builtin(&mut self, name: &str, args: &[ThunkId]) -> Value<'a> {
		if let Some(value) = self.known_result(name, args) {
			return value;
		}
		match builtins::result(name) {
			Some(Kind::Bool) => Value::Bool(None),
			Some(Kind::Int) => Value::Int(None),
			Some(Kind::Str) => Value::Str(None),
			Some(Kind::List) => Value::List(None),
			Some(Kind::Set) => Value::Set(self.new_set(SetData::default())),
			None => Value::Unknown,
		}
	}

	/// What a builtin returns for these arguments, when that is more than the
	/// kind of its results.
	fn known_result(&mut self, name: &str, args: &[ThunkId]) -> Option<Value<'a>> {
		let is = |known: Option<bool>| Some(Value::Bool(known));
		match (name, args) {
			("import", [path]) => match self.force(*path) {
				Value::Path(Some(path)) => Some(self.import(&path)),
				Value::Set(set) => {
					let path = self.set(set).fields.get("outPath")?.thunk;
					match self.force(path) {
						Value::Path(Some(path)) => Some(self.import(&path)),
						_ => None,
					}
				}
				_ => None,
			},
			("seq" | "deepSeq" | "trace" | "traceVerbose" | "warn" | "addErrorContext", [_, x])
			| ("break", [x]) => Some(self.force(*x)),
			(
				"isAttrs" | "isBool" | "isFloat" | "isFunction" | "isInt" | "isList" | "isNull"
				| "isPath" | "isString",
				[x],
			) => {
				let wanted = match name {
					"isAttrs" => "a set",
					"isBool" => "a Boolean",
					"isFloat" => "a float",
					"isFunction" => "a function",
					"isInt" => "an integer",
					"isList" => "a list",
					"isNull" => "null",
					"isPath" => "a path",
					_ => "a string",
				};
				is(self.force(*x).describe().map(|kind| kind == wanted))
			}
			("typeOf", [x]) => {
				let kind = match self.force(*x) {
					Value::Unknown => return None,
					Value::Null => "null",
					Value::Bool(_) => "bool",
					Value::Int(_) => "int",
					Value::Float => "float",
					Value::Str(_) => "string",
					Value::Path(_) => "path",
					Value::List(_) => "list",
					Value::Lambda(..) | Value::Builtin(..) => "lambda",
					Value::Set(_) => "set",
				};
				Some(Value::Str(Some(Rc::from(kind))))
			}
			("hasAttr", [attr, set]) => {
				let attr = self.text(*attr)?;
				let Value::Set(set) = self.force(*set) else {
					return None;
				};
				let set = self.set(set);
				if set.fields.contains_key(&*attr) {
					is(Some(true))
				} else {
					set.complete.then_some(Value::Bool(Some(false)))
				}
			}
			("getAttr", [attr, set]) => {
				let attr = self.text(*attr)?;
				let Value::Set(set) = self.force(*set) else {
					return None;
				};
				let thunk = self.set(set).fields.get(&*attr)?.thunk;
				Some(self.force(thunk))
			}
			("attrNames" | "attrValues", [set]) => {
				let Value::Set(set) = self.force(*set) else {
					return None;
				};
				let data = self.set(set);
				if !data.complete || data.fields.len() > MAX_ELEMENTS {
					return None;
				}
				let items: Rc<[ThunkId]> = if name == "attrValues" {
					data.fields.values().map(|field| field.thunk).collect()
				} else {
					let names: Vec<String> = data.fields.keys().cloned().collect();
					names
						.into_iter()
						.map(|name| self.value_thunk(Value::Str(Some(Rc::from(name)))))
						.collect()
				};
				Some(Value::List(Some(items)))
			}
			("length", [list]) => match self.force(*list) {
				Value::List(Some(items)) => Some(Value::Int(i64::try_from(items.len()).ok())),
				_ => None,
			},
			("elem", [x, list]) => {
				let items = self.elements(*list)?;
				let x = self.force(*x);
				let mut all_differ = true;
				for item in items.iter() {
					let item = self.force(*item);
					match self.equal(&x, &item) {
						Some(true) => return is(Some(true)),
						Some(false) => {}
						None => all_differ = false,
					}
				}
				all_differ.then_some(Value::Bool(Some(false)))
			}
			("any" | "all", [predicate, list]) => {
				let items = self.elements(*list)?;
				let results = self.tested(*predicate, &items);
				let decisive = name == "any";
				if results.contains(&Some(decisive)) {
					is(Some(decisive))
				} else if results.contains(&None) {
					None
				} else {
					is(Some(!decisive))
				}
			}
			("filter", [predicate, list]) => {
				let items = self.elements(*list)?;
				let results = self.tested(*predicate, &items);
				if results.contains(&None) {
					return None;
				}
				let kept = items
					.iter()
					.zip(results)
					.filter_map(|(item, keep)| (keep == Some(true)).then_some(*item))
					.collect();
				Some(Value::List(Some(kept)))
			}
			("map", [function, list]) => {
				let items = self.elements(*list)?;
				let items = items
					.iter()
					.map(|item| self.thunk(Code::Apply(*function, *item)))
					.collect();
				Some(Value::List(Some(items)))
			}
			("head", [list]) => {
				let first = *self.elements(*list)?.first()?;
				Some(self.force(first))
			}
			("tail", [list]) => {
				let items = self.elements(*list)?;
				Some(Value::List(Some(Rc::from(items.get(1..)?))))
			}
			("elemAt", [list, at]) => {
				let Value::Int(Some(at)) = self.force(*at) else {
					return None;
				};
				let item = *self.elements(*list)?.get(usize::try_from(at).ok()?)?;
				Some(self.force(item))
			}
			("toString", [x]) => match self.force(*x) {
				Value::Str(text) => Some(Value::Str(text)),
				Value::Int(Some(n)) => Some(Value::Str(Some(Rc::from(n.to_string())))),
				_ => None,
			},
			("stringLength", [x]) => {
				let text = self.text(*x)?;
				Some(Value::Int(i64::try_from(text.len()).ok()))
			}
			("dirOf", [x]) => match self.force(*x) {
				Value::Path(_) => Some(Value::Path(None)),
				Value::Str(_) => Some(Value::Str(None)),
				_ => None,
			},
			("add" | "sub" | "mul" | "div", [a, b]) => {
				let kind = match name {
					"add" => BinOpKind::Add,
					"sub" => BinOpKind::Sub,
					"mul" => BinOpKind::Mul,
					_ => BinOpKind::Div,
				};
				let (a, b) = (self.force(*a), self.force(*b));
				Some(arithmetic(kind, &a, &b))
			}
			("lessThan", [a, b]) => {
				let (a, b) = (self.force(*a), self.force(*b));
				is(compare(&a, &b).map(Ordering::is_lt))
			}
			("mapAttrs", [function, set]) => {
				let Value::Set(set) = self.force(*set) else {
					return None;
				};
				let mut data = self.set(set).clone();
				for (name, field) in &mut data.fields {
					let name = self.value_thunk(Value::Str(Some(Rc::from(name.as_str()))));
					let partial = self.thunk(Code::Apply(*function, name));
					field.thunk = self.thunk(Code::Apply(partial, field.thunk));
				}
				Some(Value::Set(self.new_set(data)))
			}
			("removeAttrs", [set, names]) => {
				let Value::Set(set) = self.force(*set) else {
					return None;
				};
				let names = self.elements(*names)?;
				let mut data = self.set(set).clone();
				for name in names.iter() {
					let name = self.text(*name)?;
					data.fields.remove(&*name);
				}
				Some(Value::Set(self.new_set(data)))
			}
			("partition", _) => {
				Some(self.fixed_set(&[("right", Value::List(None)), ("wrong", Value::List(None))]))
			}
			("parseDrvName", _) => {
				Some(self.fixed_set(&[("name", Value::Str(None)), ("version", Value::Str(None))]))
			}
			("tryEval", _) => {
				Some(self.fixed_set(&[("success", Value::Bool(None)), ("value", Value::Unknown)]))
			}
			_ => None,
		}
	}

	/// A set with exactly these attributes.
	fn fixed_set(&mut self, attributes: &[(&str, Value<'a>)]) -> Value<'a> {
		let mut data = SetData {
			fields: BTreeMap::new(),
			complete: true,
		};
		for (name, value) in attributes {
			let thunk = self.value_thunk(value.clone());
			data.fields
				.insert((*name).to_owned(), Field { thunk, loc: None });
		}
		Value::Set(self.new_set(data))
	}

	/// Follow static attribute names from `value`; `None` at the first
	/// dynamic name or unknown value.
	pub fn select(&mut self, mut value: Value<'a>, names: &[String]) -> Value<'a> {
		for name in names {
			let Value::Set(set) = value else {
				return Value::Unknown;
			};
			let Some(field) = self.set(set).fields.get(name) else {
				return Value::Unknown;
			};
			let thunk = field.thunk;
			value = self.force(thunk);
		}
		value
	}

	pub fn eval(&mut self, expr: ast::Expr<'a>, env: EnvId) -> Value<'a> {
		if self.fuel == 0 || self.depth >= MAX_DEPTH || crate::interrupt::requested() {
			return Value::Unknown;
		}
		self.fuel -= 1;
		self.deepest = self.deepest.max(self.depth);
		self.depth += 1;
		let value = self.eval_inner(expr, env);
		self.depth -= 1;
		value
	}

	fn eval_inner(&mut self, expr: ast::Expr<'a>, env: EnvId) -> Value<'a> {
		match expr {
			ast::Expr::Literal(literal) => match literal.kind() {
				ast::LiteralKind::Integer(token) => Value::Int(token.value().ok()),
				ast::LiteralKind::Float(_) => Value::Float,
				ast::LiteralKind::Uri(uri) => Value::Str(Some(Rc::from(uri.text()))),
			},
			ast::Expr::Str(s) => {
				let mut parts = s.normalized_parts();
				match (parts.len(), parts.pop()) {
					(0, _) => Value::Str(Some(Rc::from(""))),
					(1, Some(ast::InterpolPart::Literal(text))) => {
						Value::Str(Some(Rc::from(text.as_str())))
					}
					_ => Value::Str(None),
				}
			}
			ast::Expr::PathRel(path) => {
				let parts = path.parts();
				match (parts.as_slice(), self.db.file_of(path.tree())) {
					([ast::InterpolPart::Literal(text)], Some(file)) => {
						match self.db.file(file).base {
							Some(base) => {
								Value::Path(Some(Rc::from(normalize(&base.join(text.text())))))
							}
							None => Value::Path(None),
						}
					}
					_ => Value::Path(None),
				}
			}
			ast::Expr::PathAbs(path) => match path.parts().as_slice() {
				[ast::InterpolPart::Literal(text)] => {
					Value::Path(Some(Rc::from(normalize(Path::new(text.text())))))
				}
				_ => Value::Path(None),
			},
			ast::Expr::PathHome(_) => Value::Path(None),
			ast::Expr::PathSearch(_) | ast::Expr::BinOp(_) | ast::Expr::UnaryOp(_)
				if self.is_rebound(expr, env) =>
			{
				Value::Unknown
			}
			ast::Expr::PathSearch(path) => Value::Path(
				path.content()
					.filter(|_| self.lenient)
					.and_then(|name| crate::search::find(name.text().trim_matches(['<', '>'])))
					.map(Rc::from),
			),
			ast::Expr::List(list) => Value::List(Some(
				list.items()
					.map(|item| self.expr_thunk(item, env))
					.collect(),
			)),
			ast::Expr::Lambda(lambda) => Value::Lambda(lambda, env),
			ast::Expr::Ident(ident) => self.lookup(ident.text(), env),
			ast::Expr::Paren(paren) => match paren.expr() {
				Some(inner) => self.eval(inner, env),
				None => Value::Unknown,
			},
			ast::Expr::LetIn(let_in) => {
				let inner = self.let_env(&let_in, env);
				match let_in.body() {
					Some(body) => self.eval(body, inner),
					None => Value::Unknown,
				}
			}
			ast::Expr::LegacyLet(legacy) => {
				let (_, set) = self.rec_env(&legacy, env);
				match self.set(set).fields.get("body").map(|f| f.thunk) {
					Some(body) => self.force(body),
					None => Value::Unknown,
				}
			}
			ast::Expr::AttrSet(set) => {
				if set.rec_token().is_some() {
					let (_, id) = self.rec_env(&set, env);
					Value::Set(id)
				} else {
					let items = Self::items_of(&set, env, env);
					Value::Set(self.build(items))
				}
			}
			ast::Expr::With(with) => {
				let inner = self.with_env(&with, env);
				match with.body() {
					Some(body) => self.eval(body, inner),
					None => Value::Unknown,
				}
			}
			ast::Expr::Assert(assert) => match assert.body() {
				Some(body) => self.eval(body, env),
				None => Value::Unknown,
			},
			ast::Expr::IfElse(if_else) => {
				match if_else.condition().map(|c| self.truth(c, env)) {
					Some(Some(true)) => {
						return if_else.body().map_or(Value::Unknown, |e| self.eval(e, env));
					}
					Some(Some(false)) => {
						return if_else
							.else_body()
							.map_or(Value::Unknown, |e| self.eval(e, env));
					}
					_ => {}
				}
				let then = if_else.body().map_or(Value::Unknown, |e| self.eval(e, env));
				let other = if_else
					.else_body()
					.map_or(Value::Unknown, |e| self.eval(e, env));
				self.join(then, other)
			}
			ast::Expr::Select(select) => {
				let Some(base) = select.expr() else {
					return Value::Unknown;
				};
				let mut value = self.eval(base, env);
				for attr in select.attrpath().into_iter().flat_map(|p| p.attrs()) {
					let found = match (&value, static_attr(&attr)) {
						(Value::Set(set), Some(name)) => {
							let set = self.set(*set);
							match set.fields.get(&name) {
								Some(field) => Ok(field.thunk),
								None => Err(set.complete),
							}
						}
						(Value::Unknown, _) | (_, None) => Err(false),
						_ => Err(true),
					};
					match found {
						Ok(thunk) => value = self.force(thunk),
						Err(missing) => {
							return match select.default_expr() {
								Some(default) if missing || self.lenient => self.eval(default, env),
								_ => Value::Unknown,
							};
						}
					}
				}
				value
			}
			ast::Expr::HasAttr(has) => Value::Bool(self.has_attr(has, env)),
			ast::Expr::UnaryOp(op) => match op.operator() {
				Some(UnaryOpKind::Invert) => {
					Value::Bool(op.expr().and_then(|e| self.truth(e, env)).map(|b| !b))
				}
				Some(UnaryOpKind::Negate) => match op.expr().map(|e| self.eval(e, env)) {
					Some(Value::Int(n)) => Value::Int(n.and_then(i64::checked_neg)),
					Some(Value::Float) => Value::Float,
					_ => Value::Unknown,
				},
				None => Value::Unknown,
			},
			ast::Expr::BinOp(op) => {
				let (Some(lhs), Some(rhs), Some(kind)) = (op.lhs(), op.rhs(), op.operator()) else {
					return Value::Unknown;
				};
				match kind {
					BinOpKind::Equal | BinOpKind::NotEqual => {
						let left = self.eval(lhs, env);
						let right = self.eval(rhs, env);
						let equal = self.equal(&left, &right);
						Value::Bool(match kind {
							BinOpKind::Equal => equal,
							_ => equal.map(|b| !b),
						})
					}
					BinOpKind::Less
					| BinOpKind::LessOrEq
					| BinOpKind::More
					| BinOpKind::MoreOrEq => {
						let left = self.eval(lhs, env);
						let right = self.eval(rhs, env);
						Value::Bool(compare(&left, &right).map(|order| match kind {
							BinOpKind::Less => order.is_lt(),
							BinOpKind::LessOrEq => order.is_le(),
							BinOpKind::More => order.is_gt(),
							_ => order.is_ge(),
						}))
					}
					BinOpKind::And | BinOpKind::Or | BinOpKind::Implication => {
						let (decisive, result) = short_circuit(kind);
						match self.truth(lhs, env) {
							Some(left) if left == decisive => Value::Bool(Some(result)),
							Some(_) => Value::Bool(self.truth(rhs, env)),
							// `unknown && false` is false whenever it has a value.
							None => match self.truth(rhs, env) {
								Some(right) if right == result => Value::Bool(Some(result)),
								_ => Value::Bool(None),
							},
						}
					}
					BinOpKind::Concat => {
						let left = self.eval(lhs, env);
						let right = self.eval(rhs, env);
						Value::List(match (left, right) {
							(Value::List(Some(a)), Value::List(Some(b))) => {
								Some(a.iter().chain(b.iter()).copied().collect())
							}
							_ => None,
						})
					}
					BinOpKind::Update => {
						let left = self.eval(lhs, env);
						let right = self.eval(rhs, env);
						self.update(left, right)
					}
					BinOpKind::Add => {
						let left = self.eval(lhs, env);
						match left {
							Value::Path(path) => {
								let right = self.eval(rhs, env);
								Value::Path(match (path, right) {
									(Some(path), Value::Str(Some(text))) => Some(Rc::from(
										normalize(Path::new(&format!("{}{text}", path.display()))),
									)),
									_ => None,
								})
							}
							Value::Str(text) => {
								let right = self.eval(rhs, env);
								Value::Str(match (text, right) {
									(Some(a), Value::Str(Some(b))) => {
										Some(Rc::from(format!("{a}{b}")))
									}
									_ => None,
								})
							}
							left => {
								let right = self.eval(rhs, env);
								arithmetic(kind, &left, &right)
							}
						}
					}
					BinOpKind::Sub | BinOpKind::Mul | BinOpKind::Div => {
						let left = self.eval(lhs, env);
						let right = self.eval(rhs, env);
						arithmetic(kind, &left, &right)
					}
					_ => Value::Unknown,
				}
			}
			ast::Expr::Apply(apply) => {
				let (Some(function), Some(argument)) = (apply.lambda(), apply.argument()) else {
					return Value::Unknown;
				};
				let function = self.eval(function, env);
				let arg = self.expr_thunk(argument, env);
				self.apply(function, arg)
			}
			ast::Expr::CurPos(_) => Value::Unknown,
		}
	}

	/// The value of a condition, when every evaluation gives the same one.
	pub fn truth(&mut self, expr: ast::Expr<'a>, env: EnvId) -> Option<bool> {
		match self.eval(expr, env) {
			Value::Bool(value) => value,
			_ => None,
		}
	}

	/// The value of `e ? a.b`, when it is certain. `?` is false on a value
	/// that is not a set.
	fn has_attr(&mut self, has: ast::HasAttr<'a>, env: EnvId) -> Option<bool> {
		self.has_path(has.expr()?, has.attrpath()?, env)
	}

	/// Whether the value of `base` has the attribute path `path`.
	pub fn has_path(
		&mut self,
		base: ast::Expr<'a>,
		path: ast::Attrpath<'a>,
		env: EnvId,
	) -> Option<bool> {
		let mut value = self.eval(base, env);
		for attr in path.attrs() {
			let name = static_attr(&attr)?;
			let thunk = match &value {
				Value::Set(set) => {
					let set = self.set(*set);
					match set.fields.get(&name) {
						Some(field) => field.thunk,
						None if set.complete => return Some(false),
						None => return None,
					}
				}
				Value::Unknown => return None,
				_ => return Some(false),
			};
			value = self.force(thunk);
		}
		Some(true)
	}

	/// `left == right`, when it is certain: values of different kinds are
	/// unequal (an integer and a float may be equal), literals compare by
	/// value, lists by their elements, and sets by the names they have.
	fn equal(&mut self, left: &Value<'a>, right: &Value<'a>) -> Option<bool> {
		if self.fuel == 0 || self.depth >= MAX_DEPTH {
			return None;
		}
		match (left, right) {
			(Value::Unknown, _) | (_, Value::Unknown) => None,
			(Value::Null, Value::Null) => Some(true),
			(Value::Bool(Some(a)), Value::Bool(Some(b))) => Some(a == b),
			(Value::Int(Some(a)), Value::Int(Some(b))) => Some(a == b),
			(Value::Str(Some(a)), Value::Str(Some(b))) => Some(a == b),
			(Value::List(Some(a)), Value::List(Some(b))) => {
				if a.len() != b.len() {
					return Some(false);
				}
				if a.len() > MAX_ELEMENTS {
					return None;
				}
				self.fuel -= 1;
				self.depth += 1;
				let mut equal = Some(true);
				for (a, b) in a.iter().zip(b.iter()) {
					let (a, b) = (self.force(*a), self.force(*b));
					match self.equal(&a, &b) {
						Some(true) => {}
						// An element before it may fail or never be compared.
						Some(false) => {
							equal = Some(false);
							break;
						}
						None => equal = None,
					}
				}
				self.depth -= 1;
				equal
			}
			(Value::Set(a), Value::Set(b)) => {
				let (a, b) = (self.set(*a), self.set(*b));
				// Derivations compare by their output path.
				let derivation = |set: &SetData| set.fields.contains_key("type");
				if !a.complete || !b.complete || derivation(a) || derivation(b) {
					None
				} else if !a.fields.keys().eq(b.fields.keys()) {
					Some(false)
				} else {
					a.fields.is_empty().then_some(true)
				}
			}
			(a, b) if a.is_number() && b.is_number() => None,
			(a, b) => match (a.describe(), b.describe()) {
				(Some(x), Some(y)) if x != y => Some(false),
				_ => None,
			},
		}
	}

	/// `left // right`.
	fn update(&mut self, left: Value<'a>, right: Value<'a>) -> Value<'a> {
		match (left, right) {
			(Value::Set(l), Value::Set(r)) => {
				let mut data = self.set(l).clone();
				let right = self.set(r).clone();
				data.complete &= right.complete;
				data.fields.extend(right.fields);
				Value::Set(self.new_set(data))
			}
			(Value::Set(l), Value::Unknown) => {
				// The attributes of `l` remain, but `right` may replace them.
				let mut data = self.set(l).clone();
				data.complete = false;
				if !self.lenient {
					let unknown = self.value_thunk(Value::Unknown);
					for field in data.fields.values_mut() {
						field.thunk = unknown;
					}
				}
				Value::Set(self.new_set(data))
			}
			(Value::Unknown, Value::Set(r)) => {
				let mut data = self.set(r).clone();
				data.complete = false;
				Value::Set(self.new_set(data))
			}
			_ => Value::Unknown,
		}
	}

	/// The value of an `if` whose condition is unknown.
	fn join(&mut self, a: Value<'a>, b: Value<'a>) -> Value<'a> {
		match (a, b) {
			(Value::Set(x), Value::Set(y)) if self.lenient => {
				let mut data = self.set(x).clone();
				let other = self.set(y).clone();
				for (name, field) in other.fields {
					data.fields.entry(name).or_insert(field);
				}
				data.complete = false;
				Value::Set(self.new_set(data))
			}
			(Value::Set(s), Value::Unknown) | (Value::Unknown, Value::Set(s)) if self.lenient => {
				Value::Set(s)
			}
			(Value::Path(_), Value::Path(_)) => Value::Path(None),
			(Value::Bool(x), Value::Bool(y)) => Value::Bool(if x == y { x } else { None }),
			(Value::Int(x), Value::Int(y)) => Value::Int(if x == y { x } else { None }),
			(Value::List(x), Value::List(y)) => Value::List(if x == y { x } else { None }),
			(Value::Str(x), Value::Str(y)) => Value::Str(if x == y { x } else { None }),
			(a, b) => match (a.describe(), b.describe()) {
				(Some(x), Some(y))
					if x == y
						&& !matches!(a, Value::Set(_) | Value::Lambda(..) | Value::Builtin(..)) =>
				{
					a
				}
				_ => Value::Unknown,
			},
		}
	}
}

/// For `&&`, `||` and `->`: the value of the left operand that decides the
/// result without evaluating the right one, and that result.
pub fn short_circuit(kind: BinOpKind) -> (bool, bool) {
	match kind {
		BinOpKind::And => (false, false),
		BinOpKind::Or => (true, true),
		_ => (false, true),
	}
}

/// `left kind right` on numbers. An overflow or a division by zero fails, so
/// its result is not known.
fn arithmetic<'a>(kind: BinOpKind, left: &Value<'a>, right: &Value<'a>) -> Value<'a> {
	match (left, right) {
		(Value::Int(a), Value::Int(b)) => Value::Int(a.zip(*b).and_then(|(a, b)| match kind {
			BinOpKind::Add => a.checked_add(b),
			BinOpKind::Sub => a.checked_sub(b),
			BinOpKind::Mul => a.checked_mul(b),
			BinOpKind::Div => a.checked_div(b),
			_ => None,
		})),
		(a, b) if a.is_number() && b.is_number() => Value::Float,
		_ => Value::Unknown,
	}
}

/// The order of two values, when it is certain.
fn compare(left: &Value<'_>, right: &Value<'_>) -> Option<Ordering> {
	match (left, right) {
		(Value::Int(Some(a)), Value::Int(Some(b))) => Some(a.cmp(b)),
		(Value::Str(Some(a)), Value::Str(Some(b))) => Some(a.as_bytes().cmp(b.as_bytes())),
		_ => None,
	}
}

/// The expression inside any parentheses.
pub fn strip_parens(mut expr: ast::Expr<'_>) -> ast::Expr<'_> {
	while let ast::Expr::Paren(paren) = expr {
		match paren.expr() {
			Some(inner) => expr = inner,
			None => break,
		}
	}
	expr
}
