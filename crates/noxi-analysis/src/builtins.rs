//! What the abstract evaluator knows about the builtins: how many arguments
//! each one takes, what kind of value it returns, which arguments it always
//! evaluates and what these must be.

/// The builtin functions and how many arguments they take. Builtins behind an
/// experimental feature or a setting (`getFlake`, `currentSystem`) are left
/// out, because whether they exist is not known.
const FUNCTIONS: &[(&str, usize)] = &[
	("abort", 1),
	("add", 2),
	("addDrvOutputDependencies", 1),
	("addErrorContext", 2),
	("all", 2),
	("any", 2),
	("appendContext", 2),
	("attrNames", 1),
	("attrValues", 1),
	("baseNameOf", 1),
	("bitAnd", 2),
	("bitOr", 2),
	("bitXor", 2),
	("break", 1),
	("catAttrs", 2),
	("ceil", 1),
	("compareVersions", 2),
	("concatLists", 1),
	("concatMap", 2),
	("concatStringsSep", 2),
	("convertHash", 1),
	("deepSeq", 2),
	("dirOf", 1),
	("div", 2),
	("elem", 2),
	("elemAt", 2),
	("fetchGit", 1),
	("fetchTarball", 1),
	("fetchurl", 1),
	("filter", 2),
	("findFile", 2),
	("floor", 1),
	("foldl'", 3),
	("fromJSON", 1),
	("fromTOML", 1),
	("functionArgs", 1),
	("genList", 2),
	("genericClosure", 1),
	("getAttr", 2),
	("getContext", 1),
	("getEnv", 1),
	("groupBy", 2),
	("hasAttr", 2),
	("hasContext", 1),
	("hashFile", 2),
	("hashString", 2),
	("head", 1),
	("import", 1),
	("intersectAttrs", 2),
	("isAttrs", 1),
	("isBool", 1),
	("isFloat", 1),
	("isFunction", 1),
	("isInt", 1),
	("isList", 1),
	("isNull", 1),
	("isPath", 1),
	("isString", 1),
	("length", 1),
	("lessThan", 2),
	("listToAttrs", 1),
	("map", 2),
	("mapAttrs", 2),
	("match", 2),
	("mul", 2),
	("parseDrvName", 1),
	("partition", 2),
	("path", 1),
	("pathExists", 1),
	("placeholder", 1),
	("readDir", 1),
	("readFile", 1),
	("readFileType", 1),
	("removeAttrs", 2),
	("replaceStrings", 3),
	("seq", 2),
	("sort", 2),
	("split", 2),
	("splitVersion", 1),
	("storePath", 1),
	("stringLength", 1),
	("sub", 2),
	("substring", 3),
	("tail", 1),
	("throw", 1),
	("toFile", 2),
	("toJSON", 1),
	("toString", 1),
	("toXML", 1),
	("trace", 2),
	("traceVerbose", 2),
	("tryEval", 1),
	("typeOf", 1),
	("unsafeDiscardOutputDependency", 1),
	("unsafeDiscardStringContext", 1),
	("unsafeGetAttrPos", 2),
	("warn", 2),
	("zipAttrsWith", 2),
];

/// A builtin function by the name it has in `builtins`, with its arity.
pub fn function(name: &str) -> Option<(&'static str, usize)> {
	let at = FUNCTIONS
		.binary_search_by_key(&name, |(name, _)| name)
		.ok()?;
	Some(FUNCTIONS[at])
}

/// Every known builtin function.
pub fn functions() -> impl Iterator<Item = &'static str> {
	FUNCTIONS.iter().map(|(name, _)| *name)
}

/// The kind of value a builtin always returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
	Bool,
	Int,
	Str,
	List,
	Set,
}

/// The kind of every value `name` returns, if it is always the same.
pub fn result(name: &str) -> Option<Kind> {
	Some(match name {
		"all" | "any" | "elem" | "hasAttr" | "hasContext" | "isAttrs" | "isBool" | "isFloat"
		| "isFunction" | "isInt" | "isList" | "isNull" | "isPath" | "isString" | "lessThan"
		| "pathExists" => Kind::Bool,
		"bitAnd" | "bitOr" | "bitXor" | "ceil" | "compareVersions" | "floor" | "length"
		| "stringLength" => Kind::Int,
		"addDrvOutputDependencies"
		| "appendContext"
		| "baseNameOf"
		| "concatStringsSep"
		| "convertHash"
		| "getEnv"
		| "hashFile"
		| "hashString"
		| "placeholder"
		| "readFile"
		| "readFileType"
		| "replaceStrings"
		| "storePath"
		| "substring"
		| "toFile"
		| "toJSON"
		| "toString"
		| "toXML"
		| "typeOf"
		| "unsafeDiscardOutputDependency"
		| "unsafeDiscardStringContext" => Kind::Str,
		"attrNames" | "attrValues" | "catAttrs" | "concatLists" | "concatMap" | "filter"
		| "genList" | "genericClosure" | "map" | "sort" | "split" | "splitVersion" | "tail" => Kind::List,
		"fromTOML" | "functionArgs" | "getContext" | "groupBy" | "intersectAttrs"
		| "listToAttrs" | "mapAttrs" | "parseDrvName" | "partition" | "readDir" | "removeAttrs"
		| "tryEval" | "zipAttrsWith" => Kind::Set,
		_ => return None,
	})
}

/// When a call of a builtin with all its arguments evaluates one of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum When {
	Always,
	/// If the list in this argument has an element.
	NonEmpty(usize),
	/// Not in every call, or only to look at how it fails.
	Unknown,
}

/// The kinds of values that a builtin takes for an argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accepts {
	Any,
	Set,
	List,
	/// Also a set with `__functor`.
	Function,
	/// Not a set with `__functor`.
	Lambda,
	Integer,
	Number,
	/// Only a string.
	Str,
	/// What can be interpolated: a string, a path, or a set with
	/// `__toString` or `outPath`.
	Text,
	/// The same and `null`, Booleans, numbers and lists.
	Printable,
	/// Anything but a function.
	Json,
	/// A string or a set.
	StrOrSet,
	/// A string, a path or a set.
	Tree,
}

impl Accepts {
	/// What it is, for a message.
	pub fn describe(self) -> &'static str {
		match self {
			Accepts::Any => "any value",
			Accepts::Set => "a set",
			Accepts::List => "a list",
			Accepts::Function | Accepts::Lambda => "a function",
			Accepts::Integer => "an integer",
			Accepts::Number => "a number",
			Accepts::Str => "a string",
			Accepts::Text => "a string, a path or a set with `outPath` or `__toString`",
			Accepts::Printable => "a value that can become a string",
			Accepts::Json => "a value without functions",
			Accepts::StrOrSet => "a string or a set",
			Accepts::Tree => "a string, a path or a set",
		}
	}
}

/// When a call of `name` with all its arguments evaluates argument `index`,
/// and what the argument must be then. Every row was compared with CppNix
/// 2.35.2 for each kind of value.
pub fn argument(name: &str, index: usize) -> (When, Accepts) {
	use Accepts::*;
	let accepts: &[Accepts] = match name {
		"abort"
		| "addDrvOutputDependencies"
		| "baseNameOf"
		| "dirOf"
		| "import"
		| "pathExists"
		| "readDir"
		| "readFile"
		| "readFileType"
		| "storePath"
		| "stringLength"
		| "throw"
		| "unsafeDiscardOutputDependency"
		| "unsafeDiscardStringContext" => &[Text],
		"add" | "div" | "mul" | "sub" => &[Number, Number],
		"all" | "any" | "concatMap" | "groupBy" | "partition" | "zipAttrsWith" => &[Function, List],
		"appendContext" => &[Str, Set],
		"attrNames" | "attrValues" | "convertHash" | "genericClosure" | "path" => &[Set],
		"bitAnd" | "bitOr" | "bitXor" => &[Integer, Integer],
		"break" | "isAttrs" | "isBool" | "isFloat" | "isFunction" | "isInt" | "isList"
		| "isNull" | "isPath" | "isString" | "toXML" | "typeOf" => &[Any],
		"catAttrs" => &[Str, List],
		"ceil" | "floor" => &[Number],
		"compareVersions" | "hashString" | "match" | "split" | "toFile" => &[Str, Str],
		"concatLists" | "head" | "length" | "listToAttrs" | "tail" => &[List],
		"concatStringsSep" => &[Str, List],
		"deepSeq" | "lessThan" | "seq" | "trace" => &[Any, Any],
		"elemAt" => &[List, Integer],
		"fetchGit" => &[Tree],
		"fetchTarball" | "fetchurl" => &[StrOrSet],
		"filter" | "map" | "sort" if index == 0 => return (When::NonEmpty(1), Function),
		"elem" if index == 0 => return (When::NonEmpty(1), Any),
		"elem" | "filter" | "map" | "sort" => &[Any, List],
		"findFile" => &[List, Str],
		"foldl'" => &[Function, Any, List],
		"fromJSON" | "fromTOML" | "getContext" | "getEnv" | "hasContext" | "parseDrvName"
		| "placeholder" | "splitVersion" => &[Str],
		"functionArgs" => &[Lambda],
		"genList" => &[Function, Integer],
		"getAttr" | "hasAttr" | "unsafeGetAttrPos" => &[Str, Set],
		"hashFile" => &[Str, Text],
		"intersectAttrs" => &[Set, Set],
		"addErrorContext" | "mapAttrs" | "traceVerbose" if index == 0 => {
			return (When::Unknown, Any);
		}
		"addErrorContext" | "traceVerbose" => &[Any, Any],
		"mapAttrs" => &[Any, Set],
		"removeAttrs" => &[Set, List],
		"replaceStrings" => &[List, List, Str],
		"substring" => &[Integer, Integer, Text],
		"toJSON" => &[Json],
		"toString" => &[Printable],
		"warn" => &[Str, Any],
		_ => return (When::Unknown, Any),
	};
	match accepts.get(index) {
		Some(accepts) => (When::Always, *accepts),
		None => (When::Unknown, Any),
	}
}

/// What each element of the list in argument `index` must be, for builtins
/// that evaluate all of them.
pub fn elements(name: &str, index: usize) -> Option<Accepts> {
	Some(match (name, index) {
		("concatLists", 0) => Accepts::List,
		("concatStringsSep", 1) => Accepts::Text,
		("catAttrs" | "zipAttrsWith", 1) | ("listToAttrs", 0) => Accepts::Set,
		("removeAttrs", 1) | ("replaceStrings", 0) => Accepts::Str,
		("toString", 0) => Accepts::Printable,
		_ => return None,
	})
}

#[cfg(test)]
mod tests {
	#[test]
	fn functions_are_sorted_builtins() {
		assert!(super::FUNCTIONS.is_sorted_by_key(|(name, _)| name));
		for name in super::functions() {
			let global = noxi_eval::global_builtin_names().contains(&name);
			let prefixed = format!("__{name}");
			assert!(
				crate::scope::is_global(if global { name } else { &prefixed }),
				"{name}"
			);
		}
	}
}
