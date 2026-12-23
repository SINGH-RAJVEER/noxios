# Evaluation explanations

`noxi why` explains one evaluation. If it fails, the command shows the expression in your files behind the failure, where the values it used were written, and the chain of values and calls that led to it. An infinite recursion is shown as the cycle of values that need each other. If the evaluation succeeds with a string or a derivation, the command shows which store dependencies it carries and how it got each of them.

```
noxi why [--json] [--full] [INSTALLABLE]
noxi why [--json] [--full] --expr EXPR [ATTRPATH]
noxi why [--json] [--full] --file FILE [ATTRPATH]
```

The options of `noxi eval` that select and configure an evaluation work here as well, such as `--impure`, `--arg`, `-I` and `--override-input`. `--raw`, `--write-to`, `--pretty` and `--no-pretty` are refused. The explanation goes to standard output, without the terminal control sequences that values and source lines may hold, as `noxi eval` prints its messages. Warnings and `builtins.trace` output of the evaluation go to standard error, once. If the evaluation failed, the exit status is that of `noxi eval`, such as 1, or 100 for a failed build of an imported derivation. It is 0 if the evaluation succeeded.

The command exists only in the `noxi` program. The error output of the compatibility commands, and of `noxi eval`, does not change and does not mention it.

## What is evaluated

The value is computed completely, as `nix eval --json` would, with two differences. A function is left as it is, and a derivation is computed as far as its `drvPath`. The other attributes of a derivation can lead anywhere in a package set. A failure in an attribute of a derivation that building it does not need is therefore found only by selecting that attribute.

Following store dependencies needs a second evaluation, which is made only when the first one succeeded with a string or a derivation. It watches every operation on strings with store dependencies, and on strings that operations made from them. If the second evaluation gives another string, or another `drvPath`, than the first, the report says so and describes the second. If it fails, the report says that the store dependencies could not be followed, gives the error under `Not determined`, and the exit status is 0, since the evaluation that was asked for succeeded. Such a difference comes from impure input, such as a file that changed between the two.

## Failures

This is a typo three functions and three files away from the expression that was asked for:

```text
$ noxi why --file default.nix summary
error: attribute 'prot' missing
Did you mean port?

Raised at lib.nix:2:46, in `url`
  2 | 	url = site: "http://${site.host}:${toString site.prot}";
    | 	                                            ^^^^^^^^^

Values it used:
  `site` is `site`  lib.nix:3:28
    is the set with `host = "a.example";`  settings.nix:3:17

How it was reached, from the first consumer to the failure:
   1. an argument of `map`: `site: lib.render site`  default.nix:6:17
   2. call of an anonymous function  default.nix:6:17
      needs `lib.render site`  default.nix:6:23
   3. call of `render`  lib.nix:4:11
      needs `(link site).href`  lib.nix:4:28
   4. `href` = `url site`  lib.nix:3:24
   5. call of `url`  lib.nix:2:8
      needs `toString site.prot`  lib.nix:2:37
   ...
```

The chain starts at the consumer. A value is listed with the place it was written, which for a deferred value is not where it was needed. `needs` is the part of it that was being computed when the next entry was entered.

### Whose code

Files are sorted into four groups, by evidence rather than by name alone:

| Origin | Files |
|---|---|
| `user` | Everything that is in none of the other groups, including the command line |
| `dependency` | Other source trees in the store, such as flake inputs |
| `nixpkgs` | Packages and NixOS modules of a Nixpkgs tree |
| `framework` | `lib`, `nixos/lib`, `pkgs/build-support`, `pkgs/stdenv` and `pkgs/top-level` of a Nixpkgs tree |

A directory is a Nixpkgs tree if its `lib` holds `fixed-points.nix`, `modules.nix` and `trivial.nix`. A flake is evaluated from its copy in the store. Its files are the user's, and are shown at their paths in the working tree if those have the same contents.

The first expression shown is always the last one in your files. If it did not fail itself, the report says where the error was raised on its behalf. Consecutive steps in the other groups are collapsed into one entry with the number of steps, the files, and the `addErrorContext` messages among them, which name the options and files the module system was working on. `--full` lists every step, and the `frames` of the JSON report always do. If none of your files take part, the code of the innermost group that does is shown under `Last expression shown` instead, and the report says so.

The module system reports a wrong definition by the names of the option and the file, without a position. The report finds the definitions of that option in the files the evaluation read and shows them first. A definition is one whose path reaches the top of the module through sets, `let` bodies and wrappers such as `mkIf`, `mkMerge` and `mkForce`. The elements of `imports` and of a `modules` list, also when lists are joined with `++`, are modules themselves, so the definitions of a module written there are found too. A set passed to another function, an element of any other list, or the body of an inner function is not one, and neither is a set that is only selected from, tested or opened by `with`. If the message names no file, as for a module written inline without `_file`, all your files are searched. Definitions that a function makes, as `genAttrs` or `mapAttrs` does, have no such path, so the report says that it could not locate them in the files the message names. The heading `Last expression in your files` is used only for an expression in your files, and `Last expression shown` otherwise.

### Values used

For a wrong type, a missing attribute, a call of something that is not a function, and similar errors, the values of the failing expression are followed to where they were written: names to their bindings, parameters to the argument of the recorded call, or to their default where the argument is a literal set without them, selections into literal sets, and `import` of a literal path into the file. Where the argument is not a literal set, a parameter with a default could be either, and the report says so. Where the source does not lead further, the sets the failing code had at hand still know where each of their attributes was written. If exactly one position is possible, it is shown. A value that is an attribute of the expression at a position is described as such, as in `` `port` is the attribute `port` of `{ port = 80; }` ``. A selection from a value that is not a set, such as `cfg.foo.bar` where `foo` is `null`, is followed from the value that was selected from, here `cfg.foo`.

A selection from `config` is the value of an option, which any module can define. The definitions found by its name are listed, or its declaration if there are none. The report does not say which definition took effect.

### Cycles

The entries of a cycle are the values that each need the next, with the place each was written. The last one needs the first. The cycle starts in your files if any of them take part. The evaluator computes a value that only names another one, such as `a = with extra; b;`, `inherit (q) z;` or `v = w;`, without a frame of its own. The report adds such values by following the names in the source from each recorded entry to the next, so they count as steps. This also finds the cycle if one of them is the value that needs itself. Where the source does not lead from one entry to the next, as through a function's argument, the report says that the cycle can have more steps than are shown. A cycle through the module system's fixed point has the option names of the collapsed steps:

```text
Cycle (22 steps, each needing the next, and the last needing the first):
   1. `web.host` = `"${config.web.url}.local"`  extra.nix:1:48
      needs `config.web.url`  extra.nix:1:51
   2. 9 steps outside your files: source/lib/modules.nix (9)
      while evaluating the option `web.url':
      while evaluating definitions from `options.nix':
   3. `config.web.url` = `"http://${config.web.host}:${toString config.web.port}"`  options.nix:9:19
      needs `config.web.host`  options.nix:9:29
   4. 11 steps outside your files: source/lib/modules.nix (11)
      while evaluating the option `web.host':
       back to 1.
```

A recursion that never needs its own value, but calls without end, reaches `max-call-depth` instead. Its repeated entries are folded.

## Store dependencies

```text
$ noxi why --file default.nix script
The string `PATH=/nix/store/s2m34blvlx7l25p7ilhi8gh1fcawbvl8-tool/bin:$P…` has 2 store dependencies:

  output `out` of /nix/store/gb1v7d0d58h0924aka8axgsz1rrcf8pw-tool.drv
    through the concatenation `"PATH=${path}:$PATH\n"` at default.nix:6:11
    through the interpolation `path` at default.nix:6:19
    through the interpolation `tool` at default.nix:5:12
    from the derivation `tool`, named at default.nix:2:44
  ...
```

Each dependency is followed back through the interpolations, concatenations and builtins that passed it on, to the derivation, the path copied to the store, or the builtin that added it. For an operation in someone else's code, the expression of yours that called it is shown too, unless your expression called it as its last step, which leaves no frame behind, or the same operation ran again for other callers. For a derivation, the dependencies are listed by the attribute that carries them, those that come from your files first.

A dependency that a string was made from but does not have is listed under `Dropped on the way`, with the builtin that removed it: `unsafeDiscardStringContext`, `unsafeDiscardOutputDependency`, `hashString`, `match`, `split`, and similar ones.

Strings with dependencies are recognised by their text and dependencies, since equal strings have no identity of their own. Of a text longer than 4096 bytes, only the length and 3072 of its bytes are compared, and the report says so if it followed such a string. A string without dependencies is recognised by its place in memory, so another string with the same text, such as one read from a file, is not taken for it. A copy that an interpolation or a builtin such as `toString` makes counts as the same string. Literals and texts of up to 32 bytes share their memory and cannot be told apart, so if such a text is only a part of the string, a drop by an operation that produced it is not mentioned. If no recorded operation is known to have produced the string, or a part of it, a drop by an operation that produced the same text is listed under `Not determined` rather than `Dropped on the way`. If several places produced the same text, one of them is shown, with the number of the others. Past eight, the number is a lower bound. A step that leaves the text and the dependencies as they were, such as `toString` of a derivation, may not be listed. Where no recorded step leads to a dependency, its origin is given as `origin not determined`.

## What is not determined

Whatever cannot be worked out is listed, with the reason, under `Not determined`, or as `origin not determined` beside the value. The common reasons are:

- The code did not compile, so nothing was being computed.
- A value used comes from a `with`, or an attribute name is computed.
- A value is the result of a call that already returned, and more than one set at hand has such an attribute.
- The failed value was first computed inside `builtins.tryEval`. The chain leads to that computation. What read the value again is not recorded.
- Names that only stand for each other, as in `let a = b; b = a; in a`, are found without computing a value, so there are no steps of a cycle. The names are listed instead.
- More than 4096 errors were caught by `builtins.tryEval` after the failure was first raised, so its chain is no longer kept. The most recent 4096 are. The position where it was raised is still shown.

## JSON

`--json` prints one object. `version` is 1 and changes only if a field changes its meaning. `status` is `failed` or `ok`. Every location has `file`, `line`, `column`, `origin` and `expression`, the last on one line and shortened. A location also has `attribute` if the value is not the expression itself but the attribute of it at that path.

| Field of a failure | Contents |
|---|---|
| `message`, `code`, `suggestions` | The error as `noxi eval` prints it, the evaluator's own code, and similar names |
| `cause` | The expression of yours to look at first: `location`, `binding`, and whether it failed itself (`direct`) |
| `raised_at` | Where the error was raised, in whoever's code |
| `definitions` | The definitions the message is about |
| `operands` | The values used: `expression`, `through`, `set_at`, `definitions`, `unknown` |
| `cycle` | `null`, or `links`, `reached_through`, `steps` and `in_user_files` |
| `chain` | Steps with the code of others collapsed. Each entry has a `type` of `step`, `collapsed` or `repeated` |
| `frames` | Every step |
| `unknown` | What was not determined, and why |

| Field of a success | Contents |
|---|---|
| `kind`, `value` | `string`, `derivation` or the type of the value, and its text or name |
| `dependencies` | `attribute`, `kind` (`path`, `output` or `derivation`), `path`, `output`, `through` and `source`. `null` if they could not be followed |
| `dropped` | `path`, `output`, `builtin`, `location`, `called_from` and `source` |
| `unknown` | What was not determined, and why |

Each entry of `through` is an operation with `operation`, `location`, `part`, `called_from`, `other_parts`, `other_places` and `more_places`, the last true when more places produced the same text than `other_places` counts.

A value that is neither a string nor a derivation has only `version` and `status`. If only the second evaluation gave such a value, the other fields are present too, and `unknown` says so.

## Implementation

The evaluator's frame stack already holds the whole chain of values and calls when an error is raised. `noxi why` starts a recording on its thread, and the code that builds an error copies the stack if one is running. That code runs only for errors. Names, places and the origin of values are worked out afterwards, by parsing the files again. No value, thunk, chunk or frame has a field for it, and an evaluation that is not recorded does no work for it beyond reading a thread-local flag when an error is raised or a file is loaded. The error of a caught failure carries the number of its record in three bytes that were padding before.

`removeAttrs`, `intersectAttrs` and `listToAttrs` keep the positions of attributes, as CppNix does, in every evaluation, so `builtins.unsafeGetAttrPos` answers the same under `noxi why` as under `noxi eval`, and `--show-trace` gives the position of an attribute of such a set, as CppNix does.

String dependencies are followed with the evaluator's runtime observer. The code is in `crates/noxi/eval/src/explain` and `crates/noxi-commands/src/nix/why.rs`, and the tests that run the program are in `crates/noxi-cli/tests/why.rs`.
