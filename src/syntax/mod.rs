//! Go syntax frontend. All source spans use UTF-8 byte offsets.
//! Declaration extraction streams tokens and skips bodies without building trees.
//! No parser framework, workspace, or LSP dependencies.
mod ast;
pub mod format;
mod lexer;
mod literal;
mod parser;
pub mod token;
/// Read-only syntax index for protocol syntax features.
pub mod view;

pub use ast::{AggregateMember, CompactStr, Import, ImportName, MemberKind, MemberName};
pub use ast::{BlockTree, LocalTypeParameters, Statement, StmtId, StmtKind};
pub use ast::{
    ChanDir, FieldNode, InterfaceMember, InterfaceMemberNode, ParamNode, SigNode, SigNodeId,
    SignatureName, SignatureNameKind, TypeField, TypeNode, TypeNodeId, TypeNodeKind, TypeReference,
    TypeSyntax, TypeTreeKind, TypeTreeNode,
};
pub use ast::{Diagnostic, Expr, ExprId, ExprKind, ExpressionTree, Stub, Symbol, SymbolKind};
pub use ast::{Parameter, Signature};
pub use ast::{TypeConstructor, TypeInfo, TypeTarget};
pub use format::{
    AggregateLayout, ExprSpacing, FormatOptions, TagFormat, format_expr_node,
    format_expression_tree, format_sig_node, format_signature, format_signature_params,
    format_signature_results, format_type_node, format_type_params, format_type_syntax,
    strip_comments,
};
pub use lexer::{Lexer, is_exported_name, is_identifier_continue, is_identifier_start};
pub use literal::decode_import_path;
pub use literal::decode_rune_literal;
pub use literal::decode_string_literal;
pub use literal::quote_bytes;
pub use literal::quote_string;
pub use parser::parse_constraint;
pub use parser::parse_type;
pub use parser::parse_type_prefix;
pub(crate) use parser::stub_with_identifiers;
pub use parser::validate_file;
pub use parser::{DeclSpecKind, parse_block, parse_decl_spec, parse_declaration};
pub(crate) use parser::{
    ImportSpec, qualified_prefixes, validate_file_with_imports, visit_import_spans,
};
pub use parser::{aggregate_members, aggregate_offset, type_parameter_end};
pub use parser::{parse_expression, stub};
pub use parser::{
    parse_literal_signature, parse_method_signature, parse_signature, parse_type_parameters,
};
pub use token::{Token, TokenKind};
