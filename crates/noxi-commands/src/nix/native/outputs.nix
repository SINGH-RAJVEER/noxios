# Applied to a flake by `noxi outputs`: what the schema of one output says
# about the node at `path`. Everything a schema returns is looked at with
# `builtins.tryEval` and by its type. Errors that `tryEval` does not catch end
# the evaluation, and the command then asks for one part at a time.
{
	output,
	path,
	# The parts to look at.
	parts,
	# Look at the children too, or only name them.
	deep,
	# The one check to evaluate, or null for all.
	check,
	# Whether to evaluate checks and derivations.
	evaluate,
	# Without this, an error is not caught, so that its message is seen.
	catch,
	system,
	allSystems,
	legacy,
}:
flake:
let
	inherit (builtins)
		all
		attrNames
		elem
		isAttrs
		isBool
		isList
		isString
		typeOf
		unsafeDiscardStringContext
		;
	try = value: if catch then builtins.tryEval value else builtins.seq value { success = true; inherit value; };
	strings = value: isList value && all isString value;
	types = {
		what = isString;
		shortDescription = isString;
		forSystems = strings;
		isLegacy = isBool;
		isFlakeCheck = isBool;
		derivationAttrPath = value: value == null || strings value;
		children = isAttrs;
		evalChecks = isAttrs;
	};
	field =
		node: name:
		if !(node ? ${name}) then
			{ }
		else
			let
				result = try (
					let
						value = node.${name};
					in
					if types.${name} value then { inherit value; } else { wrong = typeOf value; }
				);
			in
			if result.success then result.value else { threw = true; };
	# Text without its context, which JSON could not carry.
	text = found: if found ? value then { value = unsafeDiscardStringContext found.value; } else found;
	hide = found: if found ? value then { present = true; } else found;

	walk =
		value: names:
		if names == [ ] then
			{ inherit value; }
		else if isAttrs value && value ? ${builtins.head names} then
			walk value.${builtins.head names} (builtins.tail names)
		else
			{ missing = builtins.head names; };

	derivation =
		at: names:
		let
			result = try (
				let
					found = walk flake.outputs.${output} (at ++ names);
				in
				if found ? missing then
					found
				else if isAttrs found.value && found.value.type or null == "derivation" then
					{
						drvPath = unsafeDiscardStringContext found.value.drvPath;
						name = unsafeDiscardStringContext found.value.name;
						# It says itself where it can be built.
						system =
							if isString (found.value.system or null) then unsafeDiscardStringContext found.value.system else null;
					}
				else
					{ wrong = typeOf found.value; }
			);
			forced = try (builtins.deepSeq result.value result.value);
		in
		if result.success && forced.success then forced.value else { threw = true; };

	runCheck =
		value: name:
		let
			result = try (
				let
					outcome = value.${name};
				in
				if isBool outcome then
					(if outcome then "passed" else "failed")
				else
					"wrong ${typeOf outcome}"
			);
		in
		if result.success then result.value else "threw";

	inspect =
		depth: at: node:
		let
			kind = try (typeOf node);
			get = field node;
			want = name: elem name parts;
			systems = get "forSystems";
			isLegacy = get "isLegacy";
			omitted =
				if want "forSystems" && !allSystems && systems ? value && !(elem system systems.value) then
					"system"
				else if want "isLegacy" && !legacy && isLegacy.value or false then
					"legacy"
				else
					null;
			children = get "children";
			checks = get "evalChecks";
			names = get "derivationAttrPath";
		in
		if !kind.success then
			{ threw = true; }
		else if kind.value != "set" then
			{ wrong = kind.value; }
		else
			{
				inherit omitted;
				earlier = node ? derivation;
				fields =
					(if want "forSystems" then { forSystems = systems; } else { })
					// (if want "isLegacy" then { inherit isLegacy; } else { })
					// (
						if omitted != null then
							{ }
						else
							(if want "what" then { what = text (get "what"); } else { })
							// (if want "shortDescription" then { shortDescription = text (get "shortDescription"); } else { })
							// (if want "isFlakeCheck" then { isFlakeCheck = get "isFlakeCheck"; } else { })
							// (if want "derivationAttrPath" then { derivationAttrPath = names; } else { })
							// (if want "children" then { children = hide children; } else { })
							// (if want "evalChecks" then { evalChecks = hide checks; } else { })
					);
				children =
					if omitted != null || !(want "children") || !(children ? value) then
						[ ]
					else if depth > 32 then
						[ { name = "..."; tooDeep = true; } ]
					else
						map (
							name:
							{ inherit name; }
							// (if deep then { node = inspect (depth + 1) (at ++ [ name ]) children.value.${name}; } else { })
						) (attrNames children.value);
				checks =
					if omitted != null || !(want "evalChecks") || !(checks ? value) then
						[ ]
					else if check != null then
						[ { name = check; result = runCheck checks.value check; } ]
					else
						map (
							name:
							{ inherit name; }
							// (if evaluate then { result = runCheck checks.value name; } else { })
						) (attrNames checks.value);
				derivation =
					if omitted == null && evaluate && want "derivationAttrPath" && names.value or null != null then
						derivation at names.value
					else
						null;
			};
	root = flake.outputs.schemas.${output}.inventory flake.outputs.${output};
in
inspect 0 path (builtins.foldl' (node: name: node.children.${name}) root path)
