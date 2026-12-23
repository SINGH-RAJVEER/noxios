//! Helper functions for extending the compiler with more linter-like
//! functionality while compiling (i.e. smarter warnings).

use super::*;

use ast::Expr;

/// Optimise the given expression where possible.
pub(super) fn optimise_expr<'a>(
	c: &mut Compiler,
	slot: LocalIdx,
	expr: ast::Expr<'a>,
) -> ast::Expr<'a> {
	match expr {
		Expr::BinOp(_) => optimise_bin_op(c, slot, expr),
		_ => expr,
	}
}

enum LitBool<'a> {
	Expr(Expr<'a>),
	True(Expr<'a>),
	False(Expr<'a>),
}

/// Is this a literal boolean, or something else?
fn is_lit_bool(expr: ast::Expr<'_>) -> LitBool<'_> {
	if let ast::Expr::Ident(ident) = &expr {
		match ident.ident_token().unwrap().text() {
			"true" => LitBool::True(expr),
			"false" => LitBool::False(expr),
			_ => LitBool::Expr(expr),
		}
	} else {
		LitBool::Expr(expr)
	}
}

/// Detect useless binary operations (i.e. useless bool comparisons).
fn optimise_bin_op<'a>(c: &mut Compiler, slot: LocalIdx, expr: ast::Expr<'a>) -> ast::Expr<'a> {
	use ast::BinOpKind;

	if let Expr::BinOp(op) = &expr {
		let lhs = is_lit_bool(op.lhs().unwrap());
		let rhs = is_lit_bool(op.rhs().unwrap());

		// Most operators have no literal to look at.
		if matches!((&lhs, &rhs), (LitBool::Expr(_), LitBool::Expr(_))) {
			return expr;
		}

		// bail out of this check if the user has overridden either `true`
		// or `false` identifiers. Note that they will have received a
		// separate warning about this for shadowing the global(s).
		if c.is_user_defined("true") || c.is_user_defined("false") {
			return expr;
		}

		match (op.operator().unwrap(), lhs, rhs) {
			// The left operand of an operator can fail, and the right one is
			// still checked for being a Boolean after a literal that does not
			// decide. Folding either away would lose the error, so these keep
			// the operator.
			(BinOpKind::Or, LitBool::False(f), LitBool::Expr(_))
			| (BinOpKind::Or, LitBool::Expr(_), LitBool::False(f)) => {
				c.emit_warning(
					&f,
					WarningKind::UselessBoolOperation(
						"this `false` has no effect on the result of the comparison",
					),
				);
			}

			(BinOpKind::And, LitBool::True(t), LitBool::Expr(_))
			| (BinOpKind::And, LitBool::Expr(_), LitBool::True(t)) => {
				c.emit_warning(
					&t,
					WarningKind::UselessBoolOperation(
						"this `true` has no effect on the result of the comparison",
					),
				);
			}

			(BinOpKind::Or, LitBool::Expr(_), LitBool::True(_)) => {
				c.emit_warning(
					op,
					WarningKind::UselessBoolOperation("this expression is always true"),
				);
			}

			(BinOpKind::And, LitBool::Expr(_), LitBool::False(_)) => {
				c.emit_warning(
					op,
					WarningKind::UselessBoolOperation("this expression is always false"),
				);
			}

			// The left operand decides alone, and the right one is dead code.
			(BinOpKind::Or, LitBool::True(t), rhs) => {
				c.emit_warning(
					op,
					WarningKind::UselessBoolOperation("this expression is always true"),
				);

				if let LitBool::Expr(other) = rhs {
					c.compile_dead_code(slot, other);
				}

				return t;
			}

			(BinOpKind::And, LitBool::False(f), rhs) => {
				c.emit_warning(
					op,
					WarningKind::UselessBoolOperation("this expression is always false"),
				);

				if let LitBool::Expr(other) = rhs {
					c.compile_dead_code(slot, other);
				}

				return f;
			}

			_ => { /* nothing to optimise */ }
		}
	}

	expr
}
