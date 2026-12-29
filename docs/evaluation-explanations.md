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

The chain starts at the consumer. A value is listed with the place it was written, which for a deferred value is not where it was needed. `needs` is the part of it that was being computed when the next entry was entered. `needed by` is the expression that waited for the value, where that is not what the entry before it `needs`. The body of a `let` or `with`, or a branch of an `if`, is not an entry of its own.

The position of the failure is that of the operation that failed. For an operator or a builtin, that is the code that called it, not a value it computed. If a builtin or a function of a library failed on a value of yours that is not shown otherwise, the report also gives `The value the failing operation computed last`. That need not be the one at fault.

### Whose code

Files are sorted into four groups, by evidence rather than by name alone:

| Origin | Files |
|---|---|
| `user` | Everything that is in none of the other groups, including the command line |
| `dependency` | Other source trees in the store, such as flake inputs |
| `nixpkgs` | Packages and NixOS modules of a Nixpkgs tree |
| `framework` | `lib`, `nixos/lib`, `pkgs/build-support`, `pkgs/stdenv` and `pkgs/top-level` of a Nixpkgs tree |

A directory is a Nixpkgs tree if its `lib` holds `fixed-points.nix`, `modules.nix` and `trivial.nix`. A flake is evaluated from its copy in the store. Its files are the user's, and are shown at their paths in the working tree if those have the same contents.

The first expression shown is always the last one in your files. If it did not fail itself, the report says where the error was raised on its behalf. Consecutive steps in the other groups are collapsed into one entry with the number of steps, the files, and the `addErrorContext` messages among them, which name the options and files the module system was working on. `--full` lists every step, and the `frames` of the JSON report always do. If none of the recorded steps is in your files, and the message names nothing in them, the code of the innermost group that takes part is shown under `Last expression shown` instead, and the report says so.

The module system reports a wrong definition by the option, the file and the value, without a position. The report looks for that definition in the files the evaluation read, from where modules start: the top of a file, the elements of a `modules` list in the argument of a call, and the elements of `imports` at the top of a module or submodule. From there it follows sets, `let` bodies, names bound in the same file, `inherit`, `//`, both branches of an `if`, submodules written as functions, wrappers such as `mkIf`, `mkMerge` and `mkForce`, and lists joined with `++`, `optional` and `optionals`. A wrapper is one of these only if its name leads to a library: a function of your own with the name `mkForce` can do anything, so what is passed to it is not compared with the message. A set that is passed to another function, or stands anywhere else, is not a definition.

What is found is compared with the file and the value in the message, and one that is written with another value is left out. The heading `Definitions in your files that the message is about` is used only if the message names the file, exactly as many are left there as it lists, and nothing else can be meant: no module of that file that only evaluating it could read, none that takes its name from `_file`, no function of yours around the value, and not the default of the option, which a message gives as a definition in the file that declares it. A message that says `<unknown-file>` does not tell which of several evaluations it is about. In all these cases they are listed as `Definitions of … in your files`, which says that it is not known if the message is about any of them. The same heading lists the definitions of the options that a failed assertion names in its text, and those in a module whose `_file` names a file that was not read. A definition that the message lists and the report cannot find, as one made by `genAttrs`, is given under `Not determined`.

For a wrong element of a list, which the message calls `[definition 1-entry 2]`, the element is shown if the definition is one list written in the source. For a list joined with `++` or made by a function, the whole definition is listed under the heading that says that it is not known.

A definition of an option that `mkRenamedOptionModule`, `mkRenamedOptionModuleWith` or `mkAliasOptionModule` makes another name of the one in the message is listed as `Definitions of …, another name of …`, with the place that makes it one. That is found if the call is among the modules the report follows and writes both paths as lists of strings. For other functions, such as `mkMergedOptionModule` and `mkChangedOptionModule`, and for renames in modules that are only found by evaluating, the definition stays under `Not determined`.

An option that was read without a value has no definition the message could be about. Its definitions that took no effect, as with `mkIf false`, are listed as those `which gave it no value`, followed by its declaration.

The heading `Last expression in your files` is used only for an expression in your files, and `Last expression shown` otherwise.

### Values used

For a wrong type, a missing attribute, a call of something that is not a function, and similar errors, the values of the failing expression are followed to where they were written. If the evaluator knows which operand is at fault, only that one is listed. For a sum both are, since `cfg.port + 1` fails at `1` if the port is a string: which of the two is wrong is for you to say. For an operand whose value is that of a call in your files, what was passed to that call is listed as well, as in `` `b`, passed to `f b`, is `null` ``. That says nothing about whether the call looked at it, and what is known not to have been computed is left out. For a failed call of a builtin the elements of a list written there are listed, if they were computed. A literal has no origin and is not listed. Each step is taken only if something proves it:

| Step | What proves it |
|---|---|
| A name to its binding, or to the set of `inherit (set) name;` | The scopes in the source |
| A name from `with` to one of the sets | The sets as they were in the failing code, or a set written in the source that has or lacks the name |
| A parameter to the argument of a call | The call is that of the failing code, or the one that made the deferred value, or it was given this very value |
| A parameter or `x.y or z` to its default | The set lacks the attribute, by its value or as written |
| An `if` to one of its branches | The value of the condition, or that the other branch writes down a value that this is not |
| A selection into a set or through `//` | The set as written, or the side that has the attribute by its value |
| `import` of a literal path into the file | The file was read |

The expression this ends at is compared with the value the code had. If it cannot have given that value, it is not shown. Where the source does not lead further, the evaluator still knows where the attribute that was selected is written, and the report says `was set by`. For a set that lacks an attribute, it names one of the attributes the set does have. Otherwise it says `origin not determined`, with the reason. If a call that is still running was given an equal number, string or `null`, but a call that has returned may have made the value, both the place and that doubt are shown. A value that comes through more than 64 names, as in a recursion through a hundred calls, ends in `origin not determined: it leads through too many names`, and one that takes too long to follow in `it leads through too much code`.

A value that is an attribute of the expression at a position is described as such, as in `` `port` is the attribute `port` of `{ port = 80; }` ``. A selection that fails, such as `cfg.foo.bar` where `foo` is `null` or has no `bar`, is followed from what it selected from, here `cfg.foo`.

A selection from the `config` of a module is the value of an option, which any module can define. The definitions found by its name are listed, without those written with another value, or its declaration if there are none. In a submodule, the name is that below the option the submodule belongs to. The report does not say which definition took effect.

### Cycles

The entries of a cycle are the values and calls that were being computed when a value turned out to need itself, from that value on. The cycle starts in your files if any of them take part. The evaluator notes each value it computes while `noxi why` runs, those that turn out to be another one included, such as `a = with extra; b;` or `v = if c then w else x;`.

A name that only stands for a value already in scope, such as `b` in `let a = "${b}"; b = a; in a`, is that value itself and is never computed. Such names are added between two entries by following what the first one waits for, with the steps of the table above, and only if that ends at the expression the evaluator computed next. An attribute can also be followed by the position the evaluator keeps with it. If neither is possible, the report says that not all names could be followed, so the cycle can have more steps than are shown, and gives their number as `at least`. An attribute of what a call gives back, such as `(f 1).v`, is one it cannot follow. The entries that are shown are part of the cycle either way.

If the value that needs itself is not among the steps, the report says that it does not know which of them form the cycle, and shows no cycle. A cycle through the module system's fixed point has the option names of the collapsed steps:

```text
Cycle (at least 25 steps, each needing the next, and the last needing the first):
   1. `web.host` = `"${config.web.url}.local"`  extra.nix:1:48
      needs `config.web.url`  extra.nix:1:51
   2. 10 steps outside your files: source/lib/modules.nix (10)
      while evaluating the option `web.url':
      while evaluating definitions from `options.nix':
   3. `config.web.url` = `"http://${config.web.host}:${toString config.web.port}"`  options.nix:9:19
      needs `config.web.host`  options.nix:9:29
   4. 13 steps outside your files: source/lib/modules.nix (13)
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

Strings with dependencies are recognised by their text and dependencies, since equal strings have no identity of their own. If several operations produced the same text, one of them is shown, with the number of the others that could be meant. Those that are shown as steps themselves are not counted. Past eight, the number is a lower bound. The same is said of the source if a path was copied, or a file written with `toFile`, at several places. If equal strings with dependencies were made from different ones, a dependency that only some of those lost is given under `Not determined`. Of a text longer than 4096 bytes, only the length and 3072 of its bytes are compared, and the report says so if it followed such a string.

A string without dependencies is recognised by its place in memory, so another string with the same text, such as a literal or one read from a file, is not taken for it. The second evaluation gives short strings, which otherwise share their memory, a place of their own for that. A copy that an interpolation or a builtin such as `toString` makes counts as the same string. If no recorded operation is known to have produced the string, or a part of it, and it is no literal, a drop by an operation that produced the same text is listed under `Not determined` rather than `Dropped on the way`.

A sum that leaves the text as it was, such as `text + ""`, is listed with the remark that the string need not have passed through it. Other steps that leave the text and the dependencies as they were, such as `toString` of a derivation or a `replaceStrings` that finds nothing, are not listed. If a string became another one by an operation that is not recorded, the report says so before the source. Where no recorded step leads to a dependency, its origin is given as `origin not determined`, with the reason: no operation added it, an operation was given more values than the 256 the report keeps, or it leads through more than 16384 of them. The first 256 operations are listed, followed by the number of the others.

The first 1000000 operations of an evaluation are recorded. If there were more, the report says so, since a dependency can then come from, or be dropped by, one that is not.

## What is not determined

Whatever cannot be worked out is listed, with the reason, under `Not determined`, or as `origin not determined` beside the value. The common reasons are:

- The code did not compile, so nothing was being computed. If it is that of an imported file, the chain ends at the import.
- A value used comes from a `with` over a set that is not known, or an attribute name is computed from a value that is not known.
- A value is an argument of a call that has returned, or that a builtin such as `map` made.
- The failed value was first computed inside `builtins.tryEval`. The chain leads to that computation. What read the value again is not recorded.
- The names between two values of a cycle could not be followed, as when the value was returned by a function that has finished.
- More than 4096 errors were caught by `builtins.tryEval` after the failure was first raised, so its chain is no longer kept. The most recent 4096 are. The position where it was raised is still shown.

## JSON

`--json` prints one object. `version` is 1 and changes only if a field changes its meaning. `status` is `failed` or `ok`. Every location has `file`, `line`, `column`, `origin` and `expression`, the last on one line and shortened. A location also has `attribute` if the value is not the expression itself but the attribute of it at that path.

| Field of a failure | Contents |
|---|---|
| `message`, `code`, `suggestions` | The error as `noxi eval` prints it, the evaluator's own code, and similar names |
| `cause` | The expression of yours to look at first: `location`, `binding`, and whether it failed itself (`direct`) |
| `raised_at` | Where the error was raised, in whoever's code |
| `definitions` | The definitions the message is about |
| `candidates` | Definitions of an option the message names, by `option`, where it is not known whether it is about them. `alias_of` is the option of the message if `option` is another name of it, and `renamed_at` what makes it one |
| `without_value` | `null`, or the `option` that was read without a value, with its `declarations` and `definitions` |
| `computed_last` | `null`, or the value of yours that the failing operation computed last, if it is not shown otherwise |
| `operands` | The values used: `expression`, `passed_to`, `through`, `set_at`, `set_at_attribute`, `definitions`, `unknown`. `set_at_attribute` is true if `set_at` is that of one attribute of a set, and not of the value itself. `passed_to` is `null`, or the call that a value of the failing expression is the result of, if this one was passed to it |
| `cycle` | `null`, or `links`, `reached_through`, `steps`, `complete` and `in_user_files`. `complete` is false if there can be more steps than `links` has |
| `chain` | Steps with the code of others collapsed. Each entry has a `type` of `step`, `collapsed` or `repeated` |
| `frames` | Every step |
| `unknown` | What was not determined, and why |

| Field of a success | Contents |
|---|---|
| `kind`, `value` | `string`, `derivation` or the type of the value, and its text or name |
| `dependencies` | `attribute`, `kind` (`path`, `output` or `derivation`), `path`, `output`, `through`, `source` and `incomplete`, which is true if the string also passed through operations that are not recorded, and `omitted`, the number of operations after those in `through`. `null` if they could not be followed |
| `dropped` | `kind`, `path`, `output`, `builtin`, `location`, `called_from` and `source` |
| `unknown` | What was not determined, and why |

Each entry of `through` is an operation with `operation`, `location`, `part`, `called_from`, `other_parts`, `unchanged`, `other_places` and `more_places`. `unchanged` is true if the text and the dependencies were the same before it, and `more_places` when more operations produced the same text than `other_places` counts. A `source` has the last two as well.

A value that is neither a string nor a derivation has only `version` and `status`. If only the second evaluation gave such a value, the other fields are present too, and `unknown` says so.

## Implementation

The evaluator's frame stack already holds the chain of values and calls when an error is raised. `noxi why` starts a recording on its thread, and the code that builds an error copies the stack if one is running, for an error that ends the evaluation with the values its code could use. That code runs only for errors. Names, places and the origin of values are worked out afterwards, by parsing the files again. A value that turns out to be another deferred one gives up its frame to that one. The evaluator notes those as it computes them, only while recording. No value, thunk, chunk or frame has a field for it. An evaluation that is not recorded does no work for it beyond reading a thread-local flag when an error is raised, a file is loaded, or a value is computed by a builtin or stands for another. The error of a caught failure carries the number of its record in three bytes that were padding before.

`removeAttrs`, `intersectAttrs` and `listToAttrs` keep the positions of attributes, as CppNix does, in every evaluation, so `builtins.unsafeGetAttrPos` answers the same under `noxi why` as under `noxi eval`, and `--show-trace` gives the position of an attribute of such a set, as CppNix does.

String dependencies are followed with the evaluator's runtime observer. The code is in `crates/noxi/eval/src/explain` and `crates/noxi-commands/src/nix/why.rs`, and the tests that run the program are in `crates/noxi-cli/tests/why.rs`.
