use crate::syntax::ast::expression::{Expr, ExprId, ExprKind};
use crate::syntax::ast::signature::Signature;
use crate::syntax::ast::statement::{
    BlockTree, ClosureNode, LocalTypeParameters, Statement, StmtId, StmtKind,
};
use crate::syntax::parser::expression::Parser;
use crate::syntax::token::{Token, TokenKind};
use std::num::NonZeroU32;
use std::ops::Range;

const MAX_CLOSURE_DEPTH: usize = 128;
const MAX_CLOSURES: usize = 4096;
const MAX_CLOSURE_SIGNATURE_BYTES: usize = 16 * 1024;
const MAX_CLOSURE_BODY_BYTES: usize = 128 * 1024;
const MAX_INLINED_STATEMENTS: usize = 65_536;
const MAX_INLINED_EXPRESSIONS: usize = 131_072;

/// Parses a body beginning with `{`. This initial statement grammar supports
/// nested blocks, simple statements, returns and single local declarations.
/// Unsupported syntax is diagnosed and recovered at a statement boundary.
pub fn parse_block(source: &str) -> BlockTree {
    let mut body = BodyParser::new(Parser::new(source));
    let root = body.block(0);
    body.finish(root, "unexpected token after block")
}

impl BlockTree {
    /// Parses a body beginning with `{` and inlines nested function literals into
    /// the same `BlockTree` arena within bounded depth, byte, and node budgets.
    pub(crate) fn parse_with_closures(source: &str) -> Self {
        let mut body = BodyParser::new(Parser::new(source));
        let root = body.block(0);
        body.finish_with_closures(root, "unexpected token after block")
    }
}

/// Reuse declaration grammar without keeping its statement arena between specs.
pub(in crate::syntax::parser) fn declaration_parser(parser: Parser<'_>) -> Parser<'_> {
    let mut body = BodyParser::new(parser);
    body.declaration();
    body.parser
}

pub(super) struct BodyParser<'a> {
    pub(super) range_header: bool,
    pub(super) parser: Parser<'a>,
    pub(super) statements: Vec<Statement>,
    pub(super) type_parameters: Vec<LocalTypeParameters>,
    delimiters: Vec<(StmtId, usize)>,
}

impl<'a> BodyParser<'a> {
    pub(super) fn new(parser: Parser<'a>) -> Self {
        Self {
            parser,
            statements: Vec::new(),
            type_parameters: Vec::new(),
            range_header: false,
            delimiters: Vec::new(),
        }
    }

    pub(super) fn finish(mut self, root: StmtId, unexpected: &'static str) -> BlockTree {
        while self.eat(TokenKind::Semicolon) {}
        if let Some(token) = self.parser.tokens.next() {
            self.parser.error(token.span, unexpected);
        }
        BlockTree {
            root,
            statements: self.statements,
            expressions: self.parser.nodes,
            diagnostics: self.parser.diagnostics,
            type_references: self.parser.type_references,
            type_parameters: self.type_parameters,
            delimiters: self.delimiters,
            closures: Vec::new(),
            closures_inlined: false,
        }
    }

    pub(super) fn finish_with_closures(
        mut self,
        root: StmtId,
        unexpected: &'static str,
    ) -> BlockTree {
        while self.eat(TokenKind::Semicolon) {}
        if let Some(token) = self.parser.tokens.next() {
            self.parser.error(token.span, unexpected);
        }
        let closures = self.inline_closures();
        BlockTree {
            root,
            statements: self.statements,
            expressions: self.parser.nodes,
            diagnostics: self.parser.diagnostics,
            type_references: self.parser.type_references,
            type_parameters: self.type_parameters,
            delimiters: self.delimiters,
            closures,
            closures_inlined: true,
        }
    }

    fn inline_closures(&mut self) -> Vec<ClosureNode> {
        let mut pending: Vec<(Range<usize>, Range<usize>, u16)> = Vec::new();
        for expr in &self.parser.nodes {
            if let ExprKind::FunctionLiteral { signature, body } = &expr.kind {
                if pending.len() >= MAX_CLOSURES {
                    break;
                }
                pending.push((signature.clone(), body.clone(), 0));
            }
        }
        if pending.is_empty() {
            return Vec::new();
        }
        let mut closures = Vec::with_capacity(pending.len());
        let mut cursor = 0usize;
        while cursor < pending.len() {
            let (sig_span, body_span, depth) = pending[cursor].clone();
            cursor += 1;
            if closures.len() >= MAX_CLOSURES {
                break;
            }
            if sig_span.len() > MAX_CLOSURE_SIGNATURE_BYTES
                || body_span.len() > MAX_CLOSURE_BODY_BYTES
                || depth as usize >= MAX_CLOSURE_DEPTH
            {
                closures.push(ClosureNode {
                    depth,
                    signature_span: sig_span,
                    body_span,
                    signature: Signature::default(),
                    body: None,
                    has_body_diagnostics: false,
                });
                continue;
            }
            let Some(sig_text) = self.parser.source.get(sig_span.clone()) else {
                continue;
            };
            let Some(body_text) = self.parser.source.get(body_span.clone()) else {
                continue;
            };
            let signature = crate::syntax::parser::parse_literal_signature(sig_text);
            let mut child = BodyParser::new(Parser::new(body_text));
            let child_root = child.block(0);
            while child.eat(TokenKind::Semicolon) {}
            if let Some(token) = child.parser.tokens.next() {
                child
                    .parser
                    .error(token.span, "unexpected token after block");
            }
            let has_body_diagnostics = !child.parser.diagnostics.is_empty();
            if self.statements.len() + child.statements.len() > MAX_INLINED_STATEMENTS
                || self.parser.nodes.len() + child.parser.nodes.len() > MAX_INLINED_EXPRESSIONS
            {
                closures.push(ClosureNode {
                    depth,
                    signature_span: sig_span,
                    body_span,
                    signature: Signature::default(),
                    body: None,
                    has_body_diagnostics: false,
                });
                continue;
            }
            let stmt_base = self.statements.len();
            let expr_base = self.parser.nodes.len();
            let byte_base = body_span.start;

            self.statements.reserve(child.statements.len());
            for mut stmt in child.statements {
                rebase_statement(&mut stmt, stmt_base, expr_base, byte_base);
                self.statements.push(stmt);
            }
            self.parser.nodes.reserve(child.parser.nodes.len());
            for mut expr in child.parser.nodes {
                rebase_expr(&mut expr, expr_base, byte_base);
                self.parser.nodes.push(expr);
            }
            self.parser
                .type_references
                .reserve(child.parser.type_references.len());
            for mut reference in child.parser.type_references {
                if let Some(qualifier) = &mut reference.qualifier {
                    shift_range(qualifier, byte_base);
                }
                shift_range(&mut reference.name, byte_base);
                self.parser.type_references.push(reference);
            }
            self.type_parameters.reserve(child.type_parameters.len());
            for mut entry in child.type_parameters {
                entry.declaration = StmtId(entry.declaration.0 + stmt_base);
                for param in &mut entry.parameters {
                    if let Some(name) = &mut param.name {
                        shift_range(name, byte_base);
                    }
                    shift_range(&mut param.annotation, byte_base);
                }
                self.type_parameters.push(entry);
            }
            self.delimiters.reserve(child.delimiters.len());
            for (stmt_id, offset) in child.delimiters {
                self.delimiters
                    .push((StmtId(stmt_id.0 + stmt_base), offset + byte_base));
            }
            let next_depth = depth.saturating_add(1);
            for expr in &self.parser.nodes[expr_base..] {
                if let ExprKind::FunctionLiteral { signature, body } = &expr.kind {
                    if pending.len() >= MAX_CLOSURES {
                        break;
                    }
                    pending.push((signature.clone(), body.clone(), next_depth));
                }
            }
            closures.push(ClosureNode {
                depth,
                signature_span: sig_span,
                body_span,
                signature,
                body: Some(StmtId(stmt_base + child_root.0)),
                has_body_diagnostics,
            });
        }
        closures
            .sort_unstable_by_key(|closure| (closure.signature_span.start, closure.body_span.end));
        closures.dedup_by_key(|closure| (closure.signature_span.start, closure.body_span.end));
        closures
    }

    pub(super) fn add(&mut self, kind: StmtKind, span: Range<usize>) -> StmtId {
        let id = StmtId(self.statements.len());
        self.statements.push(Statement { kind, span });
        id
    }

    pub(super) fn add_delimited(
        &mut self,
        kind: StmtKind,
        span: Range<usize>,
        delimiter: Option<usize>,
    ) -> StmtId {
        let id = self.add(kind, span);
        if let Some(offset) = delimiter {
            self.delimiters.push((id, offset));
        }
        id
    }

    pub(super) fn take(&mut self, kind: TokenKind) -> Option<Token> {
        if self.parser.tokens.peek().is_some_and(|t| t.kind == kind) {
            self.parser.tokens.next()
        } else {
            None
        }
    }

    pub(super) fn eat(&mut self, kind: TokenKind) -> bool {
        self.take(kind).is_some()
    }

    pub(super) fn block(&mut self, depth: usize) -> StmtId {
        let start = self
            .parser
            .tokens
            .peek()
            .map_or(self.parser.source.len(), |t| t.span.start);
        if depth >= 128 || !self.eat(TokenKind::LBrace) {
            self.parser.error(
                start..start,
                "expected block or block nesting limit exceeded",
            );
            return self.add(StmtKind::Missing, start..start);
        }
        let mut statements = Vec::new();
        while let Some(token) = self.parser.tokens.peek() {
            if token.kind == TokenKind::RBrace {
                break;
            }
            if self.eat(TokenKind::Semicolon) {
                continue;
            }
            let before = self
                .parser
                .tokens
                .peek()
                .expect("statement token")
                .span
                .start;
            statements.push(self.statement(depth + 1));
            if self.eat(TokenKind::Semicolon) {
                continue;
            }
            if self
                .parser
                .tokens
                .peek()
                .is_some_and(|t| t.kind == TokenKind::RBrace)
            {
                break;
            }
            self.parser
                .error_here("expected statement separator", Some("expected ';'"));
            // Always make progress, including for unsupported control flow.
            while let Some(next) = self.parser.tokens.peek() {
                if matches!(next.kind, TokenKind::Semicolon | TokenKind::RBrace)
                    && next.span.start > before
                {
                    break;
                }
                self.parser.tokens.next();
            }
        }
        let end = self.parser.close(
            TokenKind::RBrace,
            "expected '}' after block",
            self.parser.source.len(),
        );
        self.add(StmtKind::Block { statements }, start..end)
    }

    pub(super) fn expression_list(&mut self) -> Vec<ExprId> {
        let mut values = vec![self.parser.expression(1, 0)];
        while self.eat(TokenKind::Comma) {
            values.push(self.parser.expression(1, 0));
        }
        values
    }

    pub(super) fn statement(&mut self, depth: usize) -> StmtId {
        let Some(token) = self.parser.tokens.peek().cloned() else {
            let end = self.parser.source.len();
            self.parser.error(end..end, "expected statement");
            return self.add(StmtKind::Missing, end..end);
        };
        if token.kind == TokenKind::RBrace {
            self.parser.error(token.span.clone(), "expected statement");
            return self.add(StmtKind::Missing, token.span.start..token.span.start);
        }
        if token.kind == TokenKind::Select {
            return self.select(depth);
        }
        if matches!(
            token.kind,
            TokenKind::If | TokenKind::For | TokenKind::Switch
        ) {
            return self.control(depth);
        }
        if matches!(
            token.kind,
            TokenKind::Break | TokenKind::Continue | TokenKind::Goto | TokenKind::Fallthrough
        ) {
            self.parser.tokens.next();
            let label = if token.kind != TokenKind::Fallthrough
                && self
                    .parser
                    .tokens
                    .peek()
                    .is_some_and(|t| t.kind == TokenKind::Ident)
            {
                Some(self.parser.tokens.next().expect("branch label").span)
            } else {
                None
            };
            if token.kind == TokenKind::Goto && label.is_none() {
                self.parser.error(token.span.clone(), "goto requires label");
            }
            let end = label.as_ref().map_or(token.span.end, |l| l.end);
            return self.add(
                StmtKind::Branch {
                    keyword: token.kind,
                    label,
                },
                token.span.start..end,
            );
        }
        if token.kind == TokenKind::Ident
            && self
                .parser
                .tokens
                .clone()
                .nth(1)
                .is_some_and(|t| t.kind == TokenKind::Colon)
        {
            self.parser.tokens.next();
            self.parser.tokens.next();
            if depth >= 128 {
                self.parser
                    .error(token.span.clone(), "label nesting limit exceeded");
                return self.add(StmtKind::Missing, token.span);
            }
            let statement = if self
                .parser
                .tokens
                .peek()
                .is_none_or(|t| matches!(t.kind, TokenKind::RBrace | TokenKind::Semicolon))
            {
                None
            } else {
                Some(self.statement(depth + 1))
            };
            // Like go/ast, a label covers its implicit/explicit empty statement:
            // `L: ;` ends after the semicolon and `L:` before `}` ends at the
            // closing brace (implicit empty statements end at their token).
            let end = statement.map_or_else(
                || {
                    self.parser
                        .tokens
                        .peek()
                        .map_or(token.span.end, |next| match next.kind {
                            TokenKind::Semicolon => next.span.end,
                            TokenKind::RBrace => next.span.start,
                            _ => token.span.end,
                        })
                },
                |id| self.statements[id.0].span.end,
            );
            return self.add(
                StmtKind::Label {
                    name: token.span.clone(),
                    statement,
                },
                token.span.start..end,
            );
        }
        if token.kind == TokenKind::LBrace {
            return self.block(depth);
        }
        let spelling = &self.parser.source[token.span.clone()];
        if matches!(spelling, "var" | "const" | "type") {
            return self.declaration();
        }
        if spelling == "return" {
            self.parser.tokens.next();
            let values = if self
                .parser
                .tokens
                .peek()
                .is_none_or(|t| matches!(t.kind, TokenKind::Semicolon | TokenKind::RBrace))
            {
                Vec::new()
            } else {
                self.expression_list()
            };
            let end = values
                .last()
                .map_or(token.span.end, |id| self.parser.nodes[id.0].span.end);
            return self.add(StmtKind::Return { values }, token.span.start..end);
        }
        if matches!(token.kind, TokenKind::Go | TokenKind::Defer) {
            self.parser.tokens.next();
            let call = self.parser.expression(1, 0);
            let expr = &self.parser.nodes[call.0];
            let end = expr.span.end;
            let is_go = token.kind == TokenKind::Go;
            match expr.kind {
                ExprKind::Parenthesized { .. } => {
                    let start = expr.span.start;
                    self.parser.error(
                        start..start,
                        if is_go {
                            "expression in go must not be parenthesized"
                        } else {
                            "expression in defer must not be parenthesized"
                        },
                    );
                }
                ExprKind::Call { .. } | ExprKind::Missing => {}
                _ => self.parser.error(
                    end..end,
                    if is_go {
                        "expression in go must be function call"
                    } else {
                        "expression in defer must be function call"
                    },
                ),
            }
            let kind = if is_go {
                StmtKind::Go { call }
            } else {
                StmtKind::Defer { call }
            };
            return self.add(kind, token.span.start..end);
        }
        self.simple_statement()
    }
}

fn shift_range(range: &mut Range<usize>, base: usize) {
    range.start += base;
    range.end += base;
}

fn rebase_statement(stmt: &mut Statement, stmt_base: usize, expr_base: usize, byte_base: usize) {
    shift_range(&mut stmt.span, byte_base);
    match &mut stmt.kind {
        StmtKind::Block { statements } => {
            for id in statements {
                id.0 += stmt_base;
            }
        }
        StmtKind::Expression { expression } => expression.0 += expr_base,
        StmtKind::Assignment {
            left,
            operator,
            right,
        } => {
            for id in left {
                id.0 += expr_base;
            }
            shift_range(operator, byte_base);
            for id in right {
                id.0 += expr_base;
            }
        }
        StmtKind::Return { values } => {
            for id in values {
                id.0 += expr_base;
            }
        }
        StmtKind::Increment {
            expression,
            operator,
        } => {
            expression.0 += expr_base;
            shift_range(operator, byte_base);
        }
        StmtKind::Send { channel, value } => {
            channel.0 += expr_base;
            value.0 += expr_base;
        }
        StmtKind::Go { call } | StmtKind::Defer { call } => call.0 += expr_base,
        StmtKind::Declaration {
            keyword,
            names,
            annotation,
            values,
        } => {
            shift_range(keyword, byte_base);
            for name in names {
                shift_range(name, byte_base);
            }
            if let Some(annotation) = annotation {
                shift_range(annotation, byte_base);
            }
            for id in values {
                id.0 += expr_base;
            }
        }
        StmtKind::Missing => {}
        StmtKind::DeclarationGroup { declarations } => {
            for id in declarations {
                id.0 += stmt_base;
            }
        }
        StmtKind::Select { cases } => {
            for id in cases {
                id.0 += stmt_base;
            }
        }
        StmtKind::CommunicationCase {
            communication,
            statements,
        } => {
            if let Some(id) = communication {
                id.0 += stmt_base;
            }
            for id in statements {
                id.0 += stmt_base;
            }
        }
        StmtKind::RangeClause {
            left,
            operator,
            value,
        } => {
            for id in left {
                id.0 += expr_base;
            }
            if let Some(operator) = operator {
                shift_range(operator, byte_base);
            }
            value.0 += expr_base;
        }
        StmtKind::RangeFor { clause, body } => {
            clause.0 += stmt_base;
            body.0 += stmt_base;
        }
        StmtKind::Branch { label, .. } => {
            if let Some(label) = label {
                shift_range(label, byte_base);
            }
        }
        StmtKind::Label { name, statement } => {
            shift_range(name, byte_base);
            if let Some(id) = statement {
                id.0 += stmt_base;
            }
        }
        StmtKind::If {
            init,
            condition,
            then_block,
            otherwise,
        } => {
            if let Some(id) = init {
                id.0 += stmt_base;
            }
            condition.0 += expr_base;
            then_block.0 += stmt_base;
            if let Some(id) = otherwise {
                id.0 += stmt_base;
            }
        }
        StmtKind::For {
            init,
            condition,
            post,
            body,
        } => {
            if let Some(id) = init {
                id.0 += stmt_base;
            }
            if let Some(id) = condition {
                id.0 += expr_base;
            }
            if let Some(id) = post {
                id.0 += stmt_base;
            }
            body.0 += stmt_base;
        }
        StmtKind::Switch { init, tag, cases } => {
            if let Some(id) = init {
                id.0 += stmt_base;
            }
            if let Some(id) = tag {
                id.0 += expr_base;
            }
            for id in cases {
                id.0 += stmt_base;
            }
        }
        StmtKind::TypeSwitch { init, guard, cases } => {
            if let Some(id) = init {
                id.0 += stmt_base;
            }
            guard.0 += stmt_base;
            for id in cases {
                id.0 += stmt_base;
            }
        }
        StmtKind::Case {
            values, statements, ..
        } => {
            for id in values {
                id.0 += expr_base;
            }
            for id in statements {
                id.0 += stmt_base;
            }
        }
    }
}

fn rebase_expr(expr: &mut Expr, expr_base: usize, byte_base: usize) {
    shift_range(&mut expr.span, byte_base);
    match &mut expr.kind {
        ExprKind::Name | ExprKind::Literal(_) | ExprKind::Missing | ExprKind::Type => {}
        ExprKind::Composite {
            literal_type,
            elements,
        } => {
            if let Some(id) = literal_type {
                id.0 += expr_base;
            }
            for id in elements {
                id.0 += expr_base;
            }
        }
        ExprKind::KeyValue { key, value } => {
            key.0 += expr_base;
            value.0 += expr_base;
        }
        ExprKind::FunctionLiteral { signature, body } => {
            shift_range(signature, byte_base);
            shift_range(body, byte_base);
        }
        ExprKind::Unary { operator, operand } => {
            shift_range(operator, byte_base);
            operand.0 += expr_base;
        }
        ExprKind::Binary {
            left,
            operator,
            right,
        } => {
            left.0 += expr_base;
            shift_range(operator, byte_base);
            right.0 += expr_base;
        }
        ExprKind::Parenthesized { expression } => expression.0 += expr_base,
        ExprKind::Selector { operand, field } => {
            operand.0 += expr_base;
            shift_range(field, byte_base);
        }
        ExprKind::Call {
            function,
            arguments,
            ellipsis,
            ..
        } => {
            function.0 += expr_base;
            for id in arguments {
                id.0 += expr_base;
            }
            if let Some(offset) = ellipsis
                && let Ok(delta) = u32::try_from(byte_base)
            {
                *ellipsis = NonZeroU32::new(offset.get().saturating_add(delta));
            }
        }
        ExprKind::Index { operand, arguments } => {
            operand.0 += expr_base;
            for id in arguments {
                id.0 += expr_base;
            }
        }
        ExprKind::Slice {
            operand,
            low,
            high,
            max,
            ..
        } => {
            operand.0 += expr_base;
            if let Some(id) = low {
                id.0 += expr_base;
            }
            if let Some(id) = high {
                id.0 += expr_base;
            }
            if let Some(id) = max {
                id.0 += expr_base;
            }
        }
        ExprKind::TypeAssertion {
            operand,
            asserted_type,
        } => {
            operand.0 += expr_base;
            shift_range(asserted_type, byte_base);
        }
        ExprKind::TypeSwitchGuard { operand } => operand.0 += expr_base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_with_closures_inlines_nested_bodies_and_rebases_metadata() {
        let src = concat!(
            "{\n",
            "\tf := func(a int, rest ...string) (out int) {\n",
            "\t\tvar x = 1\n",
            "\t\ttype Box[T any] struct{ v T }\n",
            "\t\tg := func() {\n",
            "\t\t\tfoo(rest...)\n",
            "\t\t\tswitch x {\n",
            "\t\t\tcase 1:\n",
            "\t\t\t\t_ = a\n",
            "\t\t\t}\n",
            "\t\t}\n",
            "\t\t_ = g\n",
            "\t\treturn x\n",
            "\t}\n",
            "\t_ = f\n",
            "}\n",
        );
        let shallow = parse_block(src);
        assert!(!shallow.closures_inlined());
        assert!(shallow.closures().is_empty());

        let tree = BlockTree::parse_with_closures(src);
        assert!(tree.closures_inlined());
        assert!(tree.diagnostics().is_empty());
        assert_eq!(tree.closures().len(), 2);

        let outer = &tree.closures()[0];
        let inner = &tree.closures()[1];
        assert_eq!(outer.depth(), 0);
        assert_eq!(inner.depth(), 1);
        assert!(outer.body().is_some());
        assert!(inner.body().is_some());
        assert!(!outer.has_body_diagnostics());
        assert!(!inner.has_body_diagnostics());
        assert_eq!(
            tree.closure_at(outer.signature_span(), outer.body_span())
                .and_then(|c| c.body()),
            outer.body()
        );
        assert_eq!(
            tree.closure_at(inner.signature_span(), inner.body_span())
                .and_then(|c| c.body()),
            inner.body()
        );
        assert_eq!(outer.signature().parameters.len(), 2);
        assert!(outer.signature().parameters[1].variadic);
        assert_eq!(outer.signature().results.len(), 1);

        // Verify rebased `var x = 1` delimiter, `case 1:` delimiter, `...` ellipsis,
        // and local type parameters all point to exact source substrings.
        let mut saw_var_eq = false;
        let mut saw_case_colon = false;
        for (idx, stmt) in tree.statements().iter().enumerate() {
            let id = StmtId(idx);
            if let Some(eq) = tree.declaration_equals(id) {
                assert_eq!(&src[eq..eq + 1], "=");
                saw_var_eq = true;
            }
            if let Some(after_colon) = tree.clause_body_start(id) {
                assert_eq!(&src[after_colon - 1..after_colon], ":");
                saw_case_colon = true;
            }
            let _ = stmt;
        }
        assert!(saw_var_eq);
        assert!(saw_case_colon);

        let ellipsis = tree
            .expressions()
            .iter()
            .find_map(|expr| match expr.kind {
                ExprKind::Call {
                    ellipsis: Some(offset),
                    ..
                } => Some(offset.get() as usize),
                _ => None,
            })
            .expect("rebased variadic call ellipsis");
        assert_eq!(&src[ellipsis..ellipsis + 3], "...");

        assert_eq!(tree.type_parameters().len(), 1);
        let tp = &tree.type_parameters()[0];
        assert!(matches!(
            tree.statement(tp.declaration).map(|s| &s.kind),
            Some(StmtKind::Declaration { .. })
        ));
        let tp_name = tp.parameters[0].name.as_ref().expect("type param name");
        assert_eq!(&src[tp_name.clone()], "T");
    }

    #[test]
    fn malformed_closure_diagnostics_stay_isolated_from_outer_block() {
        let src =
            "{\n\tgood := func() int { return 1 }\n\tbad := func() { if }\n\t_, _ = good, bad\n}\n";
        let tree = BlockTree::parse_with_closures(src);
        assert!(tree.diagnostics().is_empty());
        assert_eq!(tree.closures().len(), 2);
        assert!(!tree.closures()[0].has_body_diagnostics());
        assert!(tree.closures()[1].has_body_diagnostics());
    }

    #[test]
    fn deeply_nested_closures_respect_depth_budget() {
        let src = format!(
            "{{ {}return{} }}",
            "func(){".repeat(135),
            "}();".repeat(135)
        );
        let tree = BlockTree::parse_with_closures(&src);
        assert!(tree.closures_inlined());
        assert!(
            tree.closures()
                .iter()
                .any(|c| c.depth() == 127 && c.body().is_some())
        );
        assert!(
            tree.closures()
                .iter()
                .any(|c| c.depth() == 128 && c.body().is_none())
        );
    }
}
