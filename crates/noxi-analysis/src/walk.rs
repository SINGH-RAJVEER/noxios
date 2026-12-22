//! Visit the expressions of a file with the environment each one is
//! evaluated in, as the evaluator would build it with unknown function
//! arguments.

use noxi_eval::syntax::ast::{self, AstNode, HasEntry};

use crate::eval::{EnvId, Eval};
use crate::merge::Member;
use crate::scope::{interpolations, static_attr};

/// Visit `node` (an expression or an `inherit`) and, if `visit` returns
/// true, everything below it.
pub fn walk<'a, 'd, F>(eval: &mut Eval<'a, 'd>, expr: ast::Expr<'a>, env: EnvId, visit: &mut F)
where
	F: FnMut(&mut Eval<'a, 'd>, ast::AnyNode<'a>, EnvId) -> bool,
{
	if crate::interrupt::requested() || !visit(eval, expr.any(), env) {
		return;
	}
	match expr {
		ast::Expr::Lambda(lambda) => {
			let inner = eval.static_lambda_env(&lambda, env);
			if let Some(ast::Param::Pattern(pattern)) = lambda.param() {
				for entry in pattern.pat_entries() {
					if let Some(default) = entry.default() {
						walk(eval, default, inner, visit);
					}
				}
			}
			if let Some(body) = lambda.body() {
				walk(eval, body, inner, visit);
			}
		}
		ast::Expr::LetIn(let_in) => {
			let inner = eval.let_env(&let_in, env);
			entries(eval, &let_in, inner, visit);
			if let Some(body) = let_in.body() {
				walk(eval, body, inner, visit);
			}
		}
		ast::Expr::LegacyLet(legacy) => {
			let (inner, _) = eval.rec_env(&legacy, env);
			entries(eval, &legacy, inner, visit);
		}
		ast::Expr::AttrSet(set) => {
			let members = eval.merges.members(&set);
			if !members.is_empty() {
				merged(eval, &set, &members, env, visit);
			} else if eval.merges.is_recursive(&set) {
				let (inner, _) = eval.rec_env(&set, env);
				entries(eval, &set, inner, visit);
			} else {
				entries(eval, &set, env, visit);
			}
		}
		ast::Expr::With(with) => {
			if let Some(namespace) = with.namespace() {
				walk(eval, namespace, env, visit);
			}
			let inner = eval.with_env(&with, env);
			if let Some(body) = with.body() {
				walk(eval, body, inner, visit);
			}
		}
		ast::Expr::Str(_)
		| ast::Expr::PathAbs(_)
		| ast::Expr::PathRel(_)
		| ast::Expr::PathHome(_) => {
			for e in interpolations(expr.any()) {
				walk(eval, e, env, visit);
			}
		}
		_ => {
			for child in expr.child_nodes() {
				if let Some(path) = child.cast::<ast::Attrpath>() {
					attrs(eval, path.attrs(), env, visit);
				} else if let Some(e) = child.cast::<ast::Expr>() {
					walk(eval, e, env, visit);
				}
			}
		}
	}
}

fn attrs<'a, 'd, F>(
	eval: &mut Eval<'a, 'd>,
	attrs: impl Iterator<Item = ast::Attr<'a>>,
	env: EnvId,
	visit: &mut F,
) where
	F: FnMut(&mut Eval<'a, 'd>, ast::AnyNode<'a>, EnvId) -> bool,
{
	for attr in attrs {
		match attr {
			ast::Attr::Ident(_) => {}
			ast::Attr::Dynamic(dynamic) => {
				if let Some(e) = dynamic.expr() {
					walk(eval, e, env, visit);
				}
			}
			ast::Attr::Str(s) => walk(eval, ast::Expr::Str(s), env, visit),
		}
	}
}

fn entries<'a, 'd, F>(eval: &mut Eval<'a, 'd>, node: &impl HasEntry<'a>, env: EnvId, visit: &mut F)
where
	F: FnMut(&mut Eval<'a, 'd>, ast::AnyNode<'a>, EnvId) -> bool,
{
	eval.merges.add(node);
	for entry in node.entries() {
		match entry {
			ast::Entry::AttrpathValue(binding) => {
				if eval.merges.is_absorbed(&binding) {
					continue;
				}
				if let Some(path) = binding.attrpath() {
					attrs(eval, path.attrs(), env, visit);
				}
				if let Some(value) = binding.value() {
					walk(eval, value, env, visit);
				}
			}
			ast::Entry::Inherit(inherit) => {
				if !visit(eval, inherit.any(), env) {
					continue;
				}
				if let Some(from) = inherit.from().and_then(|f| f.expr()) {
					walk(eval, from, env, visit);
				}
				attrs(eval, inherit.attrs(), env, visit);
			}
		}
	}
}

/// Visit a `rec` literal and the definitions merged into it. Their values
/// depend on each other across the file, so the names they share are unknown.
fn merged<'a, 'd, F>(
	eval: &mut Eval<'a, 'd>,
	set: &ast::AttrSet<'a>,
	members: &[Member<'a>],
	env: EnvId,
	visit: &mut F,
) where
	F: FnMut(&mut Eval<'a, 'd>, ast::AnyNode<'a>, EnvId) -> bool,
{
	let own = set.entries().flat_map(|entry| -> Vec<ast::Attr<'a>> {
		match entry {
			ast::Entry::AttrpathValue(binding) => binding
				.attrpath()
				.and_then(|p| p.attrs().next())
				.into_iter()
				.collect(),
			ast::Entry::Inherit(inherit) => inherit.attrs().collect(),
		}
	});
	let names: Vec<String> = own
		.chain(members.iter().map(|member| member.name))
		.filter_map(|attr| static_attr(&attr))
		.collect();
	let inner = eval.unknown_env(names, env);
	entries(eval, set, inner, visit);
	for member in members {
		let Some(binding) = member.node.cast::<ast::AttrpathValue>() else {
			continue;
		};
		let path = binding.attrpath().into_iter().flat_map(|p| p.attrs());
		attrs(eval, path.skip(member.consumed), inner, visit);
		if let Some(value) = binding.value() {
			walk(eval, value, inner, visit);
		}
	}
}

/// The innermost expression containing `offset` and its environment.
pub fn env_at<'a>(
	eval: &mut Eval<'a, '_>,
	root: ast::Expr<'a>,
	offset: u32,
) -> (ast::AnyNode<'a>, EnvId) {
	let mut found = (root.any(), crate::eval::ROOT);
	walk(eval, root, crate::eval::ROOT, &mut |_, node, env| {
		let range = node.text_range();
		let inside = u32::from(range.start()) <= offset && offset <= u32::from(range.end());
		if inside {
			found = (node, env);
		}
		inside
	});
	found
}
