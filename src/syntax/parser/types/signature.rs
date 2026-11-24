//! Tree-aware function-type signature parsing for [`TypeSyntax`].
use crate::syntax::ast::types::{SigNodeId, SignatureName, SignatureNameKind};
use crate::syntax::parser::expression::Parser;
use crate::syntax::parser::signature::ParameterContext;
use crate::syntax::parser::types::tree::TypeTreeBuilder;
use crate::syntax::token::TokenKind;

impl Parser<'_> {
    pub(super) fn function_type_signature_tree(
        &mut self,
        depth: usize,
        mut tree: Option<&mut TypeTreeBuilder>,
    ) -> (usize, Option<SigNodeId>) {
        // Function types cannot have type parameters, but go/parser still consumes
        // and reports them before parsing the parameter list. Consuming the list
        // keeps trailing conversions/calls and function-literal bodies recoverable
        // (e.g. `(func [P any]())(nil)` and `func [P any]() {}`).
        if self.at(TokenKind::LBrack) {
            let start = self
                .tokens
                .peek()
                .expect("peeked type parameter list")
                .span
                .start;
            let (_, end) = self.parameter_list(ParameterContext::TypeParameters, depth);
            self.error(start..end, "function type must have no type parameters");
        }
        let sig_start = self
            .tokens
            .peek()
            .map_or(self.source.len(), |token| token.span.start);
        let (parameters, param_nodes, end) =
            self.parameter_list_with_tree(ParameterContext::Inputs, depth, tree.as_deref_mut());
        let (results, result_nodes, end) =
            self.result_parameters_with_tree(depth, end, tree.as_deref_mut());
        for (parameters, kind) in [
            (parameters, SignatureNameKind::Parameter),
            (results, SignatureNameKind::Result),
        ] {
            self.signature_names
                .extend(parameters.into_iter().filter_map(|parameter| {
                    parameter.name.map(|name| SignatureName {
                        name,
                        kind,
                        annotation: parameter.annotation,
                        variadic: parameter.variadic,
                    })
                }));
        }
        let sig_id = tree.map(|t| {
            let variadic = param_nodes.last().is_some_and(|param| param.variadic);
            t.push_sig(sig_start..end, param_nodes, result_nodes, variadic)
        });
        (end, sig_id)
    }
}
