//! Expression formatting aligned with `go/types/exprstring.go` and `go/printer`'s
//! precedence-sensitive compact binary operator spacing.
use super::{ExprSpacing, Writer};
use crate::syntax::ast::expression::{Expr, ExprId, ExprKind};
use crate::syntax::lexer::Lexer;

impl Writer<'_> {
    pub(super) fn write_expr(
        &mut self,
        expressions: &[Expr],
        id: ExprId,
        expr_depth: usize,
        depth: usize,
        indent: usize,
    ) -> Option<()> {
        self.step(depth)?;
        let expr = expressions.get(id.index())?;
        match &expr.kind {
            ExprKind::Missing => return None,
            ExprKind::Name | ExprKind::Literal(_) => {
                self.push(self.slice(expr.span.clone())?)?;
            }
            ExprKind::Type => {
                self.write_embedded(expr.span.clone(), false, depth + 1, indent)?;
            }
            ExprKind::Composite {
                literal_type,
                elements,
            } => {
                if let Some(ty) = literal_type {
                    self.write_expr(expressions, *ty, expr_depth, depth + 1, indent)?;
                }
                self.push_char('{')?;
                match self.options.expr_spacing {
                    ExprSpacing::Always => {
                        if !elements.is_empty() {
                            self.push("…")?;
                        }
                    }
                    ExprSpacing::GoPrinter => {
                        for (index, element) in elements.iter().enumerate() {
                            if index > 0 {
                                self.push(", ")?;
                            }
                            self.write_expr(expressions, *element, 1, depth + 1, indent)?;
                        }
                    }
                }
                self.push_char('}')?;
            }
            ExprKind::KeyValue { key, value } => {
                self.write_expr(expressions, *key, 1, depth + 1, indent)?;
                self.push(": ")?;
                self.write_expr(expressions, *value, 1, depth + 1, indent)?;
            }
            ExprKind::FunctionLiteral { signature, .. } => {
                if self.options.expr_spacing == ExprSpacing::GoPrinter {
                    return None;
                }
                self.push_char('(')?;
                self.write_embedded(signature.clone(), false, depth + 1, indent)?;
                self.push(" literal)")?;
            }
            ExprKind::Unary { operator, operand } => {
                let op = self.slice(operator.clone())?;
                self.push(op)?;
                let next_depth = if self.options.expr_spacing == ExprSpacing::GoPrinter && op == "*"
                {
                    1
                } else {
                    expr_depth
                };
                self.write_expr(expressions, *operand, next_depth, depth + 1, indent)?;
            }
            ExprKind::Binary {
                left,
                operator,
                right,
            } => {
                let (spaced, left_depth, right_depth) = match self.options.expr_spacing {
                    ExprSpacing::Always => (true, 1, 1),
                    ExprSpacing::GoPrinter => {
                        let rank = binary_rank(self.source, expressions, id)?;
                        let (a, b, clash) = self.binary_chain(expressions, id, depth)?;
                        let cutoff = if clash > 0 {
                            clash + 1
                        } else if expr_depth == 1 {
                            if a && b { 5 } else { 6 }
                        } else {
                            4
                        };
                        let different = binary_rank(self.source, expressions, *left) != Some(rank);
                        (
                            rank < cutoff,
                            expr_depth + usize::from(different),
                            expr_depth + 1,
                        )
                    }
                };
                self.write_expr(expressions, *left, left_depth, depth + 1, indent)?;
                if spaced {
                    self.push_char(' ')?;
                }
                self.push(self.slice(operator.clone())?)?;
                if spaced {
                    self.push_char(' ')?;
                }
                self.write_expr(expressions, *right, right_depth, depth + 1, indent)?;
            }
            ExprKind::Parenthesized { expression } => {
                self.push_char('(')?;
                let inner_depth = if self.options.expr_spacing == ExprSpacing::GoPrinter {
                    expr_depth.saturating_sub(1).max(1)
                } else {
                    1
                };
                self.write_expr(expressions, *expression, inner_depth, depth + 1, indent)?;
                self.push_char(')')?;
            }
            ExprKind::Selector { operand, field } => {
                self.write_expr(expressions, *operand, expr_depth, depth + 1, indent)?;
                self.push_char('.')?;
                self.push(self.slice(field.clone())?)?;
            }
            ExprKind::Call {
                function,
                arguments,
                variadic,
                ..
            } => {
                self.write_expr(expressions, *function, expr_depth, depth + 1, indent)?;
                self.push_char('(')?;
                for (index, arg) in arguments.iter().enumerate() {
                    if index > 0 {
                        self.push(", ")?;
                    }
                    self.write_expr(expressions, *arg, expr_depth, depth + 1, indent)?;
                }
                if *variadic {
                    self.push("...")?;
                }
                self.push_char(')')?;
            }
            ExprKind::Index { operand, arguments } => {
                self.write_expr(expressions, *operand, 1, depth + 1, indent)?;
                self.push_char('[')?;
                let arg_depth = if self.options.expr_spacing == ExprSpacing::GoPrinter {
                    expr_depth + 1
                } else {
                    1
                };
                for (index, arg) in arguments.iter().enumerate() {
                    if index > 0 {
                        self.push(", ")?;
                    }
                    self.write_expr(expressions, *arg, arg_depth, depth + 1, indent)?;
                }
                self.push_char(']')?;
            }
            ExprKind::Slice {
                operand,
                low,
                high,
                max,
                full,
            } => {
                if self.options.expr_spacing == ExprSpacing::GoPrinter {
                    return None;
                }
                self.write_expr(expressions, *operand, 1, depth + 1, indent)?;
                self.push_char('[')?;
                if let Some(low) = low {
                    self.write_expr(expressions, *low, 1, depth + 1, indent)?;
                }
                self.push_char(':')?;
                if let Some(high) = high {
                    self.write_expr(expressions, *high, 1, depth + 1, indent)?;
                }
                if *full {
                    self.push_char(':')?;
                    if let Some(max) = max {
                        self.write_expr(expressions, *max, 1, depth + 1, indent)?;
                    }
                }
                self.push_char(']')?;
            }
            ExprKind::TypeAssertion {
                operand,
                asserted_type,
            } => {
                self.write_expr(expressions, *operand, expr_depth, depth + 1, indent)?;
                self.push(".(")?;
                self.write_embedded(asserted_type.clone(), false, depth + 1, indent)?;
                self.push_char(')')?;
            }
            ExprKind::TypeSwitchGuard { operand } => {
                self.write_expr(expressions, *operand, expr_depth, depth + 1, indent)?;
                self.push(".(type)")?;
            }
        }
        Some(())
    }

    /// Precedence chain inspection matching `go/printer`'s compact binary operator
    /// spacing (levels 4 & 5 and adjacent-operator token-clash detection).
    fn binary_chain(
        &mut self,
        expressions: &[Expr],
        id: ExprId,
        depth: usize,
    ) -> Option<(bool, bool, u8)> {
        self.step(depth)?;
        let (left, right, operator) = match &expressions.get(id.index())?.kind {
            ExprKind::Binary {
                left,
                right,
                operator,
            } => (*left, *right, operator.clone()),
            _ => return None,
        };
        let rank = binary_rank(self.source, expressions, id)?;
        let mut a = rank == 4;
        let mut b = rank == 5;
        let mut clash = 0u8;
        for (child, include) in [
            (
                left,
                binary_rank(self.source, expressions, left).is_some_and(|r| r >= rank),
            ),
            (
                right,
                binary_rank(self.source, expressions, right).is_some_and(|r| r > rank),
            ),
        ] {
            if include {
                let (ca, cb, cc) = self.binary_chain(expressions, child, depth + 1)?;
                a |= ca;
                b |= cb;
                clash = clash.max(cc);
            }
        }
        if let Some(Expr {
            kind: ExprKind::Unary {
                operator: unary, ..
            },
            ..
        }) = expressions.get(right.index())
        {
            let pair = (self.slice(operator)?, self.slice(unary.clone())?);
            clash = clash.max(match pair {
                ("/", "*") | ("&", "&") | ("&", "^") => 5,
                ("+", "+") | ("-", "-") => 4,
                _ => 0,
            });
        }
        Some((a, b, clash))
    }
}

fn binary_rank(source: &str, expressions: &[Expr], id: ExprId) -> Option<u8> {
    let ExprKind::Binary { operator, .. } = &expressions.get(id.index())?.kind else {
        return None;
    };
    Some(
        Lexer::new(source.get(operator.clone())?)
            .next()?
            .kind
            .precedence(),
    )
}
