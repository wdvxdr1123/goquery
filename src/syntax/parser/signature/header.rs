//! Named function headers and reusable parameter-list parsing.
use crate::syntax::ast::signature::Signature;
use crate::syntax::parser::expression::Parser;
use crate::syntax::parser::signature::ParameterContext;
use crate::syntax::token::TokenKind;

/// Parses a named function/method header ending before its opening body brace.
/// Type references include nested aggregate member types, without owning source.
pub fn parse_signature(source: &str) -> Signature {
    header(source, HeaderKind::Named)
}

/// Parses a function literal/type signature ending before its optional body.
pub fn parse_literal_signature(source: &str) -> Signature {
    header(source, HeaderKind::Literal)
}

/// Parses an interface method signature `(params...) results...` without a `func` keyword.
pub fn parse_method_signature(source: &str) -> Signature {
    let mut parser = Parser::new(source);
    let (parameters, end) = parser.parameter_list(ParameterContext::Inputs, 0);
    let (results, _) = parser.result_parameters(0, end);
    parser.finish_trailing("unexpected token after method signature");
    Signature {
        receiver: Vec::new(),
        type_parameters: Vec::new(),
        parameters,
        results,
        diagnostics: parser.diagnostics,
        type_references: parser.type_references,
        expressions: parser.nodes,
    }
}

/// Parses a standalone type-parameter list `[T any, U ~int]`.
pub fn parse_type_parameters(source: &str) -> Signature {
    let mut parser = Parser::new(source);
    let type_parameters = parser.parameter_list(ParameterContext::TypeParameters, 0).0;
    parser.finish_trailing("unexpected token after type parameters");
    Signature {
        receiver: Vec::new(),
        type_parameters,
        parameters: Vec::new(),
        results: Vec::new(),
        diagnostics: parser.diagnostics,
        type_references: parser.type_references,
        expressions: parser.nodes,
    }
}

#[derive(PartialEq, Eq)]
pub(in crate::syntax::parser) enum HeaderKind {
    Named,
    Literal,
}

fn header(source: &str, kind: HeaderKind) -> Signature {
    let mut parser = Parser::new(source);
    let mut signature = parser.signature_header(kind);
    parser.finish_trailing("unexpected token after signature");
    signature.diagnostics = parser.diagnostics;
    signature.type_references = parser.type_references;
    signature.expressions = parser.nodes;
    signature
}

impl Parser<'_> {
    pub(in crate::syntax::parser) fn signature_header(&mut self, kind: HeaderKind) -> Signature {
        self.expect_kind(TokenKind::Func, "expected func");
        let receiver = if kind == HeaderKind::Named && self.at(TokenKind::LParen) {
            self.parameter_list(ParameterContext::Inputs, 0).0
        } else {
            Vec::new()
        };
        if kind == HeaderKind::Named {
            self.expect_kind(TokenKind::Ident, "expected function name");
        }
        let type_parameters = if kind == HeaderKind::Named && self.at(TokenKind::LBrack) {
            self.parameter_list(ParameterContext::TypeParameters, 0).0
        } else {
            Vec::new()
        };
        let (parameters, end) = self.parameter_list(ParameterContext::Inputs, 0);
        let (results, _) = self.result_parameters(0, end);
        Signature {
            receiver,
            type_parameters,
            parameters,
            results,
            ..Signature::default()
        }
    }
}
