//! gopls-style doc-link tokens inside comments.
//!
//! A `[Symbol]`, `[pkg.Symbol]` or `[Type.Member]` link that resolves to a
//! package-scope object, imported object, field or method of a named type is
//! emitted as object tokens separated by comment tokens. Everything else stays
//! a plain comment token, matching `tokenVisitor.comment`.
//!
//! Lookup of doc-link names in package scope and imports.
//!
//! Mirrors `tokenVisitor.comment`'s `lookupObjects`: an optional import
//! qualifier, then either a package-scope name or `Type.Member`. Unresolved links stay comments. Bare non-exported names also stay comments;
//! members of a named package type follow native package visibility.
use crate::analysis::query::documentation::{DocLinkKind, DocLinkTarget};
use crate::analysis::sema::{MethodOrigin, SemanticObject};
use crate::syntax::TypeConstructor;
use std::ops::Range;

use super::SemanticTokenKind;

const COMMENT: SemanticTokenKind = SemanticTokenKind::Comment;

pub(super) fn emit<'a>(
    source: &str,
    span: Range<usize>,
    mut resolve_link: impl FnMut(&str) -> Vec<DocLinkTarget<'a>>,
    mut push: impl FnMut(Range<usize>, SemanticTokenKind, u64),
) {
    let text = &source[span.clone()];
    // A known `//go:directive` highlights the directive name as a namespace.
    if emit_godirective(text, span.start, &mut push) {
        return;
    }
    // Plain comments without bracket references keep a single token.
    if !text.contains('[') {
        push(span, COMMENT, 0);
        return;
    }
    let mut emitted = false;
    let mut offset = span.start;
    for line in text.split('\n') {
        let line_end = offset + line.len();
        split_line(line, offset, line_end, &mut resolve_link, &mut |s, k, m| {
            emitted = true;
            push(s, k, m);
        });
        offset = line_end + 1;
    }
    if !emitted {
        push(span, COMMENT, 0);
    }
}

/// Known compiler/build directives from gopls' `godirectives` list.
const GODIRECTIVES: [&str; 9] = [
    "noescape",
    "uintptrescapes",
    "noinline",
    "norace",
    "nosplit",
    "linkname",
    "build",
    "binary-only-package",
    "embed",
];

fn emit_godirective(
    text: &str,
    start: usize,
    push: &mut impl FnMut(Range<usize>, SemanticTokenKind, u64),
) -> bool {
    let Some(rest) = text.strip_prefix("//go:") else {
        return false;
    };
    let directive = rest.split(' ').next().unwrap_or(rest);
    if !GODIRECTIVES.contains(&directive) {
        return false;
    }
    // `//go:directive`: the leading `//` stays comment, `go:directive` is a
    // namespace token, and the remaining arguments are comment text.
    let namespace_start = start + 2;
    let namespace_end = namespace_start + 3 + directive.len();
    push(start..namespace_start, COMMENT, 0);
    push(
        namespace_start..namespace_end,
        SemanticTokenKind::Namespace,
        0,
    );
    if text.as_bytes().get(namespace_end - start) == Some(&b' ')
        && namespace_end < start + text.len()
    {
        push(namespace_end + 1..start + text.len(), COMMENT, 0);
    }
    true
}

fn split_line<'a>(
    line: &str,
    base: usize,
    line_end: usize,
    resolve_link: &mut impl FnMut(&str) -> Vec<DocLinkTarget<'a>>,
    push: &mut impl FnMut(Range<usize>, SemanticTokenKind, u64),
) {
    let bytes = line.as_bytes();
    let mut last = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'[' {
            index += 1;
            continue;
        }
        let Some((name_start, name_end)) = link_name(bytes, index) else {
            index += 1;
            continue;
        };
        let targets = resolve_link(&line[name_start..name_end]);
        if targets.is_empty() || targets.len() > 3 {
            index += 1;
            continue;
        }
        let mut objects = [(0usize, COMMENT, 0u64); 3];
        let mut count = 0usize;
        let mut ok = true;
        for target in targets {
            let Some((kind, modifiers)) = (match target.kind {
                DocLinkKind::Namespace => Some((SemanticTokenKind::Namespace, 0)),
                DocLinkKind::Symbol(sym) => Some(style(sym)),
                DocLinkKind::Member(member) => member_style(member),
            }) else {
                ok = false;
                break;
            };
            objects[count] = (target.name.len(), kind, modifiers);
            count += 1;
        }
        if !ok {
            index += 1;
            continue;
        }
        if last < name_start {
            push(base + last..base + name_start, COMMENT, 0);
        }
        let mut cursor = name_start;
        for (position, &(length, kind, modifiers)) in objects[..count].iter().enumerate() {
            if position > 0 {
                push(base + cursor..base + cursor + 1, COMMENT, 0);
                cursor += 1;
            }
            push(base + cursor..base + cursor + length, kind, modifiers);
            cursor += length;
        }
        // gopls resumes the trailing comment at the end of the link name, so
        // the closing `]` stays inside the comment token.
        last = name_end;
        index = name_end;
    }
    if last < line.len() {
        push(base + last..line_end, COMMENT, 0);
    }
}

/// Parses `[*?name(.name){0,2}]` starting at `bracket`; returns the name range.
fn link_name(bytes: &[u8], bracket: usize) -> Option<(usize, usize)> {
    let mut index = bracket + 1;
    if bytes.get(index) == Some(&b'*') {
        index += 1;
    }
    let start = index;
    let mut components = 0usize;
    loop {
        let first = *bytes.get(index)?;
        if !(first.is_ascii_alphabetic() || first == b'_' || first >= 0x80) {
            return None;
        }
        index += 1;
        while matches!(
            bytes.get(index),
            Some(byte) if byte.is_ascii_alphanumeric() || *byte == b'_' || *byte >= 0x80
        ) {
            index += 1;
        }
        components += 1;
        if bytes.get(index) == Some(&b'.') && components < 3 {
            index += 1;
            continue;
        }
        break;
    }
    (bytes.get(index) == Some(&b']')).then_some((start, index))
}

fn member_style(member: SemanticObject<'_>) -> Option<(SemanticTokenKind, u64)> {
    use super::modifiers::SIGNATURE;
    match member {
        SemanticObject::Method(MethodOrigin::Concrete(decl)) => Some(style(decl.symbol)),
        SemanticObject::Method(MethodOrigin::Interface(_)) => {
            Some((SemanticTokenKind::Method, SIGNATURE))
        }
        SemanticObject::Field(_) => Some((SemanticTokenKind::Property, 0)),
        _ => None,
    }
}

/// Maps a Go declaration symbol to its semantic token type and modifiers.
pub(super) fn style(symbol: &crate::index::IndexedSymbol) -> (SemanticTokenKind, u64) {
    use super::modifiers::{READONLY, SIGNATURE, STATIC};
    let mut modifiers = 0u64;
    let kind = if symbol.is_type() {
        modifiers |= constructor_modifiers(&symbol.constructor);
        SemanticTokenKind::Type
    } else if symbol.is_const() {
        modifiers |= READONLY;
        SemanticTokenKind::Variable
    } else if symbol.is_var() {
        modifiers |= STATIC;
        SemanticTokenKind::Variable
    } else if symbol.is_function() {
        modifiers |= SIGNATURE;
        SemanticTokenKind::Function
    } else if symbol.is_method() {
        modifiers |= SIGNATURE;
        SemanticTokenKind::Method
    } else {
        SemanticTokenKind::Variable
    };
    (kind, modifiers)
}

fn constructor_modifiers(constructor: &TypeConstructor) -> u64 {
    use super::modifiers::{ARRAY, CHAN, INTERFACE, MAP, POINTER, SIGNATURE, SLICE, STRUCT};
    match constructor {
        TypeConstructor::Struct => STRUCT,
        TypeConstructor::Interface => INTERFACE,
        TypeConstructor::Map => MAP,
        TypeConstructor::Chan => CHAN,
        TypeConstructor::Func => SIGNATURE,
        TypeConstructor::Pointer => POINTER,
        TypeConstructor::Array => ARRAY,
        TypeConstructor::Slice => SLICE,
        TypeConstructor::Named | TypeConstructor::Unknown => 0,
    }
}
