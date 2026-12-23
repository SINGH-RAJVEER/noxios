//! Shell code inside Nix strings: `${...}` that the author meant for the
//! shell but Nix reads as an interpolation, and the reverse, an escaped
//! `''${name}` that hides the Nix value the author meant.
//!
//! Only strong evidence is reported. A forward case is reported when Nix
//! cannot accept what the shell syntax turns into (a parse error, an
//! interpolated number, function or Boolean, an undefined name) or turns it
//! into something no Nix author writes in an interpolation (a URI literal
//! from `${var:-default}`, a bare relative path from `${var/a/b}`), or when
//! only a `with` could supply a name that the same shell code sets. What
//! still evaluates is a warning. A reverse case is reported only in code that
//! a shell runs, where the shell expands it, and only when the name is bound
//! by a `let` and nothing in the file sets a shell variable of that name.

use noxi_eval::syntax::ast::{self, AstNode, UnaryOpKind};
use rnix::SyntaxKind;

use crate::diag::{Diagnostic, Edit, Severity};
use crate::eval::strip_parens;
use crate::quoting::Script;
use crate::scope::{DefKind, Resolution, Scopes, call, static_attr};
use crate::supply::{Supplier, Supply};

/// Whether the shell can have a variable `s`.
fn is_name(s: &str) -> bool {
	!s.is_empty()
		&& s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
		&& !s.starts_with(|c: char| c.is_ascii_digit())
}

/// Bash parameter expansion syntax that is not Nix: what `text`, the code
/// right after `${`, means to the shell.
pub fn shell_expansion(text: &str) -> Option<&'static str> {
	let line = text.split('\n').next().unwrap_or_default();
	let body = &line[..line.find('}')?];
	if matches!(body, "@" | "*" | "#" | "?" | "$" | "!" | "-") {
		return Some("a special shell parameter");
	}
	if !body.is_empty() && body.chars().all(|c| c.is_ascii_digit()) {
		return Some("a positional shell parameter");
	}
	if let Some(rest) = body.strip_prefix('#') {
		let name = rest.trim_end_matches("[@]").trim_end_matches("[*]");
		if is_name(name) {
			return Some("the length of a shell variable");
		}
	}
	if let Some(rest) = body.strip_prefix('!') {
		let name = rest
			.trim_end_matches("[@]")
			.trim_end_matches("[*]")
			.trim_end_matches(['@', '*']);
		if is_name(name) {
			return Some("an indirect shell expansion");
		}
	}
	let end = body
		.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
		.unwrap_or(body.len());
	let (name, op) = body.split_at(end);
	if !is_name(name) || op.is_empty() {
		return None;
	}
	if op.starts_with('[') && (op.contains(']')) {
		return Some("a shell array element");
	}
	if op.starts_with(":-") || op.starts_with(":=") || op.starts_with(":?") || op.starts_with(":+")
	{
		return Some("a shell default-value expansion");
	}
	if op.starts_with(':') && op[1..].starts_with(|c: char| c.is_ascii_digit() || c == ' ') {
		return Some("a shell substring expansion");
	}
	if op.starts_with(['%', '#', '/', '^', ',', '@']) {
		return Some("a shell pattern or case expansion");
	}
	// `${name-word}` and `${a+b}` are also Nix. Only an upper-case name or a
	// missing word tells them from it.
	if op.starts_with('=') && !op.starts_with("==")
		|| matches!(op, "-" | "+" | "?")
		|| op.starts_with(['-', '+', '?']) && upper_shell_name(name)
	{
		return Some("a shell default-value expansion");
	}
	None
}

fn upper_shell_name(name: &str) -> bool {
	name.chars().any(|c| c.is_ascii_uppercase())
		&& name
			.chars()
			.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// What runs the code in a string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Context {
	/// A derivation's builder: a phase or hook, or `runCommand`. The
	/// derivation's attributes and outputs are shell variables.
	Builder,
	/// A script that does not run in a builder.
	Script,
	/// Nothing says it is shell code.
	Other,
}

/// What the place of a string says about it: the value of a phase, hook or
/// script attribute, or the argument of a script writer.
fn context(node: ast::AnyNode<'_>) -> Context {
	let mut current = node.parent();
	// `text = ''...''`, which is code or not depending on what it is part of.
	let mut text = false;
	while let Some(parent) = current {
		if let Some(binding) = parent.cast::<ast::AttrpathValue>() {
			let path: Vec<&str> = binding
				.attrpath()
				.into_iter()
				.flat_map(|p| p.attrs())
				.map(|a| a.text())
				.collect();
			let name = path.last().copied().unwrap_or_default();
			if name.ends_with("Phase") || name.ends_with("Hook") || name == "buildCommand" {
				return Context::Builder;
			}
			// `preFixup`, `postInstall`, but not `prefix` or `postgresql`.
			let phase = |prefix: &str| {
				name.strip_prefix(prefix)
					.is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_uppercase()))
			};
			if phase("pre") || phase("post") {
				return Context::Builder;
			}
			if path.iter().any(|a| a.contains("cript")) || name.contains("ommand") {
				return Context::Script;
			}
			if name != "text" {
				return Context::Other;
			}
			text = true;
		}
		if let Some(apply) = parent.cast::<ast::Apply>()
			&& let Some(function) = call(apply).0
		{
			if !text && function.starts_with("runCommand") {
				return Context::Builder;
			}
			if function == "writeShellApplication"
				|| !text
					&& (function.starts_with("writeShellScript")
						|| function.starts_with("writeScript"))
			{
				return Context::Script;
			}
		}
		if parent.cast::<ast::Lambda>().is_some() || parent.cast::<ast::LetIn>().is_some() {
			return Context::Other;
		}
		current = parent.parent();
	}
	Context::Other
}

/// The escape for a literal `${` in a string.
fn escape(multiline: bool) -> &'static str {
	if multiline { "''" } else { "\\" }
}

/// Add how to pass `literal` to the shell, as a note and a repair.
fn escaped(diagnostic: Diagnostic, literal: &str, multiline: bool) -> Diagnostic {
	let escape = escape(multiline);
	let start = diagnostic.range.start;
	diagnostic
		.note(format!(
			"to pass it to the shell, escape it as `{escape}{literal}`"
		))
		.fix(
			format!("escape it for the shell: `{escape}{literal}`"),
			vec![Edit {
				range: start..start,
				text: escape.to_owned(),
			}],
		)
}

/// An interpolation that reads a Nix variable where the shell reads one of its
/// own: `${name}`, `${name-word}`, `${name+word}`, `${name?word}` or
/// `${name//pattern/word}`.
fn variable(
	scopes: &Scopes<'_>,
	supply: &Supply,
	string: ast::Str<'_>,
	script: &Script,
	interpol: ast::Interpol<'_>,
	expr: ast::Expr<'_>,
) -> Option<(&'static str, String)> {
	const DEFAULT: &str = "a shell default-value expansion";
	let text = &interpol.text()[2..];
	let ident = match expr {
		ast::Expr::Ident(ident) => ident,
		ast::Expr::BinOp(op)
			if matches!(
				op.operator(),
				Some(ast::BinOpKind::Update | ast::BinOpKind::Add)
			) =>
		{
			match op.lhs()? {
				ast::Expr::Ident(ident) => ident,
				_ => return None,
			}
		}
		ast::Expr::HasAttr(has) => match has.expr()? {
			ast::Expr::Ident(ident) => ident,
			_ => return None,
		},
		_ => return None,
	};
	// Whether the operator needs no other evidence, because the shell form
	// is not one a Nix author writes.
	let end = text
		.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
		.unwrap_or(text.len());
	let (name, rest) = text.split_at(end);
	let (meaning, plain) = match rest.as_bytes() {
		[b'}', ..] => ("a shell variable", true),
		[b'-', b'}', ..] => (DEFAULT, false),
		[b'-' | b'+' | b'?', ..] => (DEFAULT, true),
		[b'/', b'/', ..] => (
			"a shell substitution expansion",
			!matches!(expr, ast::Expr::BinOp(op) if matches!(
				op.rhs(),
				Some(ast::Expr::PathRel(_) | ast::Expr::PathAbs(_))
			)),
		),
		_ => return None,
	};
	if !is_name(name) {
		return None;
	}
	let reference = scopes
		.refs
		.iter()
		.find(|r| r.ident.text_range() == ident.text_range())?;
	let possible = match &reference.resolution {
		Resolution::Unbound => false,
		resolution => match supply.of_resolution(ident.text(), resolution)? {
			Supplier::Decided(_) => return None,
			Supplier::Missing => false,
			Supplier::OneOf(_) => true,
		},
	};
	let meant = !plain
		|| upper_shell_name(name) && (!possible || context(string.any()) != Context::Other)
		|| if possible {
			let start = usize::from(interpol.text_range().start());
			shell_sets(script.before(start), name) && !passes_on(string, script, name)
		} else {
			shell_sets(&script.text, name)
		};
	meant.then(|| {
		let ident = ident.text();
		(
			meaning,
			if possible {
				format!(
					"Nix reads the Nix variable `{ident}`, which only a `with` set could supply"
				)
			} else {
				format!("Nix reads the Nix variable `{ident}`, which is undefined")
			},
		)
	})
}

/// Whether the shell variable `name` gets the Nix value of the same name, as
/// in `name=${name}`.
fn passes_on(string: ast::Str<'_>, script: &Script, name: &str) -> bool {
	string
		.child_nodes()
		.filter_map(|child| child.cast::<ast::Interpol>())
		.filter(
			|interpol| matches!(interpol.expr(), Some(ast::Expr::Ident(ident)) if ident.text() == name),
		)
		.any(|interpol| {
			let before = script.before(usize::from(interpol.text_range().start()));
			before
				.rsplit([' ', '\t', '\n', ';', '&', '|', '('])
				.next()
				.and_then(|word| word.strip_prefix(name))
				.is_some_and(|rest| rest.starts_with('=') || rest.starts_with("+="))
		})
}

fn forward(
	scopes: &Scopes<'_>,
	supply: &Supply,
	string: ast::Str<'_>,
	script: &Script,
	out: &mut Vec<Diagnostic>,
) {
	let multiline = string.is_multiline();
	for child in string.child_nodes() {
		let Some(interpol) = child.cast::<ast::Interpol>() else {
			continue;
		};
		let Some(expr) = interpol.expr() else {
			continue;
		};
		let text = interpol.text();
		// Each is a warning: the static checks know whether what Nix reads
		// fails and whether it is evaluated, and `diagnostics` takes the
		// severity from them.
		let meaning = match expr {
			ast::Expr::Literal(literal) => match literal.kind() {
				ast::LiteralKind::Integer(_) => Some((
					"a positional shell parameter",
					"Nix reads it as an interpolated integer, which fails".to_owned(),
				)),
				ast::LiteralKind::Uri(_) => shell_expansion(&text[2..]).map(|meaning| {
					(
						meaning,
						format!(
							"Nix reads it as a URI literal, so the string contains the plain text `{}`",
							literal.text()
						),
					)
				}),
				ast::LiteralKind::Float(_) => None,
			},
			ast::Expr::UnaryOp(op) if op.operator() == Some(UnaryOpKind::Invert) => Some((
				"an indirect shell expansion",
				"Nix reads it as a negated Boolean, which cannot be interpolated".to_owned(),
			)),
			// `_` is not allowed in a URI scheme, so `NAME_X:-word` is a function.
			ast::Expr::Lambda(lambda)
				if matches!(lambda.param(), Some(ast::Param::IdentParam(_)))
					&& text[2..]
						.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_')
						.starts_with(":-") =>
			{
				Some((
					"a shell default-value expansion",
					"Nix reads it as a function, which cannot be interpolated".to_owned(),
				))
			}
			ast::Expr::PathRel(path) if !path.text().starts_with('.') => Some((
				"a shell substitution expansion",
				"Nix reads it as a relative path and copies that file to the store".to_owned(),
			)),
			ast::Expr::Apply(apply)
				if matches!(apply.lambda(), Some(ast::Expr::Ident(_)))
					&& matches!(apply.argument(), Some(ast::Expr::List(_)))
					&& apply.lambda().map(|f| f.text_range().end())
						== apply.argument().map(|a| a.text_range().start()) =>
			{
				Some((
					"a shell array element",
					"Nix reads it as a function call with a list".to_owned(),
				))
			}
			_ => variable(scopes, supply, string, script, interpol, expr),
		};
		let Some((meaning, consequence)) = meaning else {
			continue;
		};
		let start = usize::from(interpol.text_range().start());
		let end = usize::from(interpol.text_range().end());
		out.push(escaped(
			Diagnostic::new(
				start..end,
				Severity::Warning,
				"shell-expansion",
				format!("`{text}` looks like {meaning}, but {consequence}"),
			),
			text,
			multiline,
		));
	}
}

/// Whether the shell code in `text` sets `name` itself.
fn shell_sets(text: &str, name: &str) -> bool {
	let is_name = |word: &str| word.split('=').next() == Some(name);
	// `${name:=word}` and `${name=word}`
	let assigned = text.split("${").skip(1).any(|expansion| {
		expansion
			.strip_prefix(name)
			.is_some_and(|rest| rest.starts_with(":=") || rest.starts_with('='))
	});
	assigned
		|| text
			.replace("\\\n", " ")
			.split(['\n', ';', '(', ')', '|', '&', '{', '}', '`'])
			.any(|command| {
				let words: Vec<&str> = command.split_whitespace().collect();
				words.iter().enumerate().any(|(i, word)| {
					if word
						.strip_prefix(name)
						.is_some_and(|rest| ["=", "+=", "["].iter().any(|op| rest.starts_with(op)))
					{
						return true;
					}
					let rest = &words[i + 1..];
					match *word {
						"for" | "read" | "let" | "local" | "export" | "declare" | "typeset"
						| "readonly" | "select" | "mapfile" | "readarray" | "getopts" => {
							rest.iter().any(|w| is_name(w))
						}
						"printf" => rest
							.iter()
							.zip(rest.iter().skip(1))
							.any(|(option, variable)| *option == "-v" && *variable == name),
						_ => false,
					}
				})
			})
}

/// Whether the shell code in a string or in the text interpolated into it sets
/// `name`.
fn string_sets(string: ast::Str<'_>, name: &str) -> bool {
	string
		.any()
		.descendants()
		.filter_map(|node| node.cast::<ast::Str>())
		.any(|string| shell_sets(&Script::new(string).text, name))
}

/// The variables every builder of `mkDerivation` and `runCommand` has.
const BUILDER_VARIABLES: &[&str] = &[
	"out",
	"name",
	"outputs",
	"system",
	"builder",
	"stdenv",
	"prefix",
	"sourceRoot",
	"phase",
	"output",
];

/// Attributes whose own attributes are variables of the shell code beside them.
const ENVIRONMENTS: &[&str] = &["env", "environment", "runtimeEnv", "derivationArgs"];

/// Whether the set `expr` defines an attribute `name`; `None` if it is not
/// written out, so its attributes are not known here.
fn defines(expr: ast::Expr<'_>, name: &str) -> Option<bool> {
	use noxi_eval::syntax::ast::HasEntry;
	match strip_parens(expr) {
		ast::Expr::AttrSet(set) => {
			let mut unknown = false;
			for entry in set.entries() {
				match entry {
					ast::Entry::AttrpathValue(binding) => {
						let mut path = binding.attrpath().into_iter().flat_map(|p| p.attrs());
						match path.next().and_then(|a| static_attr(&a)) {
							Some(found) if found == name => return Some(true),
							Some(found) if ENVIRONMENTS.contains(&found.as_ref()) => {
								let inner = match path.next() {
									Some(attr) => static_attr(&attr).map(|a| a == name),
									None => binding.value().and_then(|value| defines(value, name)),
								};
								match inner {
									Some(true) => return Some(true),
									Some(false) => {}
									None => unknown = true,
								}
							}
							// Each output is a variable with its path.
							Some(found) if found == "outputs" => {
								match binding.value().map(strip_parens) {
									Some(ast::Expr::List(list))
										if list.items().all(|i| matches!(i, ast::Expr::Str(_))) =>
									{
										if list
											.items()
											.any(|i| i.text().trim_matches(['"', '\'']) == name)
										{
											return Some(true);
										}
									}
									_ => unknown = true,
								}
							}
							Some(_) => {}
							None => unknown = true,
						}
					}
					ast::Entry::Inherit(inherit) => {
						for attr in inherit.attrs() {
							match static_attr(&attr) {
								Some(found) if found == name => return Some(true),
								Some(_) => {}
								None => unknown = true,
							}
						}
					}
				}
			}
			(!unknown).then_some(false)
		}
		ast::Expr::BinOp(op) if op.operator() == Some(ast::BinOpKind::Update) => {
			let sides = [op.lhs()?, op.rhs()?].map(|side| defines(side, name));
			if sides.contains(&Some(true)) {
				Some(true)
			} else if sides.contains(&None) {
				None
			} else {
				Some(false)
			}
		}
		_ => None,
	}
}

/// The phases of a build, which run in one shell in this order.
const PHASES: &[&str] = &[
	"unpackPhase",
	"patchPhase",
	"configurePhase",
	"buildPhase",
	"checkPhase",
	"installPhase",
	"fixupPhase",
	"installCheckPhase",
	"distPhase",
];

/// When a phase or a hook around it, such as `preBuild`, runs.
fn phase_order(name: &str) -> Option<usize> {
	let (stem, part) = match (name.strip_prefix("pre"), name.strip_prefix("post")) {
		(Some(stem), _) => (stem, 0),
		(_, Some(stem)) => (stem, 2),
		_ => (name.strip_suffix("Phase")?, 1),
	};
	let phase = PHASES.iter().position(|phase| {
		phase
			.strip_suffix("Phase")
			.is_some_and(|phase| phase.eq_ignore_ascii_case(stem))
	})?;
	Some(3 * phase + part)
}

/// Whether a string in `set` sets the shell variable `name`, or runs code
/// that may, before the attribute `own` of the set runs.
fn phases_set(set: ast::AttrSet<'_>, own: ast::AnyNode<'_>, name: &str) -> bool {
	use noxi_eval::syntax::ast::HasEntry;
	let order = |binding: ast::AttrpathValue<'_>| phase_order(binding.attrpath()?.text());
	let now = own.cast::<ast::AttrpathValue>().and_then(order);
	set.entries()
		.filter(|entry| match entry {
			ast::Entry::AttrpathValue(binding) => match (order(*binding), now) {
				(Some(other), Some(now)) => other < now,
				_ => true,
			},
			ast::Entry::Inherit(_) => true,
		})
		.flat_map(|entry| match entry {
			ast::Entry::AttrpathValue(binding) => binding.any().descendants(),
			ast::Entry::Inherit(inherit) => inherit.any().descendants(),
		})
		.filter_map(|node| node.cast::<ast::Str>())
		.map(Script::new)
		.any(|script| script.runs_other_code() || shell_sets(&script.text, name))
}

/// Whether the environment of the code in `node` may have `name`: an
/// enclosing set has the attribute, which `mkDerivation` and similar
/// functions export to the builder, the builder sets it, or another phase
/// does, which runs in the same shell.
fn exported(node: ast::AnyNode<'_>, name: &str, context: Context) -> bool {
	if context == Context::Builder && BUILDER_VARIABLES.contains(&name) {
		return true;
	}
	let mut child = node;
	while let Some(parent) = child.parent() {
		if let Some(set) = parent.cast::<ast::AttrSet>()
			&& (defines(ast::Expr::AttrSet(set), name) != Some(false)
				|| context == Context::Builder && phases_set(set, child, name))
		{
			return true;
		}
		// `mkDerivation (common // { ... })`
		if let Some(op) = parent.cast::<ast::BinOp>()
			&& op.operator() == Some(ast::BinOpKind::Update)
			&& defines(ast::Expr::BinOp(op), name) != Some(false)
		{
			return true;
		}
		// `runCommand name environment code`
		if let Some(apply) = parent.cast::<ast::Apply>()
			&& let (Some(function), arguments) = call(apply)
			&& function.starts_with("runCommand")
			&& arguments
				.iter()
				.skip(1)
				.filter(|argument| argument.id() != child.id())
				.any(|argument| defines(*argument, name) != Some(false))
		{
			return true;
		}
		child = parent;
	}
	false
}

/// Whether a string is documentation or a pattern, where a literal `${name}`
/// is the point: an option's `description`, `defaultText` or `example`, the
/// text of `literalExpression` and similar, or the patterns of
/// `replaceStrings`.
fn literal_context(node: ast::AnyNode<'_>) -> bool {
	let mut current = node.parent();
	while let Some(parent) = current {
		if let Some(binding) = parent.cast::<ast::AttrpathValue>() {
			let name = binding
				.attrpath()
				.and_then(|p| p.attrs().last())
				.map(|a| a.text().to_owned())
				.unwrap_or_default();
			if matches!(
				name.as_str(),
				"description" | "longDescription" | "defaultText" | "example"
			) {
				return true;
			}
		}
		if let Some(apply) = parent.cast::<ast::Apply>() {
			let last = call(apply).0.unwrap_or_default();
			if matches!(
				last,
				"replaceStrings"
					| "literalExpression"
					| "literalExample"
					| "literalMD"
					| "mdDoc"
					| "literalCode"
			) {
				return true;
			}
		}
		if parent.cast::<ast::Lambda>().is_some() {
			return false;
		}
		current = parent.parent();
	}
	false
}

fn reverse(scopes: &Scopes<'_>, string: ast::Str<'_>, script: &Script, out: &mut Vec<Diagnostic>) {
	if script.escaped.is_empty() {
		return;
	}
	let context = context(string.any());
	if context == Context::Other || literal_context(string.any()) || script.runs_other_code() {
		return;
	}
	let Some(literal_parts) = script.literal_parts() else {
		return;
	};
	let escape = escape(string.is_multiline());
	let whole = string.text();
	let base = usize::from(string.text_range().start());
	for escaped in &script.escaped {
		let name = escaped.body.as_str();
		let literal = format!("{escape}${{{name}}}");
		if !is_name(name)
			|| upper_shell_name(name)
			|| !whole[escaped.start - base..].starts_with(&literal)
			|| literal_parts.iter().any(|part| part.contains(&escaped.at))
		{
			continue;
		}
		let scope = scopes.scope_at(escaped.start as u32);
		let Resolution::Lexical(def) = scopes.resolve(name, scope) else {
			continue;
		};
		if scopes.defs[def].kind != DefKind::Let
			|| string_sets(string, name)
			|| exported(string.any(), name, context)
		{
			continue;
		}
		let start = escaped.start;
		out.push(
			Diagnostic::new(
				start..start + literal.len(),
				Severity::Warning,
				"escaped-interpolation",
				format!(
					"`{literal}` passes `${{{name}}}` to the shell, but `{name}` is a Nix `let` binding here, and nothing here sets a shell variable `{name}`"
				),
			)
			.note(format!(
				"the shell expands a variable that is not set to nothing; to insert the Nix value write `${{{name}}}`"
			))
			.fix(
				format!("interpolate the Nix binding: `${{{name}}}`"),
				vec![Edit {
					range: start..start + escape.len(),
					text: String::new(),
				}],
			),
		);
	}
}

/// The diagnostics of a parsed file.
pub fn check(scopes: &Scopes<'_>, supply: &Supply) -> Vec<Diagnostic> {
	let mut out = Vec::new();
	for node in scopes.tree.expr().descendants() {
		let Some(string) = node.cast::<ast::Str>() else {
			continue;
		};
		// Attribute names that are strings are not shell code.
		if node
			.parent()
			.is_some_and(|p| p.kind() == SyntaxKind::NODE_ATTRPATH)
		{
			continue;
		}
		let script = Script::new(string);
		forward(scopes, supply, string, &script, &mut out);
		reverse(scopes, string, &script, &mut out);
	}
	out
}

/// For a file that does not parse, the interpolations that look like shell
/// expansions. Only the ones that Nix cannot parse on their own are errors.
pub fn check_unparsed(src: &str) -> Vec<Diagnostic> {
	let mut out = Vec::new();
	let mut offset = 0;
	// Whether each open string is an indented string.
	let mut strings: Vec<bool> = Vec::new();
	for (kind, text) in rnix::tokenize(src) {
		match kind {
			SyntaxKind::TOKEN_STRING_START => strings.push(text == "''"),
			SyntaxKind::TOKEN_STRING_END => {
				strings.pop();
			}
			SyntaxKind::TOKEN_INTERPOL_START => {
				if let Some(&multiline) = strings.last()
					&& let Some(meaning) = shell_expansion(&src[offset + 2..])
				{
					let line_end = src[offset..].find('\n').map_or(src.len(), |e| offset + e);
					let end = src[offset..line_end]
						.find('}')
						.map_or(line_end, |e| offset + e + 1);
					let literal = &src[offset..end];
					let (severity, consequence) = if crate::db::parses(&format!("\"{literal}\"")) {
						(
							Severity::Warning,
							format!(
								"`{literal}` looks like {meaning}, but Nix reads it as an interpolation"
							),
						)
					} else {
						(
							Severity::Error,
							format!(
								"`{literal}` is {meaning}, which is not Nix syntax, so the file does not parse"
							),
						)
					};
					out.push(escaped(
						Diagnostic::new(offset..end, severity, "shell-expansion", consequence),
						literal,
						multiline,
					));
				}
			}
			_ => {}
		}
		offset += text.len();
	}
	out
}
