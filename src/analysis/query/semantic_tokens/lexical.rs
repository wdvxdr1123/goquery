//! Single-pass lexical scanning for semantic tokens, excluding import strings.
use super::SemanticTokenKind;
use super::roles::{Span, TokenName, TokenRole};
use crate::syntax::{Lexer, TokenKind};
use crate::workspace::Workspace;
use std::path::Path;

pub(super) struct LexicalScan {
    pub(super) names: Vec<TokenName>,
    pub(super) tokens: Vec<(Span, SemanticTokenKind)>,
    pub(super) format_strings: Vec<u32>,
}

/// An unavailable imported literal may still expose a written container. Only
/// project that syntax: do not follow named declarations or invent field types.
pub(super) fn container_element(text: &str, key: bool) -> Option<&str> {
    use crate::syntax::TypeNodeKind;
    if text.len() > crate::analysis::budget::MAX_BYTES {
        return None;
    }
    let parsed = crate::syntax::parse_type(text);
    if !parsed.diagnostics().is_empty() {
        return None;
    }
    let mut span = parsed.span.clone();
    for _ in 0..crate::analysis::budget::MAX_DEPTH {
        let node = parsed.type_nodes().iter().find(|n| n.span == span)?;
        let child = parsed
            .type_nodes()
            .iter()
            .find(|c| c.span != span && span.start <= c.span.start && c.span.end <= span.end)?;
        match node.kind {
            TypeNodeKind::Parenthesized => span = child.span.clone(),
            TypeNodeKind::Array | TypeNodeKind::Slice if !key => {
                return text.get(child.span.clone());
            }
            TypeNodeKind::Map if key => return text.get(child.span.clone()),
            TypeNodeKind::Map => {
                let value = parsed
                    .type_nodes()
                    .iter()
                    .find(|v| child.span.end <= v.span.start && v.span.end <= span.end)?;
                return text.get(value.span.clone());
            }
            _ => return None,
        }
    }
    None
}

/// Scans `source` once with comments enabled, producing sorted identifier
/// names (including virtual import package names), windowed lexical tokens,
/// and start offsets of non-import string literals that may hold printf verbs.
pub(super) fn scan(
    workspace: &Workspace,
    file: &Path,
    source: &str,
    window: Option<(usize, usize)>,
) -> LexicalScan {
    let in_window = |s: usize, e: usize| window.is_none_or(|(ws, we)| s < we && e > ws);
    let mut names = Vec::with_capacity(source.len() / 16);
    let mut tokens = Vec::with_capacity(source.len() / 24);
    let mut format_strings = Vec::new();

    let mut previous = TokenKind::Illegal;
    let mut importing = false;
    let mut grouped = false;
    let mut header_done = false;
    let mut explicit_import = false;

    for token in Lexer::with_comments(source) {
        let span = [token.span.start as u32, token.span.end as u32];
        if token.kind == TokenKind::Comment {
            if in_window(token.span.start, token.span.end) {
                tokens.push((span, SemanticTokenKind::Comment));
            }
            continue;
        }

        if token.kind == TokenKind::Ident {
            let role = if importing {
                TokenRole::Namespace
            } else {
                match previous {
                    TokenKind::Period => TokenRole::Member(None),
                    TokenKind::Package | TokenKind::Import => TokenRole::Namespace,
                    _ => TokenRole::Name,
                }
            };
            names.push(TokenName { span, role });
        }

        let mut suppress_string = false;
        if token.kind == TokenKind::Import {
            importing = true;
            explicit_import = false;
        } else if importing {
            match token.kind {
                TokenKind::LParen => grouped = true,
                TokenKind::RParen => {
                    importing = false;
                    grouped = false;
                }
                TokenKind::Ident | TokenKind::Period => explicit_import = true,
                TokenKind::Semicolon => {
                    explicit_import = false;
                    if !grouped {
                        importing = false;
                    }
                }
                TokenKind::String => {
                    suppress_string = true;
                    if !header_done && !explicit_import {
                        let literal = &source[token.span.clone()];
                        let package = crate::syntax::decode_import_path(literal).and_then(|path| {
                            let mut path = crate::syntax::CompactStr::from(path);
                            workspace.sdk_import_identity(file, &mut path);
                            workspace.declared_package_name(&path)
                        });
                        if let Some(package) = package
                            && let Some(offset) = literal.rfind(package)
                        {
                            let start = (token.span.start + offset) as u32;
                            names.push(TokenName {
                                span: [start, start + package.len() as u32],
                                role: TokenRole::Namespace,
                            });
                        }
                    }
                    explicit_import = true;
                }
                _ => {}
            }
        } else if !header_done
            && matches!(
                token.kind,
                TokenKind::Func | TokenKind::Type | TokenKind::Var | TokenKind::Const
            )
        {
            header_done = true;
        }

        if !suppress_string {
            if token.kind == TokenKind::String
                && source[token.span.clone()]
                    .as_bytes()
                    .iter()
                    .any(|&b| b == b'%' || b == b'\\')
            {
                format_strings.push(span[0]);
            }
            if let Some(kind) = lexical_kind(token.kind)
                && in_window(token.span.start, token.span.end)
            {
                tokens.push((span, kind));
            }
        }

        previous = token.kind;
    }

    LexicalScan {
        names,
        tokens,
        format_strings,
    }
}

fn lexical_kind(kind: TokenKind) -> Option<SemanticTokenKind> {
    Some(match kind {
        TokenKind::String => SemanticTokenKind::String,
        TokenKind::Int | TokenKind::Float | TokenKind::Imag | TokenKind::Char => {
            SemanticTokenKind::Number
        }
        TokenKind::Add
        | TokenKind::Sub
        | TokenKind::Mul
        | TokenKind::Quo
        | TokenKind::Rem
        | TokenKind::And
        | TokenKind::Or
        | TokenKind::Xor
        | TokenKind::Shl
        | TokenKind::Shr
        | TokenKind::AndNot
        | TokenKind::AddAssign
        | TokenKind::SubAssign
        | TokenKind::MulAssign
        | TokenKind::QuoAssign
        | TokenKind::RemAssign
        | TokenKind::AndAssign
        | TokenKind::OrAssign
        | TokenKind::XorAssign
        | TokenKind::ShlAssign
        | TokenKind::ShrAssign
        | TokenKind::AndNotAssign
        | TokenKind::Land
        | TokenKind::Lor
        | TokenKind::Arrow
        | TokenKind::Inc
        | TokenKind::Dec
        | TokenKind::Eql
        | TokenKind::Lss
        | TokenKind::Gtr
        | TokenKind::Assign
        | TokenKind::Not
        | TokenKind::Neq
        | TokenKind::Leq
        | TokenKind::Geq
        | TokenKind::Define
        | TokenKind::Ellipsis
        | TokenKind::Tilde => SemanticTokenKind::Operator,
        kind if kind
            .fixed_text()
            .and_then(TokenKind::from_keyword)
            .is_some() =>
        {
            SemanticTokenKind::Keyword
        }
        _ => return None,
    })
}
