//! What the abstract evaluator knows about the builtins: how many arguments
//! each one takes, what kind of value it returns and which arguments it
//! always evaluates.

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

/// Whether a call of `name` with all its arguments evaluates argument `index`.
pub fn evaluates(name: &str, index: usize) -> bool {
	match name {
		"abort" | "attrNames" | "attrValues" | "baseNameOf" | "ceil" | "concatLists" | "dirOf"
		| "floor" | "fromJSON" | "functionArgs" | "head" | "import" | "isAttrs" | "isBool"
		| "isFloat" | "isFunction" | "isInt" | "isList" | "isNull" | "isPath" | "isString"
		| "length" | "listToAttrs" | "readDir" | "readFile" | "stringLength" | "tail" | "throw"
		| "toJSON" | "toString" | "typeOf" => index == 0,
		"add" | "sub" | "mul" | "div" | "bitAnd" | "bitOr" | "bitXor" | "compareVersions"
		| "concatStringsSep" | "elemAt" | "getAttr" | "hasAttr" | "intersectAttrs" | "lessThan"
		| "removeAttrs" | "seq" | "deepSeq" | "trace" | "warn" => index < 2,
		"addErrorContext" | "all" | "any" | "catAttrs" | "concatMap" | "elem" | "filter"
		| "groupBy" | "map" | "mapAttrs" | "partition" | "sort" => index == 1,
		"foldl'" => index == 2,
		_ => false,
	}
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
