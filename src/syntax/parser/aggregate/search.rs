//! Search-only aggregate walk; never builds expression or function-body trees.
use crate::syntax::ast::{AggregateMember, MemberKind, MemberName};
use crate::syntax::lexer::Lexer;
use crate::syntax::token::{Token, TokenKind};
use std::iter::Peekable;
use std::ops::Range;

pub(super) fn root_with_parameter_end(
    source: &str,
    parameter_end: Option<usize>,
) -> Option<(usize, bool)> {
    let (_, _, start) = super::named::body_prefix(source, parameter_end)?;
    let token = Lexer::new(&source[start..]).next()?;
    matches!(token.kind, TokenKind::Struct | TokenKind::Interface)
        .then_some((start + token.span.start, token.kind == TokenKind::Interface))
}

pub(super) fn root(source: &str) -> Option<(usize, bool)> {
    root_with_parameter_end(source, super::named::parameter_end(source))
}

pub(super) fn open_aggregate<'a>(
    source: &'a str,
    offset: usize,
) -> Option<(bool, Peekable<Lexer<'a>>)> {
    let mut tokens = Lexer::new(&source[offset..]).peekable();
    let kind = tokens.next()?.kind;
    if !matches!(kind, TokenKind::Struct | TokenKind::Interface)
        || tokens
            .next()
            .is_none_or(|token| token.kind != TokenKind::LBrace)
    {
        return None;
    }
    Some((kind == TokenKind::Interface, tokens))
}

pub(super) struct MemberScan {
    pub(super) end: usize,
    pub(super) has_group: bool,
    pub(super) group_unclosed: bool,
    pub(super) unmatched_closing: bool,
    pub(super) truncated: bool,
    pub(super) terminated: bool,
    pub(super) hit_rbrace: bool,
}

pub(super) fn read_member_header(
    tokens: &mut Peekable<Lexer<'_>>,
    header: &mut Vec<Token>,
) -> MemberScan {
    header.clear();
    let mut end = 0;
    let mut has_group = false;
    let mut group_unclosed = false;
    let mut unmatched_closing = false;
    let mut truncated = false;
    while let Some(token) = tokens.peek() {
        if matches!(token.kind, TokenKind::Semicolon | TokenKind::RBrace) {
            break;
        }
        let token = tokens.next().expect("peeked token exists");
        if opening(token.kind) {
            has_group = true;
            let (group_end, closed) = group(tokens, &token);
            end = group_end;
            if !closed {
                group_unclosed = true;
            }
        } else {
            if matches!(token.kind, TokenKind::RParen | TokenKind::RBrack) {
                unmatched_closing = true;
            }
            end = token.span.end;
        }
        if header.len() == 8192 {
            truncated = true;
            break;
        }
        header.push(token);
    }
    let terminator = if truncated { None } else { tokens.next() };
    MemberScan {
        end,
        has_group,
        group_unclosed,
        unmatched_closing,
        truncated,
        terminated: terminator.is_some(),
        hit_rbrace: terminator.is_some_and(|token| token.kind == TokenKind::RBrace),
    }
}

pub(super) fn is_named_member(interface: bool, header: &[Token]) -> bool {
    header[0].kind == TokenKind::Ident
        && if interface {
            header
                .get(1)
                .is_some_and(|token| token.kind == TokenKind::LParen)
        } else {
            header.get(1).is_some_and(|token| {
                !matches!(token.kind, TokenKind::Period | TokenKind::String)
                    && (token.kind != TokenKind::LBrack || header.len() > 2)
            })
        }
}

pub(super) fn walk(
    source: &str,
    offset: usize,
    path: &str,
    depth: usize,
    visit: &mut impl FnMut(AggregateMember, bool),
) {
    let mut sink = Sink {
        remaining: 4096,
        name_bytes: 256 * 1024,
        visit,
    };
    walk_inner(source, offset, path, depth, &mut sink);
}

pub(super) struct Sink<'a, F> {
    pub(super) remaining: usize,
    pub(super) name_bytes: usize,
    pub(super) visit: &'a mut F,
}

impl<F: FnMut(AggregateMember, bool)> Sink<'_, F> {
    fn emit(
        &mut self,
        name: String,
        kind: MemberKind,
        selection: Range<usize>,
        annotation: Range<usize>,
        container: usize,
        direct: bool,
    ) {
        if self.remaining == 0 || name.len() > self.name_bytes {
            self.remaining = 0;
            return;
        }
        self.remaining -= 1;
        self.name_bytes -= name.len();
        (self.visit)(
            AggregateMember {
                symbol: MemberName {
                    name: name.into(),
                    kind,
                },
                selection,
                annotation,
                container,
            },
            direct,
        );
    }
}

fn walk_inner(
    source: &str,
    offset: usize,
    path: &str,
    depth: usize,
    visit: &mut Sink<'_, impl FnMut(AggregateMember, bool)>,
) {
    if visit.remaining == 0 || depth >= 64 || path.len() > 16 * 1024 {
        return;
    }
    let Some((interface, mut tokens)) = open_aggregate(source, offset) else {
        return;
    };
    let mut header = Vec::new();
    loop {
        if visit.remaining == 0 {
            return;
        }
        let scan = read_member_header(&mut tokens, &mut header);
        if scan.truncated {
            return;
        }
        if !header.is_empty() {
            field(
                source,
                offset,
                path,
                depth,
                interface,
                (&header, scan.end),
                visit,
            );
        }
        if !scan.terminated || scan.hit_rbrace {
            break;
        }
    }
}

pub(super) fn field(
    source: &str,
    offset: usize,
    path: &str,
    depth: usize,
    interface: bool,
    (header, end): (&[Token], usize),
    visit: &mut Sink<'_, impl FnMut(AggregateMember, bool)>,
) {
    let first = &header[0];
    let named = is_named_member(interface, header);
    if named {
        let mut names = 1;
        while header
            .get(names)
            .is_some_and(|token| token.kind == TokenKind::Comma)
            && header
                .get(names + 1)
                .is_some_and(|token| token.kind == TokenKind::Ident)
        {
            names += 2;
        }
        let Some(annotation) = header.get(names) else {
            return;
        };
        for token in header[..names].iter().step_by(2) {
            if visit.remaining == 0 {
                break;
            }
            let name = qualify(
                path,
                &source[offset + token.span.start..offset + token.span.end],
            );
            if name.len() > 16 * 1024 {
                continue;
            }
            visit.emit(
                name.clone(),
                if interface {
                    MemberKind::Method
                } else {
                    MemberKind::Field
                },
                offset + token.span.start..offset + token.span.end,
                if interface {
                    offset + token.span.end..offset + end
                } else {
                    offset + annotation.span.start
                        ..offset
                            + header
                                .last()
                                .filter(|token| token.kind == TokenKind::String)
                                .map_or(end, |token| token.span.start)
                },
                offset,
                depth == 0,
            );
            if !interface
                && let Some(ty) = header.get(names)
                && matches!(ty.kind, TokenKind::Struct | TokenKind::Interface)
            {
                walk_inner(source, offset + ty.span.start, &name, depth + 1, visit);
            }
        }
    } else {
        let type_end = header
            .last()
            .filter(|token| token.kind == TokenKind::String)
            .map_or(end, |token| token.span.start);
        let text = &source[offset + first.span.start..offset + type_end];
        let name = if first.kind == TokenKind::Ident
            && header
                .get(1)
                .is_some_and(|token| token.kind == TokenKind::Period)
            && header
                .get(2)
                .is_some_and(|token| token.kind == TokenKind::Ident)
            && (header.len() == 3 || header.len() == 4 && header[3].kind == TokenKind::String)
        {
            let token = &header[2];
            source[offset + token.span.start..offset + token.span.end].to_owned()
        } else {
            let Some(name) = type_name(text) else {
                return;
            };
            name
        };
        let name = qualify(path, &name);
        if name.len() <= 16 * 1024 {
            visit.emit(
                name,
                if interface {
                    MemberKind::Interface
                } else {
                    MemberKind::Field
                },
                offset + first.span.start..offset + end,
                offset + first.span.start..offset + type_end,
                offset,
                false,
            );
        }
    }
}

fn qualify(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_owned()
    } else {
        format!("{path}.{name}")
    }
}

fn type_name(source: &str) -> Option<String> {
    let mut text = String::new();
    for token in Lexer::new(source).filter(|token| token.kind != TokenKind::Semicolon) {
        if text.len() + token.span.len() + 3 > 16 * 1024 {
            return None;
        }
        if token.kind == TokenKind::Or {
            text.push_str(" | ");
        } else {
            text.push_str(&source[token.span]);
            if token.kind == TokenKind::Comma {
                text.push(' ');
            }
        }
    }
    Some(text)
}

fn opening(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::LParen | TokenKind::LBrack | TokenKind::LBrace
    )
}

fn group(tokens: &mut Peekable<Lexer<'_>>, first: &Token) -> (usize, bool) {
    let mut depth = 1;
    let mut end = first.span.end;
    for token in tokens.by_ref() {
        end = token.span.end;
        if opening(token.kind) {
            depth += 1;
        } else if matches!(
            token.kind,
            TokenKind::RParen | TokenKind::RBrack | TokenKind::RBrace
        ) {
            depth -= 1;
            if depth == 0 {
                return (end, true);
            }
        }
    }
    (end, false)
}
