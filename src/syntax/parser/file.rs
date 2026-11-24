//! Full-file acceptance with declaration-local arenas and on-demand body traversal.
use crate::syntax::ast::expression::{Diagnostic, Expr, ExprKind};
use crate::syntax::ast::statement::BlockTree;
use crate::syntax::parser::expression::{MAX_DIAGNOSTICS, Parser};
use crate::syntax::parser::imports::{self, ImportSpec};
use crate::syntax::parser::signature::HeaderKind;
use crate::syntax::parser::statement;
use crate::syntax::token::TokenKind;
use std::ops::Range;

const MAX_PENDING_BODIES: usize = 4096;

impl BlockTree {
    /// Validate file syntax in one streaming pass, parsing each clean top-level
    /// function body at most once (with inlined closures) and yielding it via
    /// `on_event`.
    ///
    /// Calls `on_event(offset, None)` before each top-level declaration and
    /// immediately before parsing a function body so callers can check
    /// cancellation and flush earlier regions while zero `BlockTree`s are live.
    /// Calls `on_event(body.start, Some((body, tree)))` for each clean function
    /// body within `max_yield_body_bytes`. Aborts on the first malformed
    /// declaration with the earliest position-sorted syntax error.
    pub(crate) fn validate_file_streaming<E>(
        source: &str,
        max_yield_body_bytes: usize,
        mut visit_import: impl FnMut(
            Option<Range<usize>>,
            Range<usize>,
            usize,
            Option<usize>,
            Option<usize>,
        ),
        mut on_event: impl FnMut(usize, Option<(Range<usize>, BlockTree)>) -> Result<(), E>,
    ) -> Result<Result<(), Diagnostic>, E> {
        let mut parser = Parser::new(source);
        // Validation consumes syntax and diagnostics without projecting type shapes.
        parser.record_type_nodes = false;
        parser.expect_kind(TokenKind::Package, "expected package clause");
        parser.expect_kind(TokenKind::Ident, "expected package name");
        separator(&mut parser, None);
        if !parser.diagnostics.is_empty() {
            return Ok(Err(earliest_diagnostic(parser.diagnostics)));
        }
        let mut diagnostics = Vec::new();
        let mut declarations = false;
        while let Some(token) = parser.tokens.peek().cloned() {
            on_event(token.span.start, None)?;
            let mut func_body = None;
            match token.kind {
                TokenKind::Import => {
                    if declarations {
                        parser.error(token.span.clone(), "imports must precede declarations");
                    }
                    import_declaration(
                        &mut parser,
                        &mut |spec, decl_start, group_start, prev_end| {
                            visit_import(spec.alias, spec.path, decl_start, group_start, prev_end);
                        },
                    );
                }
                TokenKind::Var | TokenKind::Const | TokenKind::Type => {
                    declarations = true;
                    parser = statement::declaration_parser(parser);
                }
                TokenKind::Func => {
                    declarations = true;
                    func_body = function_body(&mut parser);
                }
                _ => {
                    parser.tokens.next();
                    parser.error(token.span.clone(), "expected top-level declaration");
                }
            }
            append_diagnostics(&mut diagnostics, parser.diagnostics.drain(..), 0);
            let mut extra_bodies = Vec::new();
            let reserved = usize::from(func_body.is_some());
            if let Some(span) =
                enqueue_literal_bodies_with_offset(&mut extra_bodies, &parser.nodes, 0, 0, reserved)
            {
                body_limit(&mut diagnostics, span);
                return Ok(Err(earliest_diagnostic(diagnostics)));
            }
            // Release the declaration arena before visiting bodies.
            parser.nodes = Vec::new();
            parser.type_references = Vec::new();
            parser.signature_names = Vec::new();
            parser.fields = Vec::new();
            parser.interface_members = Vec::new();

            validate_bodies(source, extra_bodies, &mut diagnostics);

            if let Some(body_span) = func_body {
                if diagnostics.is_empty() && body_span.len() <= max_yield_body_bytes {
                    on_event(body_span.start, None)?;
                    let tree = BlockTree::parse_with_closures(&source[body_span.clone()]);
                    let closures_clean = tree.closures().len() < MAX_PENDING_BODIES
                        && tree.closures().iter().all(|closure| {
                            closure.body().is_some()
                                && !closure.has_body_diagnostics()
                                && (closure.depth() as usize) + 1 < 128
                        });
                    if closures_clean {
                        if tree.diagnostics().is_empty() {
                            on_event(body_span.start, Some((body_span, tree)))?;
                        } else {
                            append_diagnostics(
                                &mut diagnostics,
                                tree.into_diagnostics(),
                                body_span.start,
                            );
                        }
                    } else {
                        // Drop before fallback validation so at most one BlockTree exists at a time.
                        drop(tree);
                        validate_bodies(source, vec![(body_span, 0)], &mut diagnostics);
                    }
                } else if diagnostics.is_empty()
                    || diagnostics.iter().all(|d| d.span.start > body_span.start)
                {
                    validate_bodies(source, vec![(body_span, 0)], &mut diagnostics);
                }
            }

            if parser
                .tokens
                .peek()
                .is_some_and(|next| next.span.start <= token.span.start)
            {
                parser.tokens.next();
                parser.error(token.span, "file parser made no progress");
            }
            separator(&mut parser, None);
            append_diagnostics(&mut diagnostics, parser.diagnostics.drain(..), 0);

            if !diagnostics.is_empty() {
                return Ok(Err(earliest_diagnostic(diagnostics)));
            }
        }
        append_diagnostics(&mut diagnostics, parser.diagnostics, 0);
        if !diagnostics.is_empty() {
            return Ok(Err(earliest_diagnostic(diagnostics)));
        }
        Ok(Ok(()))
    }
}

/// Validate file syntax without returning or retaining a whole-file syntax tree.
/// Bodies are checked one at a time, including nested function literals. The
/// lightweight `stub` indexing path remains separate and does not call this API.
/// Output is limited to 4,096 diagnostics; body worklists allow 4,096 pending
/// bodies and 128 nested literal scopes, reporting excess as a syntax error.
pub fn validate_file(source: &str) -> Vec<Diagnostic> {
    validate_file_with_imports(source, |_, _, _, _| {})
}

/// Visit import specs as part of file validation. Spans belong to `source`;
/// the visitor controls how many specs it retains for its request.
pub(crate) fn validate_file_with_imports(
    source: &str,
    mut visit_import: impl FnMut(ImportSpec, usize, Option<usize>, Option<usize>),
) -> Vec<Diagnostic> {
    let mut parser = Parser::new(source);
    // Validation consumes syntax and diagnostics without projecting type shapes.
    parser.record_type_nodes = false;
    parser.expect_kind(TokenKind::Package, "expected package clause");
    parser.expect_kind(TokenKind::Ident, "expected package name");
    separator(&mut parser, None);
    let mut diagnostics = Vec::new();
    let mut declarations = false;
    while let Some(token) = parser.tokens.peek().cloned() {
        let mut bodies = Vec::new();
        match token.kind {
            TokenKind::Import => {
                if declarations {
                    parser.error(token.span.clone(), "imports must precede declarations");
                }
                import_declaration(&mut parser, &mut visit_import);
            }
            TokenKind::Var | TokenKind::Const | TokenKind::Type => {
                declarations = true;
                parser = statement::declaration_parser(parser);
            }
            TokenKind::Func => {
                declarations = true;
                function(&mut parser, &mut bodies);
            }
            _ => {
                parser.tokens.next();
                parser.error(token.span.clone(), "expected top-level declaration");
            }
        }
        append_diagnostics(&mut diagnostics, parser.diagnostics.drain(..), 0);
        if let Some(span) = enqueue_literal_bodies(&mut bodies, &parser.nodes, 0, 0) {
            body_limit(&mut diagnostics, span);
            return diagnostics;
        }
        // Release the declaration arena before visiting its literal bodies.
        parser.nodes = Vec::new();
        parser.type_references = Vec::new();
        parser.signature_names = Vec::new();
        parser.fields = Vec::new();
        parser.interface_members = Vec::new();
        validate_bodies(source, bodies, &mut diagnostics);
        if diagnostics.len() == MAX_DIAGNOSTICS {
            return diagnostics;
        }
        if parser
            .tokens
            .peek()
            .is_some_and(|next| next.span.start <= token.span.start)
        {
            parser.tokens.next();
            parser.error(token.span, "file parser made no progress");
        }
        separator(&mut parser, None);
    }
    append_diagnostics(&mut diagnostics, parser.diagnostics, 0);
    diagnostics
}

fn separator(parser: &mut Parser<'_>, closing: Option<TokenKind>) {
    if parser
        .tokens
        .peek()
        .is_some_and(|token| token.kind == TokenKind::Semicolon)
    {
        parser.tokens.next();
    } else if parser
        .tokens
        .peek()
        .is_some_and(|token| Some(token.kind) != closing)
    {
        parser.error_here("expected declaration separator", Some("expected ';'"));
    }
}

fn import_declaration(
    parser: &mut Parser<'_>,
    visit: &mut impl FnMut(ImportSpec, usize, Option<usize>, Option<usize>),
) {
    let start = parser.tokens.next().expect("import keyword").span.start;
    let group_start = if parser
        .tokens
        .peek()
        .is_some_and(|token| token.kind == TokenKind::LParen)
    {
        parser.tokens.next().map(|token| token.span.end)
    } else {
        None
    };
    let mut previous_end = None;
    loop {
        if group_start.is_some()
            && parser
                .tokens
                .peek()
                .is_none_or(|token| token.kind == TokenKind::RParen)
        {
            break;
        }
        let before = parser
            .tokens
            .peek()
            .map_or(parser.source.len(), |token| token.span.start);
        if let Some(spec) = imports::import_spec(&mut parser.tokens) {
            let end = spec.path.end;
            visit(spec, start, group_start, previous_end);
            previous_end = Some(end);
        } else if parser.tokens.peek().is_some_and(|token| {
            matches!(
                token.kind,
                TokenKind::Int | TokenKind::Float | TokenKind::Imag | TokenKind::Char
            )
        }) {
            parser.error_here("import path must be a string", None);
            parser.tokens.next();
        } else {
            parser.error_here("missing import path", None);
        }
        if group_start.is_none() {
            break;
        }
        separator(parser, Some(TokenKind::RParen));
        if parser
            .tokens
            .peek()
            .is_some_and(|token| token.span.start == before)
        {
            parser.tokens.next();
        }
    }
    if group_start.is_some() {
        parser.expect_kind(TokenKind::RParen, "expected ')' after imports");
    }
}

fn function(parser: &mut Parser<'_>, bodies: &mut Vec<(Range<usize>, usize)>) {
    if let Some(body) = function_body(parser) {
        bodies.push((body, 0));
    }
}

fn function_body(parser: &mut Parser<'_>) -> Option<Range<usize>> {
    parser.signature_header(HeaderKind::Named);
    if parser
        .tokens
        .peek()
        .is_some_and(|t| t.kind == TokenKind::Semicolon)
        && parser
            .tokens
            .clone()
            .nth(1)
            .is_some_and(|t| t.kind == TokenKind::LBrace)
    {
        parser.tokens.next();
        parser.error_here("unexpected semicolon or newline before {", None);
    }
    if let Some(token) = parser
        .tokens
        .peek()
        .filter(|token| token.kind == TokenKind::LBrace)
        .cloned()
    {
        let end = parser.type_group(TokenKind::LBrace, TokenKind::RBrace);
        return Some(token.span.start..end);
    }
    None
}

fn validate_bodies(
    source: &str,
    mut bodies: Vec<(Range<usize>, usize)>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    while let Some((span, depth)) = bodies.pop() {
        if diagnostics.len() == MAX_DIAGNOSTICS {
            return;
        }
        if depth >= 128 {
            body_limit(diagnostics, span);
            return;
        }
        let parsed = statement::parse_block(&source[span.clone()]);
        append_diagnostics(diagnostics, parsed.diagnostics, span.start);
        if let Some(span) =
            enqueue_literal_bodies(&mut bodies, &parsed.expressions, span.start, depth + 1)
        {
            body_limit(diagnostics, span);
            return;
        }
    }
}

fn enqueue_literal_bodies(
    bodies: &mut Vec<(Range<usize>, usize)>,
    expressions: &[Expr],
    base: usize,
    depth: usize,
) -> Option<Range<usize>> {
    enqueue_literal_bodies_with_offset(bodies, expressions, base, depth, 0)
}

fn enqueue_literal_bodies_with_offset(
    bodies: &mut Vec<(Range<usize>, usize)>,
    expressions: &[Expr],
    base: usize,
    depth: usize,
    reserved: usize,
) -> Option<Range<usize>> {
    for expression in expressions {
        if let ExprKind::FunctionLiteral { body, .. } = &expression.kind {
            let span = base + body.start..base + body.end;
            if bodies.len() + reserved == MAX_PENDING_BODIES {
                return Some(span);
            }
            bodies.push((span, depth));
        }
    }
    None
}

fn earliest_diagnostic(diagnostics: Vec<Diagnostic>) -> Diagnostic {
    diagnostics
        .into_iter()
        .min_by_key(|error| error.span.start)
        .expect("diagnostics must be non-empty")
}

fn body_limit(diagnostics: &mut Vec<Diagnostic>, span: Range<usize>) {
    if diagnostics.len() < MAX_DIAGNOSTICS {
        diagnostics.push(Diagnostic {
            span,
            message: "file body validation limit exceeded",
            expected: None,
        });
    }
}

fn append_diagnostics(
    target: &mut Vec<Diagnostic>,
    diagnostics: impl IntoIterator<Item = Diagnostic>,
    base: usize,
) {
    for mut diagnostic in diagnostics.into_iter().take(MAX_DIAGNOSTICS - target.len()) {
        diagnostic.rebase(base);
        target.push(diagnostic);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_earliest_error_matches(source: &str) {
        let expected = validate_file(source)
            .into_iter()
            .min_by_key(|error| error.span.start);
        let actual = BlockTree::validate_file_streaming::<()>(
            source,
            128 * 1024,
            |_, _, _, _, _| {},
            |_, _| Ok(()),
        )
        .unwrap()
        .err();
        assert_eq!(
            actual.as_ref().map(|d| (&d.span, d.message)),
            expected.as_ref().map(|d| (&d.span, d.message)),
            "mismatch for source:\n{source}"
        );
    }

    #[test]
    fn streaming_validation_yields_bodies_once_and_matches_earliest_errors() {
        let valid = "package p\nimport \"fmt\"\nconst c = 1\nfunc a() { _ = fmt.Sprint(func() int { return 1 }()) }\nfunc b()\nfunc d() { _ = 2 }\n";
        let mut yielded = Vec::new();
        let mut imports = 0usize;
        let res = BlockTree::validate_file_streaming::<()>(
            valid,
            128 * 1024,
            |_, _, _, _, _| imports += 1,
            |_, body| {
                if let Some((span, tree)) = body {
                    assert!(tree.closures_inlined());
                    yielded.push(span);
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(res.is_ok());
        assert_eq!(imports, 1);
        assert_eq!(yielded.len(), 2);
        assert!(yielded[0].end < yielded[1].start);

        // Oversized valid body is still validated without yielding a BlockTree.
        let mut yielded_small = 0usize;
        let res = BlockTree::validate_file_streaming::<()>(
            valid,
            4,
            |_, _, _, _, _| {},
            |_, body| {
                if body.is_some() {
                    yielded_small += 1;
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(res.is_ok());
        assert_eq!(yielded_small, 0);

        // Earliest syntax error parity across tricky cases.
        let cases = [
            // Malformed package clause
            "func a() {}\n",
            // Valid function followed by syntax error in later function
            "package p\nfunc a() { _ = 1 }\nfunc b() { x := }\n",
            // Closure error BEFORE outer body error
            "package p\nfunc a() { _ = func() { x := }; y := }\n",
            // Outer body error BEFORE closure error
            "package p\nfunc a() { x := ; _ = func() { y := } }\n",
            // Unclosed brace at EOF with earlier body error
            "package p\nfunc a() {\n\tx := 1 +\n",
            // Top-level declaration error after valid functions
            "package p\nfunc a() { _ = 1 }\nvar x = \n",
            // Misplaced import after declaration
            "package p\nfunc a() {}\nimport \"fmt\"\n",
            // Oversized body containing syntax error
            "package p\nfunc a() { x := 1 + }\n",
        ];
        for source in cases {
            assert_earliest_error_matches(source);
        }

        // Deeply nested closures exceeding depth 128 match body_limit error.
        let nested = format!(
            "package p\nfunc a() {{ {}1{} }}\n",
            "_ = func() { ".repeat(130),
            " }".repeat(130)
        );
        assert_earliest_error_matches(&nested);

        // Cancellation stops streaming early.
        let mut events = 0usize;
        let cancelled = BlockTree::validate_file_streaming(
            valid,
            128 * 1024,
            |_, _, _, _, _| {},
            |_, _| {
                events += 1;
                Err("cancelled")
            },
        );
        assert_eq!(cancelled.unwrap_err(), "cancelled");
        assert_eq!(events, 1);
    }
}
