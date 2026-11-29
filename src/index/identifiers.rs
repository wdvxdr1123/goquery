//! Compact negative filter for identifier candidates, never a reference identity.
use crate::bloom::{BloomFilter, Fingerprint};
#[cfg(test)]
use crate::syntax::{Lexer, TokenKind};

/// Three probes into 2,048 bits; source text and token lists are not retained.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct IdentifierFilter(BloomFilter);

impl IdentifierFilter {
    #[inline]
    pub(crate) fn insert(&mut self, bytes: &[u8]) {
        self.0.insert(bytes);
    }

    #[cfg(test)]
    pub(crate) fn from_source(source: &str) -> Self {
        let mut filter = Self::default();
        for token in Lexer::new(source) {
            if token.kind == TokenKind::Ident {
                filter.0.insert(source[token.span].as_bytes());
            }
        }
        filter
    }

    pub(crate) fn may_contain_fingerprint(&self, fingerprint: Fingerprint) -> bool {
        self.0.may_contain_fingerprint(fingerprint)
    }
}
