# The parts of nixpkgs' lib that the project loader of noxi uses, and a module
# system with just the options the tests set.
rec {
	splitString = separator: text: builtins.filter builtins.isString (builtins.split separator text);
	concatStringsSep = builtins.concatStringsSep;
	hasPrefix = prefix: text: builtins.substring 0 (builtins.stringLength prefix) text == prefix;
	hasSuffix = suffix: text: let n = builtins.stringLength text; m = builtins.stringLength suffix; in n >= m && builtins.substring (n - m) m text == suffix;
	removePrefix = prefix: text: if hasPrefix prefix text then builtins.substring (builtins.stringLength prefix) (builtins.stringLength text) text else text;
	optionalString = condition: text: if condition then text else "";
	optional = condition: item: if condition then [ item ] else [ ];
	concatLists = builtins.concatLists;
	concatMap = builtins.concatMap;
	mapAttrsToList = f: set: map (name: f name set.${name}) (builtins.attrNames set);
	mkDefault = value: value;
	mkForce = value: { force = value; };
	evalModules = { modules, specialArgs ? { }, ... }: let
		load = module: let
			value = if builtins.isPath module || builtins.isString module then import module else module;
			set = if builtins.isFunction value then value (specialArgs // { inherit config lib pkgs; }) else value;
		in [ (set // (set.config or { })) ] ++ builtins.concatMap load (set.imports or [ ]);
		all = builtins.concatMap load modules;
		lib = import ./.;
		pkgs = builtins.head (builtins.concatMap (m: if m ? _module then [ m._module.args.pkgs ] else [ ]) all);
		lists = map (m: m.packages or [ ]) all;
		forced = builtins.filter builtins.isAttrs lists;
		config = {
			packages = if forced != [ ] then (builtins.head forced).force else builtins.concatLists lists;
			scripts = builtins.foldl' (a: m: a // (m.scripts or { })) { } all;
			overlays = [ ];
		};
	in { inherit config; };
}
