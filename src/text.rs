use serde_json::Value;
use std::borrow::Cow;
use tower_lsp::lsp_types::{Position, Range};

/// Computes UTF-8 byte offsets for the start of each line in `source`.
pub(crate) fn compute_line_starts(source: &str) -> Vec<usize> {
    let mut lines = vec![0];
    lines.extend(source.match_indices('\n').map(|(offset, _)| offset + 1));
    lines
}

/// Query-local line starts. Closed-file indexes retain only compact positions.
#[derive(Clone)]
pub struct SourceMap<'source> {
    source: &'source str,
    lines: Cow<'source, [usize]>,
}

impl<'source> SourceMap<'source> {
    pub fn new(source: &'source str) -> Self {
        Self {
            source,
            lines: Cow::Owned(compute_line_starts(source)),
        }
    }

    pub(crate) fn borrowed(source: &'source str, lines: &'source [usize]) -> Self {
        Self {
            source,
            lines: Cow::Borrowed(lines),
        }
    }

    pub(crate) fn lines(&self) -> &[usize] {
        &self.lines
    }

    pub fn position(&self, offset: usize) -> Position {
        let line = self.lines.partition_point(|start| *start <= offset) - 1;
        let slice = &self.source[self.lines[line]..offset];
        let character = if slice.is_ascii() {
            slice.len()
        } else {
            slice.encode_utf16().count()
        };
        Position {
            line: line as u32,
            character: character as u32,
        }
    }

    pub fn range(&self, start: usize, end: usize) -> Range {
        Range {
            start: self.position(start),
            end: self.position(end),
        }
    }

    /// Converts a UTF-16 position using this snapshot's line table.
    pub fn offset(&self, position: Position) -> Option<usize> {
        let start = *self.lines.get(position.line as usize)?;
        utf16_offset(self.source, start, u64::from(position.character))
    }
}

pub fn offset(source: &str, pos: &Value) -> Option<usize> {
    let line = pos["line"].as_u64()? as usize;
    let column = pos["character"].as_u64()?;
    let mut start = 0;
    for _ in 0..line {
        start += source.get(start..)?.find('\n')? + 1;
    }
    utf16_offset(source, start, column)
}

fn utf16_offset(source: &str, start: usize, column: u64) -> Option<usize> {
    let rest = source.get(start..)?;
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if i as u64 == column {
            return Some(start + i);
        }
        let b = bytes[i];
        if b == b'\n' {
            return None;
        }
        if b >= 0x80 {
            let mut utf16 = i as u64;
            for (byte, ch) in rest[i..].char_indices() {
                if utf16 == column {
                    return Some(start + i + byte);
                }
                if ch == '\n' {
                    return None;
                }
                utf16 += ch.len_utf16() as u64;
                if utf16 > column {
                    return None;
                }
            }
            return (utf16 == column).then_some(source.len());
        }
        i += 1;
    }
    (i as u64 == column).then_some(source.len())
}
