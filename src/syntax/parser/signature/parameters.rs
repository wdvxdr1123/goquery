//! Parameter names/types are disambiguated before right-to-left distribution.
use crate::syntax::ast::signature::Parameter;
use crate::syntax::ast::types::{ParamNode, TypeNodeId};
use crate::syntax::parser::expression::Parser;
use crate::syntax::parser::types::TypeTreeBuilder;
use crate::syntax::token::TokenKind;
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::syntax::parser) enum ParameterContext {
    Inputs,
    Results,
    TypeParameters,
}

pub(in crate::syntax::parser) struct ParameterField {
    pub(in crate::syntax::parser) name: Option<Range<usize>>,
    pub(in crate::syntax::parser) annotation: Option<Range<usize>>,
    pub(in crate::syntax::parser) ty: Option<TypeNodeId>,
    pub(in crate::syntax::parser) variadic: bool,
}

impl Parser<'_> {
    pub(in crate::syntax::parser) fn parameter_list(
        &mut self,
        context: ParameterContext,
        depth: usize,
    ) -> (Vec<Parameter>, usize) {
        let (parameters, _, end) = self.parameter_list_with_tree(context, depth, None);
        (parameters, end)
    }

    pub(in crate::syntax::parser) fn parameter_list_with_tree(
        &mut self,
        context: ParameterContext,
        depth: usize,
        mut tree: Option<&mut TypeTreeBuilder>,
    ) -> (Vec<Parameter>, Vec<ParamNode>, usize) {
        let types = context == ParameterContext::TypeParameters;
        let (opening, closing) = if types {
            (TokenKind::LBrack, TokenKind::RBrack)
        } else {
            (TokenKind::LParen, TokenKind::RParen)
        };
        let start = self
            .tokens
            .peek()
            .map_or(self.source.len(), |token| token.span.start);
        self.expect_kind(opening, "expected parameter list");
        let mut fields = Vec::new();
        while let Some(token) = self.tokens.peek().cloned() {
            if token.kind == closing {
                break;
            }
            if matches!(token.kind, TokenKind::Semicolon | TokenKind::RBrace) {
                self.error(token.span, "expected parameter or closing delimiter");
                break;
            }
            fields.push(self.parameter_field_with_tree(types, depth, tree.as_deref_mut()));
            if !self.eat_kind(TokenKind::Comma) {
                break;
            }
            if self
                .tokens
                .peek()
                .is_some_and(|next| next.span.start <= token.span.start)
            {
                self.tokens.next();
                break;
            }
        }
        let end = self.close(closing, "expected parameter list closing delimiter", start);
        if fields.is_empty() && types {
            self.error(start..end, "empty type parameter list");
        }
        let named = fields
            .iter()
            .any(|field| field.name.is_some() && field.annotation.is_some());
        if named {
            let mut inherited = None;
            for field in fields.iter_mut().rev() {
                if field.annotation.is_some() {
                    inherited = field
                        .annotation
                        .clone()
                        .map(|span| (span, field.ty, field.variadic));
                } else if let Some((span, ty, variadic)) = &inherited {
                    field.annotation = Some(span.clone());
                    field.ty = *ty;
                    field.variadic = *variadic;
                } else {
                    self.error(start..end, "missing parameter type");
                }
                if field.name.is_none() {
                    self.error(start..end, "mixed named and unnamed parameters");
                }
            }
        } else {
            if types && !fields.is_empty() {
                self.error(start..end, "missing type parameter name or constraint");
            }
            for field in &mut fields {
                if field.annotation.is_none() {
                    field.annotation = field.name.take();
                    if let Some(name) = &field.annotation {
                        // `type_syntax` is bypassed for a bare unnamed type name.
                        field.ty = self.record_bare_type_name(name.clone(), tree.as_deref_mut());
                    }
                }
            }
        }
        let count = fields.len();
        let mut parameters = Vec::with_capacity(count);
        let mut param_nodes = Vec::new();
        for (index, field) in fields.into_iter().enumerate() {
            if field.variadic && (context != ParameterContext::Inputs || index + 1 != count) {
                self.error(start..end, "variadic type requires final input parameter");
            }
            if let Some(t) = tree.as_deref_mut() {
                let ty = field.ty.unwrap_or_else(|| t.push_missing(end..end));
                t.push_local(
                    &mut param_nodes,
                    ParamNode {
                        name: field.name.clone().map(TypeTreeBuilder::span32),
                        ty,
                        variadic: field.variadic,
                    },
                );
            }
            parameters.push(Parameter {
                name: field.name,
                annotation: field.annotation.unwrap_or(end..end),
                variadic: field.variadic,
            });
        }
        (parameters, param_nodes, end)
    }

    pub(in crate::syntax::parser) fn result_parameters(
        &mut self,
        depth: usize,
        fallback: usize,
    ) -> (Vec<Parameter>, usize) {
        let (results, _, end) = self.result_parameters_with_tree(depth, fallback, None);
        (results, end)
    }

    pub(in crate::syntax::parser) fn result_parameters_with_tree(
        &mut self,
        depth: usize,
        fallback: usize,
        mut tree: Option<&mut TypeTreeBuilder>,
    ) -> (Vec<Parameter>, Vec<ParamNode>, usize) {
        if self.at(TokenKind::LParen) {
            self.parameter_list_with_tree(ParameterContext::Results, depth, tree)
        } else if self
            .tokens
            .peek()
            .is_some_and(|token| starts_type(token.kind))
        {
            let (annotation, ty) = self.type_with_inference(depth + 1, true, tree.as_deref_mut());
            let end = annotation.end;
            let param_nodes = if let Some(t) = tree {
                let ty = ty.unwrap_or_else(|| t.push_missing(end..end));
                vec![ParamNode {
                    name: None,
                    ty,
                    variadic: false,
                }]
            } else {
                Vec::new()
            };
            (
                vec![Parameter {
                    name: None,
                    annotation,
                    variadic: false,
                }],
                param_nodes,
                end,
            )
        } else {
            (Vec::new(), Vec::new(), fallback)
        }
    }

    pub(in crate::syntax::parser) fn parameter_field_with_tree(
        &mut self,
        constraints: bool,
        depth: usize,
        tree: Option<&mut TypeTreeBuilder>,
    ) -> ParameterField {
        let saved = self.tokens.clone();
        let mut name = None;
        if self.at(TokenKind::Ident) {
            let ident = self.tokens.next().expect("peeked parameter identifier");
            let next = self.tokens.peek().map(|token| token.kind);
            let unnamed = next == Some(TokenKind::Period)
                || next == Some(TokenKind::LBrack) && !self.bracket_followed_by_type()
                || constraints && next == Some(TokenKind::Or);
            if unnamed {
                self.tokens = saved;
            } else {
                name = Some(ident.span);
                if !self.tokens.peek().is_some_and(|token| {
                    starts_type(token.kind)
                        || token.kind == TokenKind::Ellipsis
                        || constraints && token.kind == TokenKind::Tilde
                }) {
                    return ParameterField {
                        name,
                        annotation: None,
                        ty: None,
                        variadic: false,
                    };
                }
            }
        }
        let variadic = self.eat_kind(TokenKind::Ellipsis);
        let inferred_array = !(name.is_some() && self.at(TokenKind::LBrack));
        let (annotation, ty) = if constraints {
            self.type_elem_tree_with_inference(depth, inferred_array, tree)
        } else {
            self.type_with_inference(depth + 1, inferred_array, tree)
        };
        ParameterField {
            name,
            annotation: Some(annotation),
            ty,
            variadic,
        }
    }

    // T[P] is an unnamed instantiated type unless a following type makes the
    // brackets an array/slice belonging to the parameter named T.
    fn bracket_followed_by_type(&self) -> bool {
        let mut tokens = self.tokens.clone();
        let mut depth = 0;
        for token in tokens.by_ref() {
            match token.kind {
                TokenKind::LBrack => depth += 1,
                TokenKind::RBrack => {
                    depth -= 1;
                    if depth == 0 {
                        return tokens.next().is_some_and(|token| starts_type(token.kind));
                    }
                }
                _ => {}
            }
        }
        false
    }
}

fn starts_type(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Ident
            | TokenKind::Mul
            | TokenKind::Arrow
            | TokenKind::Func
            | TokenKind::Chan
            | TokenKind::Map
            | TokenKind::Struct
            | TokenKind::Interface
            | TokenKind::LParen
            | TokenKind::LBrack
    )
}
