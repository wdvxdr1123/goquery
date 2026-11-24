//! Extracts shallow named embeddings with bounded per-member token storage.
mod named;
mod search;
use crate::syntax::ast::AggregateMember;
use crate::syntax::ast::declarations::{CompactStr, MemberName, TypeConstructor, TypeInfo};
use crate::syntax::lexer::Lexer;
use crate::syntax::token::{Token, TokenKind};

pub(super) fn type_info(
    source: &str,
    constructor: TypeConstructor,
    offset: usize,
) -> Option<Box<TypeInfo>> {
    let param_end = type_parameter_end(source);
    let parameter_end = u16::try_from(param_end.unwrap_or(0)).unwrap_or(u16::MAX);
    if matches!(
        constructor,
        TypeConstructor::Named | TypeConstructor::Pointer | TypeConstructor::Unknown
    ) && let Some(target) = named::target_with_parameter_end(source, param_end)
    {
        return Some(Box::new(TypeInfo {
            parameter_end,
            constructor,
            embeddings_complete: true,
            direct_methods_mask: 0,
            target: Some(target),
            embedded: Box::default(),
            members: Box::default(),
            search_members: Box::default(),
        }));
    }
    let (offset, constructor) = match constructor {
        TypeConstructor::Struct | TypeConstructor::Interface if offset == usize::MAX => {
            return None;
        }
        TypeConstructor::Struct | TypeConstructor::Interface => (offset, constructor),
        TypeConstructor::Unknown => {
            let (offset, interface) = search::root_with_parameter_end(source, param_end)?;
            let constructor = if interface {
                TypeConstructor::Interface
            } else {
                TypeConstructor::Struct
            };
            (offset, constructor)
        }
        _ => return None,
    };
    Some(Box::new(scan_aggregate(
        source,
        offset,
        parameter_end,
        constructor,
    )))
}

struct AggregateSummary {
    complete: bool,
    direct_methods_mask: u64,
    embedded: Vec<CompactStr>,
    members: Vec<CompactStr>,
}

impl AggregateSummary {
    fn new() -> Self {
        Self {
            complete: true,
            direct_methods_mask: 0,
            embedded: Vec::new(),
            members: Vec::new(),
        }
    }

    fn classify_member(
        &mut self,
        source: &str,
        interface: bool,
        header: &[Token],
        scan: &search::MemberScan,
    ) {
        let mut leading_end = 0;
        let mut expect_name = true;
        let mut name_count = 0usize;
        while leading_end < header.len() {
            let kind = header[leading_end].kind;
            if expect_name && kind == TokenKind::Ident {
                name_count += 1;
                expect_name = false;
                leading_end += 1;
            } else if !expect_name && kind == TokenKind::Comma {
                expect_name = true;
                leading_end += 1;
            } else {
                break;
            }
        }
        // X[N] may be an embedded instantiation; X[N]T is an explicit field.
        // Complex named field annotations cannot hide a root embedding.
        let explicit_field = !interface
            && name_count > 0
            && leading_end < header.len()
            && (field_type_start(header[leading_end].kind)
                || header[leading_end].kind == TokenKind::LBrack
                    && header[leading_end + 1..].iter().any(|token| {
                        field_type_start(token.kind) || token.kind == TokenKind::LBrack
                    }));
        let method = interface
            && header.len() >= 2
            && header[0].kind == TokenKind::Ident
            && header[1].kind == TokenKind::LParen;
        let opaque = scan.has_group || header.len() > 5;
        self.complete &= !opaque || method || explicit_field;
        if !opaque && let Some(name) = embedded_name(source, header) {
            self.embedded.push(name.into());
        } else if !search::is_named_member(interface, header)
            && let Some(embedding) = generic_embedding(source, header, scan.end)
        {
            // Recover the embedded instantiation identity without retaining an
            // argument syntax tree.
            self.embedded.push(embedding.into());
        } else {
            if method && name_count == 1 {
                let name = &source[header[0].span.clone()];
                if name != "_" {
                    self.direct_methods_mask |= TypeInfo::method_name_bit(name);
                }
            }
            self.members.extend(
                header[..leading_end]
                    .iter()
                    .filter(|token| token.kind == TokenKind::Ident)
                    .map(|token| CompactStr::from(&source[token.span.clone()])),
            );
        }
    }
}

fn scan_aggregate(
    source: &str,
    offset: usize,
    parameter_end: u16,
    fallback_constructor: TypeConstructor,
) -> TypeInfo {
    let Some((interface, mut tokens)) = search::open_aggregate(source, offset) else {
        return TypeInfo {
            parameter_end,
            constructor: fallback_constructor,
            embeddings_complete: false,
            direct_methods_mask: 0,
            target: None,
            embedded: Box::default(),
            members: Box::default(),
            search_members: Box::default(),
        };
    };
    // Type arguments affect member types, not their declaration identities.
    let body = &source[offset..];
    let mut header = Vec::new();
    let mut summary = AggregateSummary::new();
    let mut search_members: Vec<MemberName> = Vec::new();
    let mut closed = false;
    let mut malformed_depth = false;
    let mut remaining = 4096usize;
    let mut name_bytes = 256 * 1024usize;
    loop {
        let scan = search::read_member_header(&mut tokens, &mut header);
        malformed_depth |= scan.unmatched_closing || scan.group_unclosed;
        if scan.truncated {
            summary.complete = false;
            break;
        }
        if !header.is_empty() {
            if scan.terminated && !malformed_depth {
                summary.classify_member(body, interface, &header, &scan);
            }
            if remaining > 0 {
                let members_empty = summary.members.is_empty();
                let mut visit = |member: AggregateMember, direct: bool| {
                    if !direct || members_empty {
                        search_members.push(member.symbol);
                    }
                };
                let mut sink = search::Sink {
                    remaining,
                    name_bytes,
                    visit: &mut visit,
                };
                search::field(
                    source,
                    offset,
                    "",
                    0,
                    interface,
                    (&header, scan.end),
                    &mut sink,
                );
                remaining = sink.remaining;
                name_bytes = sink.name_bytes;
            }
        }
        if scan.hit_rbrace {
            closed = !malformed_depth;
            break;
        }
        if !scan.terminated {
            break;
        }
    }
    TypeInfo {
        parameter_end,
        constructor: if interface {
            TypeConstructor::Interface
        } else {
            TypeConstructor::Struct
        },
        embeddings_complete: summary.complete && closed,
        direct_methods_mask: if closed {
            summary.direct_methods_mask
        } else {
            0
        },
        target: None,
        embedded: summary.embedded.into_boxed_slice(),
        members: summary.members.into_boxed_slice(),
        search_members: search_members.into_boxed_slice(),
    }
}

fn generic_embedding(source: &str, header: &[Token], end: usize) -> Option<String> {
    let type_end = header
        .last()
        .filter(|token| token.kind == TokenKind::String)
        .map_or(end, |token| token.span.start);
    let annotation = &source[header[0].span.start..type_end];
    if annotation.len() > 16 * 1024 {
        return None;
    }
    let mut tokens = Lexer::new(annotation).peekable();
    let (_, mut name) = named::qualified_name(annotation, &mut tokens, false)?;
    let opening = tokens
        .next()
        .filter(|token| token.kind == TokenKind::LBrack)?;
    let arguments = annotation[opening.span.end..].trim_end();
    named::append_bracketed_tokens(arguments, &mut Lexer::new(arguments), &mut name, false)
        .then_some(name)
}

/// Returns aggregate search names and spans, including nested/embedded members.
/// Generic parameter lists and alias markers may precede the type expression.
/// Walking is bounded to 64 nested aggregates, 4,096 names, 256 KiB of name
/// bytes, 16 KiB per name and 8,192 header tokens per member. Results are partial
/// when a bound is reached.
pub fn aggregate_members(source: &str) -> Vec<AggregateMember> {
    let mut names = Vec::new();
    if let Some((offset, _)) = search::root(source) {
        search::walk(source, offset, "", 0, &mut |member, _| names.push(member));
    }
    names
}

/// Byte offset of the root aggregate after optional type parameters or `=`.
pub fn aggregate_offset(source: &str) -> Option<usize> {
    search::root(source).map(|(offset, _)| offset)
}

/// End of a proven declaration parameter list, excluding array/slice syntax.
pub fn type_parameter_end(source: &str) -> Option<usize> {
    named::parameter_end(source)
}

fn field_type_start(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Ident
            | TokenKind::Mul
            | TokenKind::Struct
            | TokenKind::Interface
            | TokenKind::Func
            | TokenKind::Map
            | TokenKind::Chan
            | TokenKind::Arrow
    )
}

fn embedded_name(source: &str, tokens: &[Token]) -> Option<String> {
    let mut iter = tokens.iter().cloned().peekable();
    let (_, name) = named::qualified_name(source, &mut iter, false)?;
    if iter.peek().is_some_and(|t| t.kind == TokenKind::String) {
        iter.next();
    }
    iter.next().is_none().then_some(name)
}
