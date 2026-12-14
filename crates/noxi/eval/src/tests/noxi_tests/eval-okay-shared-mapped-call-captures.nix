[
	(builtins.map (throw "unused map function") [])
	(builtins.mapAttrs (throw "unused mapAttrs function") {})
	(builtins.genList (_: throw "unused genList body") 0)
	(builtins.zipAttrsWith (_: _: throw "unused zipAttrsWith body") [])
	(builtins.map (f: f 10) (builtins.map (x: y: x + y) [1 2 3]))
	(builtins.mapAttrs (name: value: name + toString value) { a = 1; b = 2; })
	(builtins.genList (i: i * i) 4)
	(builtins.zipAttrsWith (name: values: name + builtins.concatStringsSep "," (builtins.map toString values)) [
		{ a = 1; b = 2; }
		{ a = 3; }
	])
	(builtins.mapAttrs (key: _: key) { lazy = throw "unused value"; })
	(builtins.zipAttrsWith (key: _: key) [ { lazy = throw "unused list"; } ])
	(builtins.mapAttrs (key: if key == "a" then (_: 1) else (_: 2)) { a = 0; b = 0; })
	(({ z ? a + 1, a, b ? throw "unused", ... }: z) { a = 41; extra = 3; })
	(let choose = flag: value: if flag then 42 else value; in
		if choose false true then choose true (throw "unused argument") + 1 else 0)
	(builtins.tryEval ((x: y: x + y) 1 (throw "forced argument") == 2))
]
