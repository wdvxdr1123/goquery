//! Streaming Go tokens with byte spans and automatic semicolon insertion.
mod identifier;
mod number;
mod unicode;

pub use identifier::{is_exported_name, is_identifier_continue, is_identifier_start};

use crate::syntax::literal;
use crate::syntax::token::{Token, TokenKind};

#[derive(Clone)]
pub struct Lexer<'a> {
    source: &'a str,
    cursor: usize,
    insert_semicolon: bool,
    comments: bool,
    pending_semicolon: Option<usize>,
}

impl<'a> Lexer<'a> {
    pub fn new(source: &'a str) -> Self {
        Self {
            source,
            cursor: 0,
            insert_semicolon: false,
            comments: false,
            pending_semicolon: None,
        }
    }

    /// Include comments while preserving the normal token and semicolon stream.
    pub fn with_comments(source: &'a str) -> Self {
        Self {
            comments: true,
            ..Self::new(source)
        }
    }

    fn semicolon(&mut self, offset: usize) -> Token {
        self.insert_semicolon = false;
        Token {
            kind: TokenKind::Semicolon,
            span: offset..offset,
            inserted: true,
        }
    }

    fn advance(&mut self) -> Option<char> {
        let ch = self.source[self.cursor..].chars().next()?;
        self.cursor += ch.len_utf8();
        Some(ch)
    }

    fn scan_unicode_ident_tail(&mut self) {
        let bytes = self.source.as_bytes();
        while self.cursor < bytes.len() {
            let b = bytes[self.cursor];
            if b < 0x80 {
                if b.is_ascii_alphanumeric() || b == b'_' {
                    self.cursor += 1;
                    continue;
                }
                break;
            }
            let Some(next) = self.source[self.cursor..].chars().next() else {
                break;
            };
            if !is_identifier_continue(next) {
                break;
            }
            self.cursor += next.len_utf8();
        }
    }

    // Validate without allocating decoded text: a rune counts one source
    // character or escape, while strings allow any number of them.
    fn valid_literal(text: &str, quote: char) -> bool {
        let mut characters = text[1..text.len() - 1].chars();
        let mut count = 0;
        while let Some(character) = characters.next() {
            if matches!(character, '\0' | '\u{feff}') || (quote != '`' && character == '\n') {
                return false;
            }
            if quote != '`'
                && character == '\\'
                && literal::escape(&mut characters, quote).is_none()
            {
                return false;
            }
            count += 1;
        }
        quote != '\'' || count == 1
    }
}

impl Iterator for Lexer<'_> {
    type Item = Token;

    fn next(&mut self) -> Option<Token> {
        if let Some(offset) = self.pending_semicolon.take() {
            return Some(self.semicolon(offset));
        }
        let bytes = self.source.as_bytes();
        loop {
            let start = self.cursor;
            if start >= bytes.len() {
                return self.insert_semicolon.then(|| self.semicolon(start));
            }
            let b = bytes[start];
            match b {
                b' ' | b'\t' | b'\r' => {
                    self.cursor += 1;
                    while self.cursor < bytes.len()
                        && matches!(bytes[self.cursor], b' ' | b'\t' | b'\r')
                    {
                        self.cursor += 1;
                    }
                    continue;
                }
                b'\n' => {
                    self.cursor += 1;
                    if self.insert_semicolon {
                        return Some(self.semicolon(start));
                    }
                    continue;
                }
                0xEF if start == 0 && bytes.starts_with(&[0xEF, 0xBB, 0xBF]) => {
                    self.cursor += 3;
                    continue;
                }
                b'/' if bytes.get(start + 1) == Some(&b'/') => {
                    let rest = &self.source[start..];
                    self.cursor += rest.find('\n').unwrap_or(rest.len());
                    if self.comments {
                        return Some(Token {
                            kind: TokenKind::Comment,
                            span: start..self.cursor,
                            inserted: false,
                        });
                    }
                    continue;
                }
                b'/' if bytes.get(start + 1) == Some(&b'*') => {
                    let rest = &self.source[start..];
                    let comment = &rest[2..];
                    if let Some(end) = comment.find("*/") {
                        let length = end + 4;
                        self.cursor += length;
                        if self.comments {
                            if self.insert_semicolon {
                                self.pending_semicolon =
                                    rest[..length].find('\n').map(|offset| start + offset);
                            }
                            return Some(Token {
                                kind: TokenKind::Comment,
                                span: start..self.cursor,
                                inserted: false,
                            });
                        }
                        if self.insert_semicolon
                            && let Some(newline) = rest[..length].find('\n')
                        {
                            return Some(self.semicolon(start + newline));
                        }
                        continue;
                    }
                    self.cursor = self.source.len();
                    self.insert_semicolon = false;
                    return Some(Token {
                        kind: TokenKind::Illegal,
                        span: start..self.cursor,
                        inserted: false,
                    });
                }
                _ => break,
            }
        }
        let start = self.cursor;
        let b = bytes[start];
        let kind = if b.is_ascii_alphabetic() || b == b'_' {
            self.cursor = start + 1;
            while self.cursor < bytes.len() {
                let next = bytes[self.cursor];
                if next.is_ascii_alphanumeric() || next == b'_' {
                    self.cursor += 1;
                } else if next >= 0x80 {
                    self.scan_unicode_ident_tail();
                    break;
                } else {
                    break;
                }
            }
            TokenKind::from_keyword(&self.source[start..self.cursor]).unwrap_or(TokenKind::Ident)
        } else if b.is_ascii_digit()
            || (b == b'.' && bytes.get(start + 1).is_some_and(u8::is_ascii_digit))
        {
            self.number()
        } else if b == b'"' {
            self.cursor = start + 1;
            let mut terminated = false;
            let mut needs_validate = false;
            while self.cursor < bytes.len() {
                let c = bytes[self.cursor];
                self.cursor += 1;
                if c == b'"' {
                    terminated = true;
                    break;
                }
                if c == b'\\' {
                    needs_validate = true;
                    if self.cursor < bytes.len() {
                        if bytes[self.cursor] < 0x80 {
                            self.cursor += 1;
                        } else {
                            self.advance();
                        }
                    }
                } else if c == b'\n' {
                    break;
                } else if c == 0 || c >= 0x80 {
                    needs_validate = true;
                }
            }
            if terminated
                && (!needs_validate || Self::valid_literal(&self.source[start..self.cursor], '"'))
            {
                TokenKind::String
            } else {
                TokenKind::Illegal
            }
        } else if b == b'`' {
            if let Some(rel) = self.source[start + 1..].find('`') {
                self.cursor = start + 1 + rel + 1;
                let body = &self.source[start + 1..self.cursor - 1];
                let valid = if body.is_ascii() {
                    !body.as_bytes().contains(&0)
                } else {
                    !body.as_bytes().contains(&0) && !body.contains('\u{feff}')
                };
                if valid {
                    TokenKind::String
                } else {
                    TokenKind::Illegal
                }
            } else {
                self.cursor = self.source.len();
                TokenKind::Illegal
            }
        } else if b == b'\'' {
            self.cursor = start + 1;
            let mut terminated = false;
            while let Some(next) = self.advance() {
                if next == '\'' {
                    terminated = true;
                    break;
                }
                if next == '\\' {
                    self.advance();
                } else if next == '\n' {
                    break;
                }
            }
            if terminated && Self::valid_literal(&self.source[start..self.cursor], '\'') {
                TokenKind::Char
            } else {
                TokenKind::Illegal
            }
        } else if b >= 0x80 {
            let ch = self.advance()?;
            if is_identifier_start(ch) {
                self.scan_unicode_ident_tail();
                TokenKind::from_keyword(&self.source[start..self.cursor])
                    .unwrap_or(TokenKind::Ident)
            } else {
                TokenKind::Illegal
            }
        } else if let Some((symbol, length)) = TokenKind::from_symbol_prefix(&self.source[start..])
        {
            self.cursor = start + length;
            symbol
        } else {
            self.cursor = start + 1;
            TokenKind::Illegal
        };
        self.insert_semicolon = kind.can_end_statement();
        Some(Token {
            kind,
            span: start..self.cursor,
            inserted: false,
        })
    }
}
