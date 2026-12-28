# Static analysis and editor support

noxi checks Nix code without evaluating it. Four noxi-native commands share one analysis built on the evaluator's own parser and its name resolution rules, so what they say agrees with what evaluation does.

```
noxi lint [--json] [--only CODE[,CODE...]] PATH...
noxi names [--json] FILE:LINE:COLUMN
noxi fix --with [--style inherit|select] [--write] FILE[:LINE:COLUMN]
noxi lsp
```

Lines and columns are 1-based, and columns count characters. None of these commands exist in CppNix, and none of them change the output of the compatibility commands.

## Name resolution: `noxi names`

`noxi names FILE:LINE:COLUMN` explains the name at a position. For a use of a name it says which binding, builtin or `with` supplies it, which other bindings and `with` scopes it shadows, and why that one won. The rules are the compiler's:

- A lexical binding (`let`, `rec { }`, a function argument or formal) always takes precedence over `with`, however the two are nested.
- The builtins that are in scope without `builtins.` (`true`, `null`, `map`, `import`, `toString`) are bindings of the outermost scope, so they also win over every `with`. `with { map = 1; }; map` is the builtin. The other builtins are there with two underscores, such as `__add`. Any other `__name`, such as `__map` or the `__splicedPackages` of Nixpkgs, is an ordinary name that a `with` can supply.
- Among `with` scopes, the innermost one whose set has the attribute supplies it. The command names that scope when the file shows it: `with a; with b; [ x y ]` with `a = { x = 1; }` and `b = { y = 2; }` written out, or read by `import` from a literal path. A set the file does not give, such as a function argument, may have any attribute, so the command then lists the `with` scopes that could supply the name, innermost first, and the ones that cannot, with the reason. When every set is known and none has the name, it says that evaluation fails.
- `inherit x;` in a `let` or `rec { }` reads `x` outside it; `inherit (e) x;` evaluates `e` inside it.
- Several definitions of one attribute are one set. When the first is a `rec { }` literal, the later ones join its scope: `d` is in scope in `{ a = rec { b = d; }; a.d = 2; }`. The `rec` of a later definition has no effect.

```
$ noxi names names.nix:7:3
`a` at names.nix:7:3
resolved: the first of these `with` sets that has attribute `a` supplies it:
  1. `with pkgs;` at names.nix:6:1
  2. `with lib;` at names.nix:5:1
if none of them has it, evaluating `a` fails with "undefined variable 'a'"
why: no lexical binding or builtin named `a` is in scope, so the innermost `with` whose set has the attribute supplies it; the file does not say which attributes these sets have, only evaluating them does
```

On the name of a binding, the command lists its uses, the outer bindings and `with` scopes it shadows, and the inner `with` scopes it takes precedence over at its uses. `--json` prints the same facts as an object. The command exits with 1 when there is no name at the position or the file does not parse, and with 2 for a malformed argument.

`noxi lint` warns with `ambiguous-with` at each use of a name that more than one nested `with` could supply and whose sets the file does not give. No command evaluates the sets to find out, so for `with pkgs; with lib;` in a file that takes both as arguments the answer stays open.

### Rewriting `with`: `noxi fix --with`

`noxi fix --with FILE` rewrites each `with` of the file into explicit names; with a position, only the innermost `with` around it. The inherit style, the default, turns `with lib; body` into `let inherit (lib) a b; in body`, naming exactly the names of the body that come from that `with`. The select style replaces each such use with `lib.a`. The result goes to standard output, or into the file with `--write`. A `with` from which no name comes is removed. Where nested sets are known, each name goes to the set that supplies it. Rewrites that touch the same text, as in `with (with l; c); d`, are applied one after the other. Comments in the replaced text are kept, and a rewrite that would lose one is refused.

`--write` writes a new file beside the old one, syncs it and renames it over the old one, so the file is at every moment either the old or the new version. It follows a symbolic link to the real file, keeps the owner and the permission bits, and refuses when the file may not be written, changed after it was read, or the new one cannot be written in full. Ctrl-C or another signal stops the command before or after the replacement, so it leaves no temporary file; only `SIGKILL` or a crash of the machine can leave one, named `.FILE.noxi-PID-N`. Other hard links to the file keep the old text, and access control lists and extended attributes are not copied.

The rewrite keeps the meaning of the code, and it refuses when it could not:

- A name that another `with` could also supply, and whose set the file does not give, is ambiguous. Binding it lexically would also make it win over an inner `with` that supplied it before. The command keeps the `with` and names the other candidate.
- In the inherit style, the set expression is evaluated inside the new `let`, so it must not use a name the rewrite binds.
- In the select style, the set must be a plain name or attribute path that means the same set at every use, and a name read by `inherit x;` cannot be qualified.
- `fetchTree`, `__getFlake`, `__fetchClosure`, `__outputOf`, `__parseFlakeRef` and `__flakeRefToString` are builtins only with their experimental features, and otherwise come from the `with`. `noxi names` and `noxi lint` count them as builtins; the rewrite refuses a `with` that has one in its body.

Refusals are printed per `with` on standard error, and the command then exits with 1. The other `with` scopes of the file are still rewritten. A rewrite moves code, so the positions that `__curPos` and `builtins.unsafeGetAttrPos` return can change. The tests evaluate each file before and after the rewrite with `noxi eval` and compare the values.

## Optional static checking

`noxi lint` reports shape errors that are certain whenever the code holding them is evaluated, before the branch that holds them runs. It evaluates abstractly: values are shapes (an integer, a string, a set and which attributes it has, a function and its formals), and anything the analysis cannot know without running the program is unknown. Function arguments being checked, dynamic attribute names that cannot be worked out, sets merged with an unknown set and the values of most builtins are unknown. Calls of functions written in the file or in a file it imports, `let` and `rec` bindings, `__overrides`, `//` of known sets, `import` of literal paths and names from a `with` whose sets are known are followed. Of a builtin the analysis knows the arity and, where it is always the same, the kind of the result: `toString x` is a string and `attrNames s` a list. The results of `length`, `attrNames`, `elem`, `hasAttr`, `head` and the type predicates are worked out for known arguments. Option types of NixOS modules are not checked. A file meant for `scopedImport` gets `undefined-variable` for the names its caller adds, because the file does not say which they are. Unknown values never produce a diagnostic, so dynamic code is not reported.

Code that a condition keeps from being evaluated is not an error. The analysis works out conditions where the operands are known: `?`, `==`, `!=`, comparisons of integers, `!`, `&&`, `||` and `->`. An operator whose function the file binds itself, such as `-` where `__sub` is bound, has an unknown result. The analysis follows each finding outwards through what is around it: the branches of `if`, the body of `assert`, the right operands of `&&`, `||` and `->`, an attribute whose dynamic name may be `null`, and calls. A function is entered with the arguments of the call, so `f = c: s: if c then s else ""` guards `s` and `f = c: s: s` does not. It also follows names: a condition or the guarded code may be a `let` binding, and a binding is guarded only when all its uses are. One use that nothing guards is enough for an error, in whatever order the uses are and through however many bindings, and so are uses in both branches of one condition.

Two rules hold for every note. "It is not evaluated" is said only if no evaluation with the values in the file gets there. A condition tests a value only if its result says something about that value: `s ? a` and `s.a != null` test `s.a`, `s == null` and `isAttrs s` test `s` and everything in it, and `s.b == 1` or `s ? b` say nothing about `s.a`. `s ? a.b` evaluates `s.a`, and `s ? a` does not. A name is the binding that it refers to: a test of `cfg` in a helper function is one of the `cfg` around the helper, unless the helper has a `cfg` of its own.

Two uses in both branches of one condition need no guard, because one of them is always evaluated. That holds only if it is one evaluation of the condition. Two conditions are the same one if they have the same text apart from spaces and comments outside strings, if each name in them refers to the same binding or comes from the same `with` scopes, and, when a name is bound in a function, if it is the same call of that function. In `mk = strict: { a = if cfg ? port || strict then port else 0; b = if cfg ? port || strict then 0 else port; }`, the uses `(mk true).a` and `(mk false).b` read two conditions, so both are warnings.

The search has limits, and a note says "the analysis stopped" where one ends it. It follows 4096 ways from one place, 8 calls deep, compares up to 4096 cases of the conditions on them, and tells apart 24 nested parts of a value. The result is a warning then.

| What keeps the code from being evaluated | Reported as |
|---|---|
| A test of the same value that certainly rules the code out | nothing |
| A test of the same value that the analysis cannot decide | warning |
| Something else that is constantly false; or nothing reads the code, because it is in a `let` binding without uses, an attribute that the file selects around, as in `{ a = x.y; b = 1; }.b`, an argument that the called function does not use, also one that only the default of a formal would read when the call passes that formal, or the default in `s.a or default` where `s` has `a` | warning |
| Another attribute of the same set that tests the same value, is not certainly true, and may be read by code that the analysis does not see, such as `enable = x != null;` beside `script = "${x}";` | warning |
| The analysis does not know the function that gets the code as an argument, and another argument is false or tests the same value. Only for the names `mkIf`, `optional`, `optionals`, `optionalString` and `optionalAttrs` does it assume the usual meaning | nothing if the first argument is a false test of the same value, else warning |
| A condition that holds, or something else that the analysis cannot decide | error |

A warning says which condition it is about, and says so when the analysis cannot decide it. An error means that the code certainly fails if it is evaluated, not that something evaluates it: an attribute or list element nobody reads can hold one, and so can an attribute of what a function returns when the caller selects another. One case is not told apart. Something that is evaluated before the fault may `throw`, and a `tryEval` around both catches that but not the fault. The checks see a call of `throw` or `abort` that is written as an earlier operand, argument, element, attribute name or interpolation, and not one behind a name.

The body of a function is checked for every argument, and again for each call whose arguments are known, up to three calls deep. The function may be in the file or in one that it imports: `import ./g.nix { cfg = { prot = 1; }; }` is an error when `g.nix` is `{ cfg }: cfg.port`. A fault that only those arguments cause is reported at the call, with the place in the function. It is an error when the analysis finds a way that evaluating the call certainly takes to the fault: through the branch of a condition that is known, the body of an assertion that is known to hold, an operator that the file does not bind itself, an attribute or an element that is read, a `with`, or another function that it knows. Where that is not certain, for example after a condition or an assertion that only evaluation decides, or after a `throw` in the operand before it, it is a warning for a function in the same file and nothing for one in another file, because libraries return attributes that are not meant for every argument. A fault that an imported file has whatever its arguments are is reported for that file, not for the ones that import it.

These checks read at most 4 MB of code for the calls in one file and 1 MB of other files, counting code again each time it is read, also when it is read to find the faults that an imported file has by itself. Calls after that are checked only for the names of their arguments, and a fault in another file is not reported if the analysis had to stop before it knew whether that file has it by itself.

`callPackage ./p.nix { ... }` is an error when the function does not accept one of the arguments in the set, also if more arguments follow, as in `callPackage ./p.nix { ... } { ... }`, which go to what the function returns and are not checked. The file seldom says what `callPackage` is, so the analysis takes it for the one of Nixpkgs, which adds arguments but passes all of these on; the note says so. A `callPackage` that the file defines is followed like any other function.

An argument of a builtin is checked if every call evaluates it, as in `head null`, `map (x: x) { }` or `elemAt [ 1 ] 1`. For each builtin and each kind of value the accepted kinds are those of CppNix 2.35.2: `toString` takes a list and `null` but no set without `outPath` or `__toString`, `map` a set with `__functor`, `stringLength` a path, and `substring` no float. The elements of the lists for `concatStringsSep`, `concatLists`, `catAttrs`, `removeAttrs`, `listToAttrs`, `toString`, `zipAttrsWith` and the first one of `replaceStrings` are checked too. What a call evaluates only for some arguments is reported only when it does: `map 1 [ ]` is valid. Not checked are the comparison function of `sort`, the attributes that `genericClosure`, `path`, `convertHash` and the fetchers read, functions deep in the argument of `toJSON`, and the elements of lists that are compared.

`map`, `filter`, `foldl'`, `concatMap`, `partition`, `groupBy`, `any`, `all`, `genList` and `mapAttrs` call a function, which is checked with the first eight elements that are known, and with the first one for `any` and `all`, which may stop there. `filter (x: x.ok) [ { } ]` is an error. `map`, `genList` and `mapAttrs` do not evaluate these calls themselves, so `map (x: x.ok) [ { } ]` is a warning: `length` of it is 1.

A name that no binding, builtin or `with` can supply is always an error, because the evaluator rejects the whole file.

| Code | Reported when |
|---|---|
| `undefined-variable` | No binding, builtin or `with` supplies a name, or the sets of all `with` scopes around it are known and none has it. |
| `missing-attribute` | A selection or `inherit (s)` reads an attribute a set certainly lacks. A misspelling of a known attribute is suggested with a repair. `s.x or d` and `s ? x` are never reported. |
| `select-non-set` | An attribute is selected from a number, string, list, path, function, Boolean or null, or a name is looked up in a `with` that has one. `with 1; 2` is valid, because nothing is looked up. |
| `invalid-attribute-name` | The name in `{ ${n} = 1; }`, `s.${n}` or `s ? ${n}` is not a string. `null` is allowed in a definition, where it leaves the attribute out. |
| `not-a-function` | Something that is not a function is called, including a set without `__functor` whose attributes are all known. |
| `missing-argument`, `unexpected-argument`, `invalid-argument` | A function with a formal argument set is called with a set that lacks a required formal, has an attribute the function does not accept (no `...`), or with a value that is not a set. The function and the argument must both be known; `callPackage` may be unknown. `invalid-argument` is also a builtin with an argument of a kind it rejects, an empty list for `head` or `tail`, or an index of `elemAt` outside the list. |
| `invalid-operand` | `+`, `-`, `*`, `/`, `++`, `//`, `&&`, `\|\|`, `->`, `!`, unary `-`, or the condition of `if` or `assert` gets a value of a kind it rejects, or `<`, `<=`, `>`, `>=` or `lessThan` compares values of different kinds, or sets, functions, Booleans or `null`. |
| `invalid-interpolation` | An interpolation inserts a value that cannot become a string: a number, Boolean, null, list, function, or a set without `outPath` or `__toString`. |

Errors are printed as `file:line:column: error[code]: message` with the source line, notes and the repair, or as one JSON object with `--json`. Control characters in the source are shown as visible symbols. The command exits with 1 when it reports an error, and with 0 when it reports only warnings. Directories are searched for `.nix` files, each real directory once even when symbolic links lead to it again.

A file in which a carriage return without a line feed ends a line gets a `parse-error` after a `#` comment that ends that way. The evaluator accepts such a file.

Evaluation per checked expression is bounded, and running out of steps makes a value unknown, never an error. A list of more than 64 elements is unknown to the builtins that look at each element, and `callPackage`, `mkIf` and the like are recognised only by these names.

### Results on Nixpkgs

On the pinned Nixpkgs, `noxi lint` reports two errors in the 342 files of `lib/` and `pkgs/top-level/`, and both are real: `noxi eval --impure` fails on each when it is evaluated. Laziness has kept them from failing so far.

| Place | Error |
|---|---|
| `lib/network/internal.nix:109` | `"${ipv6Pieces}"` interpolates the integer `ipv6Pieces = 8` in a `throw` message, so the message itself would fail. |
| `pkgs/top-level/release-cross.nix:205` | `systems.examples.iphone32` was removed (the evaluator suggests `iphone64`). |

A third fault is a warning: `lib/tests/misc.nix:4701` uses `types.null`, which does not exist, but only in the argument of a `lib.functionArgs`, which does not evaluate it as long as the function has a `__functionArgs`. It has one, and the note says so.

Over all 44,714 files of `lib/`, `pkgs/` and `nixos/`, the checks report 16 errors, and each is a real error in code that is rarely evaluated: stale calls of `cc-wrapper` in `pkgs/stdenv/nix/default.nix` (three missing and two unexpected arguments), `findLhs2TeXIncludes` called without its `lib` formal, four NixOS tests whose fallback `import ../.. { inherit system config; }` passes `config` to `nixos/default.nix`, which does not accept it, `passExtensions.tomb` where the attribute is `pass-tomb`, the name `strict` in `nixos/maintainers/option-usages.nix`, which neither the file nor the `lib` of its `with` has, `config.config` on a set without it in `nixos/lib/eval-cacheable-options.nix`, and `"${dataDir}".d` in `nixos/modules/services/misc/errbot.nix`, which selects from a string ("expected a set but found a string"). On this code there are no false positives. The test `nixpkgs_lib_and_top_level_have_no_false_positives` checks on every run with `NOXI_NIXPKGS` that these are the only errors. Two of the warnings are about `pkgs/games/openra_2019/packages.nix:120` and `:121`, which call `buildOpenRAEngine` and `buildOpenRAMod` with arguments that these do not accept, so what they return fails. The same files get 11,506 `ambiguous-with` warnings. The files with the most are `perl-packages.nix` (3,271), `networkd.nix` (1,581), `common-config.nix` (1,206), `all-packages.nix` (615) and `network-interfaces.nix` (444), where several `with` scopes cover the whole file, or a top-level `with pkgs;` or `with self;` encloses inner ones. In `aocd = with python3Packages; toPythonApplication aocd;`, for example, `aocd` is `python3Packages.aocd` only if that set has it, and `pkgs.aocd` otherwise.

## Shell code in Nix strings

`noxi lint` finds `${...}` that the author probably meant for the shell but Nix reads as an interpolation, and shows the escape: `''${...}` in an indented string and `\${...}` in a quoted string. It reports only strong evidence, where Nix cannot accept what the shell syntax becomes or turns it into something no Nix author writes in an interpolation. It is an error when evaluation fails there, and a warning when Nix accepts the code and the string only comes out different from what was meant:

- `${1}` is an interpolated integer, which fails.
- `${var:-default}` and the other `:-`, `:=`, `:?`, `:+` forms are URI literals to Nix, so the string contains the plain text `var:-default` without `${` and `}` (a warning). A name with an underscore cannot start a URI, so `${MY_VAR:-default}` is a function, which cannot be interpolated (an error).
- `${!name}` is a negated Boolean, `${arr[0]}` a function call with a list, and `${var/a/b}` a relative path that is copied to the store. The last two are warnings unless evaluating them certainly fails. A relative path that exists, as in `perl ${rpm/prog.pl}`, is one that the author meant, so nothing is reported.
- `${HOME}` and other upper-case names are errors when no binding or `with` supplies them, and warnings in a phase, hook or script when only a `with` could.
- `${f}` in any case is reported when the same string sets `f` for the shell, as in `for f in *; do echo ${f}; done` or `dest=$out/lib; mkdir -p ${dest}`: as an error when Nix has no such name, and as a warning when only a `with` could supply it and the shell sets it before the use. `name=${name}` passes the Nix value on, so it is not reported.
- `${NAME-}`, `${NAME-word}`, `${NAME+word}`, `${NAME?word}` and `${name//pattern/word}` are operators or names to Nix. They are reported on the same evidence, and `${name-}` and a `//` followed by a path always, because no Nix author writes them. `${gtk-doc}` with a package of that name is left alone.
- In a file that does not parse, `${#arr[@]}`, `${@}`, `${var%suffix}` and the other bash expansions that are not Nix syntax are explained next to the syntax error. Expansions in such a file that Nix can parse are pointed out as warnings, not blamed for the error.

Code in another language is not taken for shell code. What decides is, in this order, the `#!` line of the string (`env`, `nix-shell -i` and `#!${pkgs.nodejs}/bin/node` are understood), the extension of the file it is written to (`writeScript "x.js"`, `etc."x.py".text`), and the name of the attribute or function that gets it. The attributes that hold shell code are `*Phase`, `*Hook`, `pre*` and `post*` followed by an upper-case letter, `buildCommand`, `command` and `*Command`, `script`, `scripts`, `*Script` and `*Scripts`, but not `testScript`, `initialScript`, `userScript`, `postScript` or a name with another language in it, such as `luaScript`. The functions are `runCommand*`, `writeShellScript*`, `writeShellApplication` and `writeScript*`. What `writeText`, `toFile` and the other `write*` functions get is a file of its own, and is shell code only if its `#!` line or extension says so.

A script sets a variable with an assignment at the start of a command, with `for`, `read`, `export`, `local`, `declare`, `printf -v`, `mapfile`, `getopts` and similar, with `${f:=word}`, or in `(( ))`. The arguments of `make f=1` or `cmake -D f=1`, the environment of a single command (`f=1 make`), quoted text and comments set nothing, so they are no evidence that `${f}` was meant for the shell.

The reverse case is a warning, `escaped-interpolation`: `''${name}` passes `${name}` to the shell, but `name` is a Nix `let` binding there and nothing defines a shell variable of that name. It is reported only in shell code. Text that the shell does not expand is skipped: single quotes, comments, `\$` and here-documents with a quoted delimiter. Nothing is reported when the quotes of the string do not match up, or when the code runs other code in the same shell, with `source`, `.`, `eval` or an interpolated value on a line of its own. A name counts as defined when the code or another phase of the same set sets it (any of the forms above, also in quoted text and arguments, arithmetic, `exec {name}>file`, `coproc name`, `wait -p name`, and the `stdenv` functions `concatTo`, `appendToVar`, `prependToVar` and `addToSearchPath`, which get the name of a variable), when an enclosing set, its `env`, `environment`, `runtimeEnv` or `derivationArgs`, or the environment argument of `runCommand` has the attribute, when the `serviceConfig` beside a script has an `EnvironmentFile`, a `PassEnvironment` or an `Environment` that may set it, when it is an output, or when every builder has it, such as `out` and `name`. An environment that is not written out in place, such as a variable or one side of a `//`, may have any name, so nothing is reported then. Documentation text (`description`, `defaultText`, `example`, `literalExpression`) and the patterns of `replaceStrings`, where a literal `${name}` is the point, are not checked.

Over the 44,439 files of `pkgs/` and `nixos/` in the pinned Nixpkgs, the forward checks report nothing, and the reverse check reports one case: `-L ''${srcPrefix}/lib` in `pkgs/os-specific/linux/minimal-bootstrap/mes/default.nix:370`. The lines above it use the Nix value `${srcPrefix}`, and the `runCommand` environment does not export `srcPrefix`, so the shell receives `-L /lib`.

## Editor support: `noxi lsp`

`noxi lsp` is a language server over standard input and output. Configure an editor to start `noxi lsp` for Nix files. It serves:

- Diagnostics: syntax errors and everything `noxi lint` reports, published on open and after changes, also of the files a document imports.
- Go to definition: lexical bindings, the attribute an `inherit` reads, the attributes of sets the analysis knows (`lib.mkIf` goes to its definition in the library, following `inherit (self.modules) mkIf`), the `with` set that supplies a name or the ones that could, and the file that `./x.nix` or `<nixpkgs>` names.
- Hover: the binding and the source line that defines it, with its doc comment (`/** ... */`) or the `#` comments right before it.
- References: every use of the binding, `with` name or builtin under the cursor in the same file. Attribute selections such as `s.x` are not included.
- Rename, within the file: a `let` binding, a function argument or the name of an argument set (`args@{ ... }`). An `inherit x;` of the name becomes `x = new;`. Formals, attributes of `rec` sets and names bound by `inherit` are refused, because other code reads them by name, and so is a new name that is taken or would change what any name in the file means. `__sub`, `__mul`, `__div`, `__lessThan`, `__findFile`, `__nixPath` and `or` are refused as the old and as the new name, because `-`, `*`, `/`, `<`, `<x>` and `f or` use whatever binds them, and so is `__curPos`, which is never a binding.
- Completion: the names in scope, the attributes of the `with` sets in scope, builtins and keywords, after a `.` the attributes of a set the analysis knows, and after `builtins.` every builtin. While the buffer does not parse, the server completes against a repaired copy with a placeholder at the cursor.
- Code actions: the repairs of diagnostics, and the `with` rewrites of `noxi fix --with`.

In a `flake.nix` next to a `flake.lock`, the arguments of `outputs` are the locked inputs. Each input's store path is computed from its NAR hash as the fetchers name it, or taken from a `path` lock. An input that is not in the store is left unknown; the server never fetches. The outputs of an input that is a flake are read from its own `flake.nix`, so `inputs.nixpkgs.lib.` completes the library of the pinned Nixpkgs and definitions inside it open the files in the store. Editor features take a lenient view: they follow fixed points such as `makeExtensible (self: ...)` and keep the known attributes of a set merged with an unknown one, which the static checks do not.

`<nixpkgs>` is looked up in `NIX_PATH`, or without it in the channels an evaluation would search. Entries that would have to be downloaded, such as URLs and `flake:` references, are skipped.

A document that is open is read from its buffer, also by the other documents that import it. When an imported file changes in its buffer, or on disk with a report from the editor (`workspace/didChangeWatchedFiles`, which the server asks for if the editor supports that), the open documents that read it are checked again.

The server keeps reading while it works. Changes that arrive in quick succession are checked once, in their last state, and the check of a text that has changed since is abandoned. A request or a change of another document interrupts a running check, at most three times for one version of a document, and `$/cancelRequest` stops a request that is waiting or running, which is then answered with error -32800. A completion or hover that still waits when its document changes is answered with -32801. Parsing itself is not interrupted. An imported file is parsed once and again when it changes on disk; the old version is freed.

Positions use UTF-16 columns as the protocol requires. Unknown requests get error -32601, requests before `initialize` -32002, and requests after `shutdown` -32600. A body that is not JSON is answered with -32700. After a header without a usable length, or a message above 64 MiB, the server cannot find the next message, so it answers with -32700 and ends.

Not implemented: completion and checks of NixOS options, references and renames across files, and completion of `<...>` paths.
