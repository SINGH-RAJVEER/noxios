# One group of members of the root cargo workspace, as a package sees it: the
# members of the group and those they depend on, the root manifest without the
# others, and Cargo.lock without the packages only the others use. A package
# then does not rebuild when the sources of the members it does not build
# change.
{
	lib,
	# Whether the member at this path, as the root manifest lists it, is in the
	# group.
	member,
}:
let
	manifestText = builtins.readFile ../Cargo.toml;
	members = (builtins.fromTOML manifestText).workspace.members;
	nameOf = path: (builtins.fromTOML (builtins.readFile (../. + "/${path}/Cargo.toml"))).package.name;
	# The group, and every member it depends on by path.
	kept = builtins.filter (path: used ? ${nameOf path}) members;
	dropped = builtins.filter (path: !(used ? ${nameOf path})) members;

	# Packages name what they build, so no default members are needed, and the
	# listed ones may all be dropped.
	withoutDefaults = lib.concatStrings (
		builtins.filter builtins.isString (builtins.split "default-members = \\[[^]]*]\n" manifestText)
	);
	manifest =
		builtins.replaceStrings (map (path: "\t\"${path}\",\n") dropped) (map (_: "") dropped)
			withoutDefaults;

	lockText = builtins.readFile ../Cargo.lock;
	packages = (builtins.fromTOML lockText).package;
	byName = builtins.groupBy (package: package.name) packages;
	entry = package: {
		key = "${package.name} ${package.version}";
		inherit package;
	};
	# "name", or "name version" when the lock holds several versions.
	resolve =
		reference:
		let
			parts = lib.splitString " " reference;
			candidates = byName.${builtins.head parts};
		in
		if builtins.length parts == 1 then
			builtins.head candidates
		else
			lib.findFirst (package: package.version == builtins.elemAt parts 1) (throw "Cargo.lock: no ${reference}") candidates;
	closure = builtins.genericClosure {
		startSet = map (path: entry (resolve (nameOf path))) (builtins.filter member members);
		operator = item: map (reference: entry (resolve reference)) (item.package.dependencies or [ ]);
	};
	# By "name version", and by name for the members.
	used = lib.genAttrs (lib.concatMap (item: [
		item.key
		item.package.name
	]) closure) (_: true);

	# Keep Cargo's own text of each entry. The blocks and the parsed packages
	# are in the same order.
	blocks = builtins.filter builtins.isString (builtins.split "\n\\[\\[package]]\n" lockText);
	header = builtins.head blocks;
	lock =
		assert builtins.length blocks == builtins.length packages + 1;
		header
		+ lib.concatMapStrings (pair: "\n[[package]]\n${pair.fst}") (
			builtins.filter (pair: used ? "${pair.snd.name} ${pair.snd.version}") (
				lib.zipLists (builtins.tail blocks) packages
			)
		);
in
{
	inherit lock;
	members = kept;
	# Shell commands that put both files at the root of an unpacked source. The
	# lock can list dependencies that only the other members' features enable,
	# so it must be writable: the offline build drops them.
	install = ''
		install -m 644 ${builtins.toFile "Cargo.toml" manifest} Cargo.toml
		install -m 644 ${builtins.toFile "Cargo.lock" lock} Cargo.lock
	'';
}
