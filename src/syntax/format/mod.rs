//! Bounded, AST-driven Go syntax formatting over [`TypeSyntax`],
//! [`ExpressionTree`], and [`Signature`].
//!
//! Supports three Go presentation styles from one implementation:
//! - `go/types.ExprString` ([`FormatOptions::expr_string`])
//! - `go/types.TypeString` ([`FormatOptions::type_string`])
//! - `go/printer` single-line/aligned declarations ([`FormatOptions::go_printer`])
mod expr;
mod types;

use crate::syntax::ast::expression::{Expr, ExprId, ExpressionTree};
use crate::syntax::ast::signature::{Parameter, Signature};
use crate::syntax::ast::types::{SigNodeId, TypeNodeId, TypeSyntax};
use crate::syntax::lexer::Lexer;
use crate::syntax::parser::{parse_constraint, parse_type};
use crate::syntax::token::TokenKind;
use std::ops::Range;

/// How struct field tags are rendered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagFormat {
    /// Omit struct tags (aligned with `go/types.ExprString`).
    Omit,
    /// Preserve raw source tag literal spelling (aligned with `go/printer`).
    Raw,
    /// Decode and re-quote as interpreted Go strings (aligned with `go/types.TypeString`).
    Canonical,
}

/// How binary operator spacing inside expressions is rendered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExprSpacing {
    /// Always surround binary operators with spaces (aligned with `go/types.ExprString`).
    Always,
    /// Precedence-sensitive compact spacing (aligned with `go/printer`).
    GoPrinter,
}

/// How aggregate (`struct` / `interface`) bodies are laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggregateLayout {
    /// Single-line `; `-separated members (`struct{a int; b string}`).
    SingleLine,
    /// `go/printer` layout: `struct{}` when empty, `struct{ x int }` for one
    /// short untagged single-line member, otherwise tab-indented and aligned.
    GoPrinter,
}

/// Options controlling bounded AST-driven Go syntax formatting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatOptions {
    /// Expand grouped struct fields (`a, b int` -> `a int; b int`).
    pub expand_grouped_fields: bool,
    /// Expand grouped parameter/result/type-parameter names (`a, b int` -> `a int, b int`).
    pub expand_grouped_params: bool,
    /// How struct field tags are rendered.
    pub tags: TagFormat,
    /// Normalize simple integer-literal array lengths to decimal (`[0x10]byte` -> `[16]byte`).
    pub canonical_array_lengths: bool,
    /// Aggregate (`struct` / `interface`) layout mode.
    pub aggregate_layout: AggregateLayout,
    /// Binary operator spacing inside expressions (e.g., array lengths).
    pub expr_spacing: ExprSpacing,
    /// Preserve parentheses around a single unnamed result when present in source.
    pub preserve_single_result_parens: bool,
    /// Maximum output byte length.
    pub byte_limit: usize,
    /// Maximum recursion depth.
    pub depth_limit: usize,
    /// Maximum AST node visit budget.
    pub step_limit: usize,
}

impl FormatOptions {
    /// Preset aligned with `go/types/exprstring.go`.
    pub const fn expr_string() -> Self {
        Self {
            expand_grouped_fields: false,
            expand_grouped_params: false,
            tags: TagFormat::Omit,
            canonical_array_lengths: false,
            aggregate_layout: AggregateLayout::SingleLine,
            expr_spacing: ExprSpacing::Always,
            preserve_single_result_parens: false,
            byte_limit: 256 * 1024,
            depth_limit: 32,
            step_limit: 8192,
        }
    }

    /// Preset aligned with `go/types.TypeString`.
    pub const fn type_string() -> Self {
        Self {
            expand_grouped_fields: true,
            expand_grouped_params: true,
            tags: TagFormat::Canonical,
            canonical_array_lengths: true,
            aggregate_layout: AggregateLayout::SingleLine,
            expr_spacing: ExprSpacing::Always,
            preserve_single_result_parens: false,
            byte_limit: 64 * 1024,
            depth_limit: 64,
            step_limit: 8192,
        }
    }

    /// Preset aligned with `go/printer` declaration formatting.
    pub const fn go_printer() -> Self {
        Self {
            expand_grouped_fields: false,
            expand_grouped_params: false,
            tags: TagFormat::Raw,
            canonical_array_lengths: false,
            aggregate_layout: AggregateLayout::GoPrinter,
            expr_spacing: ExprSpacing::GoPrinter,
            preserve_single_result_parens: true,
            byte_limit: 64 * 1024,
            depth_limit: 64,
            step_limit: 8192,
        }
    }

    pub const fn with_byte_limit(mut self, byte_limit: usize) -> Self {
        self.byte_limit = byte_limit;
        self
    }

    pub const fn with_depth_limit(mut self, depth_limit: usize) -> Self {
        self.depth_limit = depth_limit;
        self
    }

    pub const fn with_step_limit(mut self, step_limit: usize) -> Self {
        self.step_limit = step_limit;
        self
    }
}

/// Format the root of a parsed [`TypeSyntax`] using its compact indexed AST.
/// Returns `None` if the tree overflowed, contains missing recovery nodes, or
/// exceeds any formatting budget.
pub fn format_type_syntax(
    source: &str,
    syntax: &TypeSyntax,
    options: FormatOptions,
) -> Option<String> {
    if syntax.tree_overflowed() {
        return None;
    }
    let root = syntax.root()?;
    format_type_node(source, syntax, root, options)
}

/// Format a specific [`TypeNodeId`] inside a parsed [`TypeSyntax`].
pub fn format_type_node(
    source: &str,
    syntax: &TypeSyntax,
    node: TypeNodeId,
    options: FormatOptions,
) -> Option<String> {
    if syntax.tree_overflowed() {
        return None;
    }
    let mut writer = Writer::new(source, options);
    writer.write_type_node(syntax, node, 0, 0)?;
    Some(writer.out)
}

/// Format a [`SigNodeId`] `(params...) results...` inside a parsed [`TypeSyntax`].
pub fn format_sig_node(
    source: &str,
    syntax: &TypeSyntax,
    sig: SigNodeId,
    options: FormatOptions,
) -> Option<String> {
    if syntax.tree_overflowed() {
        return None;
    }
    let mut writer = Writer::new(source, options);
    writer.write_sig_node(syntax, sig, 0, 0)?;
    Some(writer.out)
}

/// Format a parsed [`ExpressionTree`] (aligned with `go/types/exprstring.go`
/// under [`FormatOptions::expr_string`]).
pub fn format_expression_tree(
    source: &str,
    tree: &ExpressionTree,
    options: FormatOptions,
) -> Option<String> {
    format_expr_node(source, tree.nodes(), tree.root(), options)
}

/// Format one expression rooted at `root` within an expression arena slice.
pub fn format_expr_node(
    source: &str,
    expressions: &[Expr],
    root: ExprId,
    options: FormatOptions,
) -> Option<String> {
    let mut writer = Writer::new(source, options);
    writer.write_expr(expressions, root, 1, 0, 0)?;
    Some(writer.out)
}

/// Format a [`Signature`] parameter list's inner contents (without outer parens).
pub fn format_signature_params(
    source: &str,
    params: &[Parameter],
    options: FormatOptions,
) -> Option<String> {
    let mut writer = Writer::new(source, options);
    writer.write_signature_param_list(params, 0)?;
    Some(writer.out)
}

/// Format the results suffix of a [`Signature`] (`""`, `" T"`, or `" (a T, b U)"`).
pub fn format_signature_results(
    source: &str,
    results: &[Parameter],
    options: FormatOptions,
) -> Option<String> {
    let mut writer = Writer::new(source, options);
    writer.write_signature_results(results, 0)?;
    Some(writer.out)
}

/// Format a type parameter list (`""` if empty, otherwise `"[T any, U ~int]"`).
pub fn format_type_params(
    source: &str,
    type_params: &[Parameter],
    options: FormatOptions,
) -> Option<String> {
    if type_params.is_empty() {
        return Some(String::new());
    }
    let mut writer = Writer::new(source, options);
    writer.push_char('[')?;
    writer.write_signature_param_list(type_params, 0)?;
    writer.push_char(']')?;
    Some(writer.out)
}

/// Format a full [`Signature`] as `(params...) results...`.
pub fn format_signature(
    source: &str,
    signature: &Signature,
    options: FormatOptions,
) -> Option<String> {
    let mut writer = Writer::new(source, options);
    writer.push_char('(')?;
    writer.write_signature_param_list(&signature.parameters, 0)?;
    writer.push_char(')')?;
    writer.write_signature_results(&signature.results, 0)?;
    Some(writer.out)
}

/// Remove Go comments outside string and rune literals, preserving newlines
/// from multiline comments so semicolon insertion and line boundaries survive.
pub fn strip_comments(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut start = 0;
    for token in Lexer::with_comments(text).filter(|token| token.kind == TokenKind::Comment) {
        output.push_str(&text[start..token.span.start]);
        output.push(if text[token.span.clone()].contains('\n') {
            '\n'
        } else {
            ' '
        });
        start = token.span.end;
    }
    output.push_str(&text[start..]);
    output
}

pub(super) struct Writer<'a> {
    pub(super) source: &'a str,
    pub(super) options: FormatOptions,
    pub(super) out: String,
    pub(super) steps: usize,
}

impl<'a> Writer<'a> {
    fn new(source: &'a str, options: FormatOptions) -> Self {
        Self {
            source,
            options,
            out: String::new(),
            steps: options.step_limit,
        }
    }

    pub(super) fn sub(&self, source: &'a str, remaining_bytes: usize) -> Self {
        let mut options = self.options;
        options.byte_limit = remaining_bytes;
        Self {
            source,
            options,
            out: String::new(),
            steps: self.steps,
        }
    }

    pub(super) fn remaining_bytes(&self) -> usize {
        self.options.byte_limit.saturating_sub(self.out.len())
    }

    pub(super) fn step(&mut self, depth: usize) -> Option<()> {
        if depth >= self.options.depth_limit {
            return None;
        }
        self.steps = self.steps.checked_sub(1)?;
        Some(())
    }

    pub(super) fn push(&mut self, text: &str) -> Option<()> {
        if self.out.len().checked_add(text.len())? > self.options.byte_limit {
            return None;
        }
        self.out.push_str(text);
        Some(())
    }

    pub(super) fn push_char(&mut self, ch: char) -> Option<()> {
        if self.out.len().checked_add(ch.len_utf8())? > self.options.byte_limit {
            return None;
        }
        self.out.push(ch);
        Some(())
    }

    pub(super) fn slice(&self, span: Range<usize>) -> Option<&'a str> {
        self.source.get(span)
    }

    pub(super) fn slice32(&self, span: Range<u32>) -> Option<&'a str> {
        self.source.get(span.start as usize..span.end as usize)
    }

    fn write_signature_param_list(&mut self, params: &[Parameter], depth: usize) -> Option<()> {
        let mut index = 0;
        while index < params.len() {
            let first = &params[index];
            let end = if self.options.expand_grouped_params || first.name.is_none() {
                index + 1
            } else {
                grouped_signature_param_end(params, index)
            };
            if index > 0 {
                self.push(", ")?;
            }
            if first.name.is_some() {
                for (slot, entry) in params[index..end].iter().enumerate() {
                    if slot > 0 {
                        self.push(", ")?;
                    }
                    self.push(self.slice(entry.name.clone()?)?)?;
                }
                self.push_char(' ')?;
            }
            if first.variadic {
                self.push("...")?;
            }
            self.write_embedded(first.annotation.clone(), true, depth + 1, 0)?;
            index = end;
        }
        Some(())
    }

    fn write_signature_results(&mut self, results: &[Parameter], depth: usize) -> Option<()> {
        match results {
            [] => {}
            [single] if single.name.is_none() => {
                self.push_char(' ')?;
                self.write_embedded(single.annotation.clone(), true, depth + 1, 0)?;
            }
            results => {
                self.push(" (")?;
                self.write_signature_param_list(results, depth)?;
                self.push_char(')')?;
            }
        }
        Some(())
    }

    pub(super) fn write_embedded(
        &mut self,
        span: Range<usize>,
        constraint: bool,
        depth: usize,
        indent: usize,
    ) -> Option<()> {
        let text = self.slice(span)?;
        let parsed = if constraint {
            parse_constraint(text)
        } else {
            parse_type(text)
        };
        if !parsed.diagnostics().is_empty() || parsed.tree_overflowed() {
            return None;
        }
        let root = parsed.root()?;
        let mut nested = self.sub(text, self.remaining_bytes());
        nested.write_type_node(&parsed, root, depth, indent)?;
        self.steps = nested.steps;
        self.push(&nested.out)
    }
}

fn grouped_signature_param_end(params: &[Parameter], start: usize) -> usize {
    let first = &params[start];
    let mut end = start + 1;
    while end < params.len()
        && params[end].name.is_some()
        && params[end].annotation == first.annotation
        && params[end].variadic == first.variadic
    {
        end += 1;
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::parser::{
        parse_constraint, parse_expression, parse_method_signature, parse_signature, parse_type,
        parse_type_parameters,
    };

    fn fmt_type(src: &str, opts: FormatOptions) -> Option<String> {
        let parsed = parse_constraint(src);
        assert!(parsed.diagnostics().is_empty(), "diagnostics for {src:?}");
        format_type_syntax(src, &parsed, opts)
    }

    #[test]
    fn type_and_expression_presets() {
        let src = "struct {\n\ta, b int `json:\"ab\"`\n\tlongName string\n}";
        let tagged = "struct {\n\ta int `json:\"a\"`\n\tlongName string `json:\"long\"`\n}";
        for (input, opts, expected) in [
            (
                src,
                FormatOptions::expr_string(),
                "struct{a, b int; longName string}",
            ),
            (
                src,
                FormatOptions::type_string(),
                "struct{a int \"json:\\\"ab\\\"\"; b int \"json:\\\"ab\\\"\"; longName string}",
            ),
            (
                src,
                FormatOptions::go_printer(),
                "struct {\n\ta, b     int `json:\"ab\"`\n\tlongName string\n}",
            ),
            (
                tagged,
                FormatOptions::go_printer(),
                "struct {\n\ta        int    `json:\"a\"`\n\tlongName string `json:\"long\"`\n}",
            ),
            (
                "struct{ x int }",
                FormatOptions::go_printer(),
                "struct{ x int }",
            ),
            ("[0x10]byte", FormatOptions::type_string(), "[16]byte"),
            (
                "[a + b * c]int",
                FormatOptions::go_printer(),
                "[a + b*c]int",
            ),
            ("[a / *b]int", FormatOptions::go_printer(), "[a / *b]int"),
        ] {
            assert_eq!(fmt_type(input, opts).as_deref(), Some(expected));
        }
        for (input, expected) in [
            ("a+b*c", "a + b * c"),
            ("f(a,b...)", "f(a, b...)"),
            ("s[1:2:3]", "s[1:2:3]"),
            ("T{a: 1}", "T{…}"),
            (
                "func(a, b int) error { return nil }",
                "(func(a, b int) error literal)",
            ),
            ("x.(pkg.T[int, string])", "x.(pkg.T[int, string])"),
            ("x.(type)", "x.(type)"),
        ] {
            let tree = parse_expression(input);
            assert!(tree.diagnostics().is_empty());
            assert_eq!(
                format_expression_tree(input, &tree, FormatOptions::expr_string()).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn signatures_budgets_and_comments() {
        let h = "func F[K, V comparable, T ~int | ~string](a, b K, rest ...V) (x, y T)";
        let sig = parse_signature(h);
        assert_eq!(
            format_type_params(h, &sig.type_parameters, FormatOptions::expr_string()).as_deref(),
            Some("[K, V comparable, T ~int | ~string]")
        );
        assert_eq!(
            format_signature(h, &sig, FormatOptions::type_string()).as_deref(),
            Some("(a K, b K, rest ...V) (x T, y T)")
        );
        let tp = "[A, B ~[]byte]";
        let m = "(a, b int) error";
        assert_eq!(
            format_type_params(
                tp,
                &parse_type_parameters(tp).type_parameters,
                FormatOptions::go_printer()
            )
            .as_deref(),
            Some("[A, B ~[]byte]")
        );
        assert_eq!(
            format_signature(m, &parse_method_signature(m), FormatOptions::type_string())
                .as_deref(),
            Some("(a int, b int) error")
        );
        let src = "map[string]struct{ a int; b []byte }";
        let parsed = parse_type(src);
        for opts in [
            FormatOptions::type_string().with_byte_limit(10),
            FormatOptions::type_string().with_depth_limit(2),
            FormatOptions::type_string().with_step_limit(2),
        ] {
            assert!(format_type_syntax(src, &parsed, opts).is_none());
        }
        assert!(
            format_type_syntax(
                "map[string]",
                &parse_type("map[string]"),
                FormatOptions::type_string()
            )
            .is_none()
        );
        assert_eq!(
            strip_comments("struct { /* a\nb */ x int // c\n\ty string `// lit` }"),
            "struct { \n x int  \n\ty string `// lit` }"
        );
    }
}
