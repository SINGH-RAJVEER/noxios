//! Definitions of one attribute that the parser merges into a single set,
//! when one of them is a `rec { }` literal.
//!
//! In `{ a = rec { b = d; }; a.d = 2; }` the parser adds `d` to the literal,
//! so `d` is in scope in it, and the value of `a.d` is in its scope too. That
//! holds for the first definition only: in `{ a.d = 2; a = rec { b = 1; }; }`
//! the literal is added to a set that is not recursive and its own `rec` has
//! no effect.

use std::collections::{HashMap, HashSet};

use noxi_eval::syntax::ast::{self, AstNode, HasEntry};
use rnix::TextRange;

use crate::eval::strip_parens;
use crate::scope::static_attr;

/// A definition outside a `rec` literal that is merged into it.
#[derive(Clone, Copy)]
pub struct Member<'a> {
	pub node: ast::AnyNode<'a>,
	/// The attribute it adds to the literal, as written.
	pub name: ast::Attr<'a>,
	/// The attributes of the path up to and including `name`.
	pub consumed: usize,
}

/// The merges found so far, by the node ids of one tree.
#[derive(Default)]
pub struct Merges<'a> {
	/// What is merged into a `rec` literal from outside it.
	members: HashMap<u32, Vec<Member<'a>>>,
	/// The bindings among them, which are read in the literal's scope.
	absorbed: HashSet<u32>,
	/// `rec` literals whose `rec` has no effect.
	plain: HashSet<u32>,
}

/// One attribute that a set or `let` defines, with its path from there.
struct Contribution<'a> {
	path: Vec<String>,
	/// How many attributes of the path enclose the node.
	prefix: usize,
	node: ast::AnyNode<'a>,
	/// The value, if it is a `rec` literal.
	rec: Option<ast::AttrSet<'a>>,
	/// The index after the last contribution inside the value.
	end: usize,
}

fn contributions<'a>(
	entries: impl Iterator<Item = ast::Entry<'a>>,
	prefix: &[String],
	out: &mut Vec<Contribution<'a>>,
) {
	for entry in entries {
		match entry {
			ast::Entry::AttrpathValue(binding) => {
				let Some(own) = binding.attrpath().and_then(|p| {
					p.attrs()
						.map(|a| static_attr(&a))
						.collect::<Option<Vec<_>>>()
				}) else {
					continue;
				};
				let path = [prefix, &own].concat();
				let at = out.len();
				let set = match binding.value().map(strip_parens) {
					Some(ast::Expr::AttrSet(set)) => Some(set),
					_ => None,
				};
				out.push(Contribution {
					path: path.clone(),
					prefix: prefix.len(),
					node: binding.any(),
					rec: set.filter(|set| set.rec_token().is_some()),
					end: 0,
				});
				if let Some(set) = set {
					contributions(set.entries(), &path, out);
				}
				out[at].end = out.len();
			}
			ast::Entry::Inherit(inherit) => {
				for attr in inherit.attrs() {
					if let Some(name) = static_attr(&attr) {
						out.push(Contribution {
							path: [prefix, &[name]].concat(),
							prefix: prefix.len(),
							node: inherit.any(),
							rec: None,
							end: out.len() + 1,
						});
					}
				}
			}
		}
	}
}

impl<'a> Merges<'a> {
	/// Find the merges among the entries of `node`.
	pub fn add(&mut self, node: &impl HasEntry<'a>) {
		// Only definitions that share their first attribute are merged.
		let mut groups: HashMap<String, Vec<ast::Entry<'a>>> = HashMap::new();
		for entry in node.entries() {
			if let ast::Entry::AttrpathValue(binding) = entry
				&& let Some(name) = binding
					.attrpath()
					.and_then(|p| p.attrs().next())
					.and_then(|first| static_attr(&first))
			{
				groups.entry(name).or_default().push(entry);
			}
		}
		for group in groups.into_values().filter(|group| group.len() > 1) {
			let mut all = Vec::new();
			contributions(group.into_iter(), &[], &mut all);
			for (at, literal) in all.iter().enumerate() {
				let Some(set) = literal.rec else { continue };
				let depth = literal.path.len();
				if all[..at].iter().any(|c| c.path.starts_with(&literal.path)) {
					self.plain.insert(set.id());
					continue;
				}
				for member in &all[literal.end..] {
					if member.prefix > depth
						|| member.path.len() <= depth
						|| !member.path.starts_with(&literal.path)
					{
						continue;
					}
					let own = depth - member.prefix;
					let name = match member.node.cast::<ast::Inherit>() {
						Some(inherit) => inherit.attrs().find(|a| {
							static_attr(a).as_deref() == member.path.last().map(String::as_str)
						}),
						None => {
							self.absorbed.insert(member.node.id());
							member
								.node
								.cast::<ast::AttrpathValue>()
								.and_then(|b| b.attrpath())
								.and_then(|p| p.attrs().nth(own))
						}
					};
					if let Some(name) = name {
						self.members.entry(set.id()).or_default().push(Member {
							node: member.node,
							name,
							consumed: own + 1,
						});
					}
				}
			}
		}
	}

	/// Whether `binding` is read in the scope of a `rec` literal elsewhere.
	pub fn is_absorbed(&self, binding: &ast::AttrpathValue<'a>) -> bool {
		self.absorbed.contains(&binding.id())
	}

	/// Whether the attributes of a set literal are in scope in it.
	pub fn is_recursive(&self, set: &ast::AttrSet<'a>) -> bool {
		set.rec_token().is_some() && !self.plain.contains(&set.id())
	}

	/// What is merged into a `rec` literal from outside it.
	pub fn members(&self, set: &ast::AttrSet<'a>) -> Vec<Member<'a>> {
		self.members.get(&set.id()).cloned().unwrap_or_default()
	}
}

impl Member<'_> {
	pub fn range(&self) -> TextRange {
		self.name.text_range()
	}
}
