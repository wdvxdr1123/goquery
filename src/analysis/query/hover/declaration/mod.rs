//! Bounded syntax-based declaration presentation; literal bytes are never tokens
//! to rewrite. Multiline source layout and attached comments remain source-owned.
use crate::analysis::budget::{MAX_BYTES, MAX_DEPTH, MAX_NODES};
use crate::syntax::{
    FormatOptions, Lexer, TokenKind, format_type_params, format_type_syntax, parse_type,
    parse_type_parameters,
};
use std::borrow::Cow;
/// Preserve source layout and attached comments without interpreting literal lines.
fn attached_comments(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "");
    let lines: Vec<&str> = text.split('\n').collect();
    let mut output: Vec<&str> = Vec::with_capacity(lines.len());
    let mut index = 0usize;
    let mut offset = 0usize;
    let offsets: Vec<_> = lines
        .iter()
        .map(|line| {
            let start = offset;
            offset += line.len() + 1;
            start
        })
        .collect();
    let mut literals = Lexer::new(&text)
        .filter(|token| matches!(token.kind, TokenKind::String | TokenKind::Char))
        .peekable();
    while index < lines.len() {
        let offset = offsets[index];
        while literals
            .peek()
            .is_some_and(|token| token.span.end <= offset)
        {
            literals.next();
        }
        if literals
            .peek()
            .is_some_and(|token| token.span.start < offset && offset < token.span.end)
        {
            output.push(lines[index]);
            index += 1;
            continue;
        }
        let trimmed = lines[index].trim_start();
        if trimmed.starts_with("//") {
            let mut end = index;
            while end < lines.len() && lines[end].trim_start().starts_with("//") {
                end += 1;
            }
            if !comment_attached(&lines, end) {
                index = end;
                detached_comment_gap(&mut output, &lines[end..]);
                while index < lines.len() && lines[index].trim().is_empty() {
                    index += 1;
                }
                continue;
            }
            output.extend_from_slice(&lines[index..end]);
            index = end;
            continue;
        }
        if trimmed.starts_with("/*") {
            let mut end = index;
            while end < lines.len() {
                let closes = lines[end].contains("*/");
                end += 1;
                if closes {
                    break;
                }
            }
            if !comment_attached(&lines, end) {
                index = end;
                detached_comment_gap(&mut output, &lines[end..]);
                while index < lines.len() && lines[index].trim().is_empty() {
                    index += 1;
                }
                continue;
            }
            output.extend_from_slice(&lines[index..end]);
            index = end;
            continue;
        }
        output.push(lines[index]);
        index += 1;
    }
    output.join("\n")
}

/// Maintain separation after omitting unattached comment groups.
fn detached_comment_gap(output: &mut Vec<&str>, remaining: &[&str]) {
    // Removing a trailing, unattached comment must not leave a phantom field
    // separator before the aggregate's closing brace (e.g. reflect.Value).
    if remaining
        .iter()
        .find(|line| !line.trim().is_empty())
        .is_some_and(|line| line.trim_start().starts_with('}'))
    {
        while output.last().is_some_and(|line| line.trim().is_empty()) {
            output.pop();
        }
    } else if output
        .last()
        .is_some_and(|line| !line.trim().is_empty() && !line.trim_end().ends_with('{'))
    {
        output.push("");
    }
}

/// A comment group is printed only when it documents the following node.
fn comment_attached(lines: &[&str], next: usize) -> bool {
    let Some(line) = lines.get(next) else {
        return false;
    };
    let trimmed = line.trim();
    !trimmed.is_empty() && !trimmed.starts_with('}')
}
pub(super) fn format_spec(text: &str) -> Cow<'_, str> {
    // Alias targets may be larger than the primary declaration admission cap.
    // Keep their source rather than allocating comment/line indexes for them.
    if text.len() > 256 * 1024 {
        return Cow::Borrowed(text);
    }
    let filtered = attached_comments(text);
    Cow::Owned(format_inline_spec(&filtered).unwrap_or(filtered))
}

fn format_inline_spec(text: &str) -> Option<String> {
    if text.len() > MAX_BYTES || !single_source_line(text) {
        return None;
    }
    let name = Lexer::new(text).next()?;
    if name.kind != TokenKind::Ident {
        return None;
    }
    let options = FormatOptions::go_printer()
        .with_byte_limit(MAX_BYTES * 4)
        .with_depth_limit(MAX_DEPTH)
        .with_step_limit(MAX_NODES);
    let mut prefix = text.get(name.span.clone())?.to_owned();
    let mut offset = name.span.end;
    if let Some(end) = crate::syntax::type_parameter_end(&text[offset..]) {
        let params_text = text.get(offset..offset + end)?;
        let signature = parse_type_parameters(params_text);
        if !signature.diagnostics().is_empty() {
            return None;
        }
        let rendered = format_type_params(params_text, &signature.type_parameters, options)?;
        if prefix.len().checked_add(rendered.len())? > MAX_BYTES * 4 {
            return None;
        }
        prefix.push_str(&rendered);
        offset += end;
    }
    let next = Lexer::new(&text[offset..]).next()?;
    if next.kind == TokenKind::Assign {
        prefix.push_str(" =");
        offset += next.span.end;
    }
    let next = Lexer::new(&text[offset..]).next()?;
    offset += next.span.start;
    let annotation = text.get(offset..)?;
    let parsed = parse_type(annotation);
    if !parsed.diagnostics().is_empty() {
        return None;
    }
    let rendered = format_type_syntax(annotation, &parsed, options)?;
    if prefix.len().checked_add(rendered.len() + 1)? > MAX_BYTES * 4 {
        return None;
    }
    prefix.push(' ');
    prefix.push_str(&rendered);
    Some(prefix)
}

/// Newlines inside raw literals are values, rather than layout gaps. Keeping
/// existing multiline declarations avoids discarding field-comment placement.
fn single_source_line(text: &str) -> bool {
    let mut end = 0;
    for token in Lexer::with_comments(text) {
        if token.kind == TokenKind::Comment && text[token.span.clone()].contains('\n') {
            return false;
        }
        if text
            .get(end..token.span.start)
            .is_none_or(|gap| gap.contains('\n'))
        {
            return false;
        }
        end = token.span.end;
    }
    !text[end..].contains('\n')
}
