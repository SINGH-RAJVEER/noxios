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
- Among `with` scopes, the innermost one whose set has the attribute supplies it. Which sets have which attributes is only known when the code runs, so for a name only a `with` can supply the command lists the candidate `with` scopes, innermost first, and says that each supplies the name if its set has the attribute.
- `inherit x;` in a `let` or `rec { }` reads `x` outside it; `inherit (e) x;` evaluates `e` inside it.
- Several definitions of one attribute are one set. When the first is a `rec { }` literal, the later ones join its scope: `d` is in scope in `{ a = rec { b = d; }; a.d = 2; }`. The `rec` of a later definition has no effect.

```
$ noxi names names.nix:8:3
`a` at names.nix:8:3
resolved: the first of these `with` sets that has attribute `a` supplies it:
  1. `with pkgs;` at names.nix:7:1
  2. `with lib;` at names.nix:6:1
if none of them has it, evaluating `a` fails with "undefined variable 'a'"
why: no lexical binding or builtin named `a` is in scope, so the innermost `with` whose set has the attribute supplies it; which sets have it is only known when the code is evaluated
```

On the name of a binding, the command lists its uses, the outer bindings and `with` scopes it shadows, and the inner `with` scopes it takes precedence over at its uses. `--json` prints the same facts as an object. The command exits with 1 when there is no name at the position or the file does not parse, and with 2 for a malformed argument.

`noxi lint` warns with `ambiguous-with` at each use of a name that more than one nested `with` could supply.

### Rewriting `with`: `noxi fix --with`

`noxi fix --with FILE` rewrites each `with` of the file into explicit names; with a position, only the innermost `with` around it. The inherit style, the default, turns `with lib; body` into `let inherit (lib) a b; in body`, naming exactly the names of the body that come from that `with`. The select style replaces each such use with `lib.a`. The result goes to standard output, or into the file with `--write`, which refuses to write when the file changed after it was read. A `with` from which no name comes is removed.

The rewrite keeps the meaning of the code, and it refuses when it could not:

- A name that another `with` could also supply is ambiguous until evaluation. Binding it lexically would also make it win over an inner `with` that supplied it before. The command keeps the `with` and names the other candidate.
- In the inherit style, the set expression is evaluated inside the new `let`, so it must not use a name the rewrite binds.
- In the select style, the set must be a plain name or attribute path that means the same set at every use, and a name read by `inherit x;` cannot be qualified.
- `fetchTree`, `__getFlake`, `__fetchClosure`, `__outputOf`, `__parseFlakeRef` and `__flakeRefToString` are builtins only with their experimental features, and otherwise come from the `with`. `noxi names` and `noxi lint` count them as builtins; the rewrite refuses a `with` that has one in its body.

Refusals are printed per `with` on standard error, and the command then exits with 1. The tests evaluate each file before and after the rewrite with `noxi eval` and compare the values.

## Optional static checking

`noxi lint` reports shape errors that are certain whenever the code holding them is evaluated, before the branch that holds them runs. It evaluates abstractly: values are shapes (an integer, a string, a set and which attributes it has, a function and its formals), and anything the analysis cannot know without running the program is unknown. Function arguments being checked, `with` lookups, the results of most builtins, dynamic attribute names and sets merged with an unknown set are unknown. Calls of functions written in the file, `let` and `rec` bindings, `//` of known sets and `import` of literal paths are followed. Unknown values never produce a diagnostic, so dynamic code is not reported.

Code that a condition keeps from being evaluated is not an error. The analysis works out `?`, `==`, `!=`, `!`, `&&`, `||` and `->` where the operands are known, and follows each finding outwards through the conditions around it: the branches of `if`, the body of `assert`, the right operands of `&&`, `||` and `->`, and the other arguments of a call, for `optionalString (port != null) "${port}"`. It also follows names: a condition or the guarded code may be a `let` binding, and a binding is guarded when all its uses are.

| The condition | Reported as |
|---|---|
| Tests the same value and certainly rules the code out | nothing |
| Tests the same value, and the analysis cannot decide it or does not know the function it is an argument of | warning |
| Is something else that is constantly false, or the code is in a `let` binding without uses | warning |
| Holds, or is something else that the analysis cannot decide | error |

An undefined variable is always an error, because the evaluator rejects the whole file.

| Code | Reported when |
|---|---|
| `undefined-variable` | No binding, builtin or `with` supplies a name. |
| `missing-attribute` | A selection or `inherit (s)` reads an attribute a set certainly lacks. A misspelling of a known attribute is suggested with a repair. `s.x or d` and `s ? x` are never reported. |
| `select-non-set` | An attribute is selected from a number, string, list, path, function, Boolean or null. |
| `not-a-function` | Something that is not a function is called, including a set without `__functor` whose attributes are all known. |
| `missing-argument`, `unexpected-argument`, `invalid-argument` | A function with a formal argument set is called with a set that lacks a required formal, has an attribute the function does not accept (no `...`), or with a value that is not a set. The function and the argument must both be known. |
| `invalid-operand` | `+`, `-`, `*`, `/`, `++`, `//`, `&&`, `\|\|`, `->`, `!`, unary `-`, or the condition of `if` or `assert` gets a value of a kind it rejects. |
| `invalid-interpolation` | An interpolation inserts a value that cannot become a string: a number, Boolean, null, list, function, or a set without `outPath` or `__toString`. |

Errors are printed as `file:line:column: error[code]: message` with the source line, notes and the repair, or as one JSON object with `--json`. Control characters in the source are shown as visible symbols. The command exits with 1 when it reports an error, and with 0 when it reports only warnings. Directories are searched for `.nix` files, each real directory once even when symbolic links lead to it again.

Evaluation per checked expression is bounded, and running out of steps makes a value unknown, never an error.

### Results on Nixpkgs

On the pinned Nixpkgs, `noxi lint` reports three errors in the 342 files of `lib/` and `pkgs/top-level/`, and all three are real: `noxi eval --impure` fails on each when it is evaluated. Laziness has kept them from failing so far.

| Place | Error |
|---|---|
| `lib/network/internal.nix:109` | `"${ipv6Pieces}"` interpolates the integer `ipv6Pieces = 8` in a `throw` message, so the message itself would fail. |
| `lib/tests/misc.nix:4701` | `types.null` does not exist (the evaluator suggests `nullOr`). |
| `pkgs/top-level/release-cross.nix:205` | `systems.examples.iphone32` was removed (the evaluator suggests `iphone64`). |

Over all 44,714 files of `lib/`, `pkgs/` and `nixos/`, the checks report 16 errors, and each is a real error in code that is rarely evaluated: stale calls of `cc-wrapper` in `pkgs/stdenv/nix/default.nix` (three missing and two unexpected arguments), `findLhs2TeXIncludes` called without its `lib` formal, four NixOS tests whose fallback `import ../.. { inherit system config; }` passes `config` to `nixos/default.nix`, which does not accept it, `passExtensions.tomb` where the attribute is `pass-tomb`, `config.config` on a set without it in `nixos/lib/eval-cacheable-options.nix`, and `"${dataDir}".d` in `nixos/modules/services/misc/errbot.nix`, which selects from a string ("expected a set but found a string"). On this code there are no false positives. The test `nixpkgs_lib_and_top_level_have_no_false_positives` checks on every run with `NOXI_NIXPKGS` that these are the only errors. The same files get 12,081 `ambiguous-with` warnings. The files with the most are `perl-packages.nix` (3,271), `networkd.nix` (1,581), `common-config.nix` (1,206), `all-packages.nix` (615) and `network-interfaces.nix` (444), where several `with` scopes cover the whole file, or a top-level `with pkgs;` or `with self;` encloses inner ones. In `aocd = with python3Packages; toPythonApplication aocd;`, for example, `aocd` is `python3Packages.aocd` only if that set has it, and `pkgs.aocd` otherwise.

## Shell code in Nix strings

`noxi lint` finds `${...}` that the author probably meant for the shell but Nix reads as an interpolation, and shows the escape: `''${...}` in an indented string and `\${...}` in a quoted string. It reports only strong evidence, where Nix cannot accept what the shell syntax becomes or turns it into something no Nix author writes in an interpolation. It is an error when evaluation fails there, and a warning when Nix accepts the code and the string only comes out different from what was meant:

- `${1}` is an interpolated integer, which fails.
- `${var:-default}` and the other `:-`, `:=`, `:?`, `:+` forms are URI literals to Nix, so the string contains the plain text `var:-default` without `${` and `}` (a warning). A name with an underscore cannot start a URI, so `${MY_VAR:-default}` is a function, which cannot be interpolated (an error).
- `${!name}` is a negated Boolean, `${arr[0]}` a function call with a list, and `${var/a/b}` a relative path that is copied to the store. The last two are warnings unless evaluating them certainly fails.
- `${HOME}` and other upper-case shell variables are reported as errors when no binding or `with` supplies the name, and as warnings in a phase, hook or script when only a `with` could.
- In a file that does not parse, `${#arr[@]}`, `${@}`, `${var%suffix}` and the other bash expansions that are not Nix syntax are explained next to the syntax error. Expansions in such a file that Nix can parse are pointed out as warnings, not blamed for the error.

The reverse case is a warning, `escaped-interpolation`: `''${name}` passes `${name}` to the shell, but `name` is a Nix `let` binding there and nothing defines a shell variable of that name. It is reported only in code that a shell runs: phases, hooks, `runCommand`, script writers and script attributes. A name counts as defined when the code sets it (`name=`, `for`, `read`, `local`, `export`, `printf -v`, `mapfile`, `readarray`, `getopts`), when an enclosing set or the environment argument of `runCommand` has the attribute, when it is an output, or when every builder has it, such as `out` and `name`. An environment that is not written out in place, such as a variable or one side of a `//`, may have any name, so nothing is reported then. Documentation text (`description`, `defaultText`, `example`, `literalExpression`) and the patterns of `replaceStrings`, where a literal `${name}` is the point, are not checked.

Over the 44,439 files of `pkgs/` and `nixos/` in the pinned Nixpkgs, the forward checks report nothing, and the reverse check reports one case: `-L ''${srcPrefix}/lib` in `pkgs/os-specific/linux/minimal-bootstrap/mes/default.nix:370`. The lines above it use the Nix value `${srcPrefix}`, and the `runCommand` environment does not export `srcPrefix`, so the shell receives `-L /lib`.

## Editor support: `noxi lsp`

`noxi lsp` is a language server over standard input and output. Configure an editor to start `noxi lsp` for Nix files. It serves:

- Diagnostics: syntax errors and everything `noxi lint` reports, published on open and after changes.
- Go to definition: lexical bindings, the attribute an `inherit` reads, the attributes of sets the analysis knows (`lib.mkIf` goes to its definition in the library, following `inherit (self.modules) mkIf`), the candidate `with` sets of a name, and the file a relative path such as `./x.nix` names.
- Hover: the binding and the source line that defines it, with its doc comment (`/** ... */`) or the `#` comments right before it.
- Completion: the names in scope, the attributes of the `with` sets in scope, builtins and keywords, and after a `.` the attributes of a set the analysis knows. While the buffer does not parse, the server completes against a repaired copy with a placeholder at the cursor.
- Code actions: the repairs of diagnostics, and the `with` rewrites of `noxi fix --with`.

In a `flake.nix` next to a `flake.lock`, the arguments of `outputs` are the locked inputs. Each input's store path is computed from its NAR hash as the fetchers name it, or taken from a `path` lock. An input that is not in the store is left unknown; the server never fetches. The outputs of an input that is a flake are read from its own `flake.nix`, so `inputs.nixpkgs.lib.` completes the library of the pinned Nixpkgs and definitions inside it open the files in the store. Editor features take a lenient view: they follow fixed points such as `makeExtensible (self: ...)` and keep the known attributes of a set merged with an unknown one, which the static checks do not.

The server keeps reading while it works. Changes that arrive in quick succession are checked once, in their last state, and the check of a text that has changed since is abandoned. A request interrupts a running check, at most three times for one version of a document, and `$/cancelRequest` stops a request that is waiting or running, which is then answered with error -32800. Parsing itself is not interrupted. An imported file is parsed once and again when it changes on disk; the old version is freed.

Positions use UTF-16 columns as the protocol requires. Unknown requests get error -32601. NixOS option completion is not implemented.
