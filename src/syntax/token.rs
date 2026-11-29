//! Go lexical vocabulary, named after go/token using Rust casing.
use std::ops::Range;

/// Each reserved word and operator has a distinct lexical identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TokenKind {
    Illegal,
    Eof,
    Comment,
    Ident,
    Int,
    Float,
    Imag,
    Char,
    String,
    Add,
    Sub,
    Mul,
    Quo,
    Rem,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    AndNot,
    AddAssign,
    SubAssign,
    MulAssign,
    QuoAssign,
    RemAssign,
    AndAssign,
    OrAssign,
    XorAssign,
    ShlAssign,
    ShrAssign,
    AndNotAssign,
    Land,
    Lor,
    Arrow,
    Inc,
    Dec,
    Eql,
    Lss,
    Gtr,
    Assign,
    Not,
    Neq,
    Leq,
    Geq,
    Define,
    Ellipsis,
    LParen,
    LBrack,
    LBrace,
    Comma,
    Period,
    RParen,
    RBrack,
    RBrace,
    Semicolon,
    Colon,
    Tilde,
    Break,
    Case,
    Chan,
    Const,
    Continue,
    Default,
    Defer,
    Else,
    Fallthrough,
    For,
    Func,
    Go,
    Goto,
    If,
    Import,
    Interface,
    Map,
    Package,
    Range,
    Return,
    Select,
    Struct,
    Switch,
    Type,
    Var,
}
impl TokenKind {
    /// Go binary operator precedence; non-binary tokens return zero.
    pub const fn precedence(self) -> u8 {
        match self {
            Self::Lor => 1,
            Self::Land => 2,
            Self::Eql | Self::Neq | Self::Lss | Self::Leq | Self::Gtr | Self::Geq => 3,
            Self::Add | Self::Sub | Self::Or | Self::Xor => 4,
            Self::Mul
            | Self::Quo
            | Self::Rem
            | Self::Shl
            | Self::Shr
            | Self::And
            | Self::AndNot => 5,
            _ => 0,
        }
    }
    /// Recognizes reserved words; predeclared names remain identifiers.
    pub fn from_keyword(text: &str) -> Option<Self> {
        Some(match text {
            "break" => Self::Break,
            "case" => Self::Case,
            "chan" => Self::Chan,
            "const" => Self::Const,
            "continue" => Self::Continue,
            "default" => Self::Default,
            "defer" => Self::Defer,
            "else" => Self::Else,
            "fallthrough" => Self::Fallthrough,
            "for" => Self::For,
            "func" => Self::Func,
            "go" => Self::Go,
            "goto" => Self::Goto,
            "if" => Self::If,
            "import" => Self::Import,
            "interface" => Self::Interface,
            "map" => Self::Map,
            "package" => Self::Package,
            "range" => Self::Range,
            "return" => Self::Return,
            "select" => Self::Select,
            "struct" => Self::Struct,
            "switch" => Self::Switch,
            "type" => Self::Type,
            "var" => Self::Var,
            _ => return None,
        })
    }
    /// Recognizes the longest operator/delimiter prefix and its byte length.
    pub fn from_symbol_prefix(text: &str) -> Option<(Self, usize)> {
        let bytes = text.as_bytes();
        let first = *bytes.first()?;
        let second = bytes.get(1).copied();
        let third = bytes.get(2).copied();
        Some(match first {
            b'(' => (TokenKind::LParen, 1),
            b')' => (TokenKind::RParen, 1),
            b'[' => (TokenKind::LBrack, 1),
            b']' => (TokenKind::RBrack, 1),
            b'{' => (TokenKind::LBrace, 1),
            b'}' => (TokenKind::RBrace, 1),
            b',' => (TokenKind::Comma, 1),
            b';' => (TokenKind::Semicolon, 1),
            b'~' => (TokenKind::Tilde, 1),
            b'.' => match (second, third) {
                (Some(b'.'), Some(b'.')) => (TokenKind::Ellipsis, 3),
                _ => (TokenKind::Period, 1),
            },
            b':' => match second {
                Some(b'=') => (TokenKind::Define, 2),
                _ => (TokenKind::Colon, 1),
            },
            b'=' => match second {
                Some(b'=') => (TokenKind::Eql, 2),
                _ => (TokenKind::Assign, 1),
            },
            b'!' => match second {
                Some(b'=') => (TokenKind::Neq, 2),
                _ => (TokenKind::Not, 1),
            },
            b'+' => match second {
                Some(b'=') => (TokenKind::AddAssign, 2),
                Some(b'+') => (TokenKind::Inc, 2),
                _ => (TokenKind::Add, 1),
            },
            b'-' => match second {
                Some(b'=') => (TokenKind::SubAssign, 2),
                Some(b'-') => (TokenKind::Dec, 2),
                _ => (TokenKind::Sub, 1),
            },
            b'*' => match second {
                Some(b'=') => (TokenKind::MulAssign, 2),
                _ => (TokenKind::Mul, 1),
            },
            b'/' => match second {
                Some(b'=') => (TokenKind::QuoAssign, 2),
                _ => (TokenKind::Quo, 1),
            },
            b'%' => match second {
                Some(b'=') => (TokenKind::RemAssign, 2),
                _ => (TokenKind::Rem, 1),
            },
            b'^' => match second {
                Some(b'=') => (TokenKind::XorAssign, 2),
                _ => (TokenKind::Xor, 1),
            },
            b'|' => match second {
                Some(b'=') => (TokenKind::OrAssign, 2),
                Some(b'|') => (TokenKind::Lor, 2),
                _ => (TokenKind::Or, 1),
            },
            b'&' => match (second, third) {
                (Some(b'^'), Some(b'=')) => (TokenKind::AndNotAssign, 3),
                (Some(b'^'), _) => (TokenKind::AndNot, 2),
                (Some(b'='), _) => (TokenKind::AndAssign, 2),
                (Some(b'&'), _) => (TokenKind::Land, 2),
                _ => (TokenKind::And, 1),
            },
            b'<' => match (second, third) {
                (Some(b'<'), Some(b'=')) => (TokenKind::ShlAssign, 3),
                (Some(b'<'), _) => (TokenKind::Shl, 2),
                (Some(b'-'), _) => (TokenKind::Arrow, 2),
                (Some(b'='), _) => (TokenKind::Leq, 2),
                _ => (TokenKind::Lss, 1),
            },
            b'>' => match (second, third) {
                (Some(b'>'), Some(b'=')) => (TokenKind::ShrAssign, 3),
                (Some(b'>'), _) => (TokenKind::Shr, 2),
                (Some(b'='), _) => (TokenKind::Geq, 2),
                _ => (TokenKind::Gtr, 1),
            },
            _ => return None,
        })
    }

    /// Fixed spelling, or none for source-backed literals and special tokens.
    pub const fn fixed_text(self) -> Option<&'static str> {
        Some(match self {
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Quo => "/",
            Self::Rem => "%",
            Self::And => "&",
            Self::Or => "|",
            Self::Xor => "^",
            Self::Shl => "<<",
            Self::Shr => ">>",
            Self::AndNot => "&^",
            Self::AddAssign => "+=",
            Self::SubAssign => "-=",
            Self::MulAssign => "*=",
            Self::QuoAssign => "/=",
            Self::RemAssign => "%=",
            Self::AndAssign => "&=",
            Self::OrAssign => "|=",
            Self::XorAssign => "^=",
            Self::ShlAssign => "<<=",
            Self::ShrAssign => ">>=",
            Self::AndNotAssign => "&^=",
            Self::Land => "&&",
            Self::Lor => "||",
            Self::Arrow => "<-",
            Self::Inc => "++",
            Self::Dec => "--",
            Self::Eql => "==",
            Self::Lss => "<",
            Self::Gtr => ">",
            Self::Assign => "=",
            Self::Not => "!",
            Self::Neq => "!=",
            Self::Leq => "<=",
            Self::Geq => ">=",
            Self::Define => ":=",
            Self::Ellipsis => "...",
            Self::LParen => "(",
            Self::LBrack => "[",
            Self::LBrace => "{",
            Self::Comma => ",",
            Self::Period => ".",
            Self::RParen => ")",
            Self::RBrack => "]",
            Self::RBrace => "}",
            Self::Semicolon => ";",
            Self::Colon => ":",
            Self::Tilde => "~",
            Self::Break => "break",
            Self::Case => "case",
            Self::Chan => "chan",
            Self::Const => "const",
            Self::Continue => "continue",
            Self::Default => "default",
            Self::Defer => "defer",
            Self::Else => "else",
            Self::Fallthrough => "fallthrough",
            Self::For => "for",
            Self::Func => "func",
            Self::Go => "go",
            Self::Goto => "goto",
            Self::If => "if",
            Self::Import => "import",
            Self::Interface => "interface",
            Self::Map => "map",
            Self::Package => "package",
            Self::Range => "range",
            Self::Return => "return",
            Self::Select => "select",
            Self::Struct => "struct",
            Self::Switch => "switch",
            Self::Type => "type",
            Self::Var => "var",
            _ => return None,
        })
    }
    /// Go automatic-semicolon rule for a preceding token.
    pub const fn can_end_statement(self) -> bool {
        matches!(
            self,
            Self::Ident
                | Self::Int
                | Self::Float
                | Self::Imag
                | Self::Char
                | Self::String
                | Self::RParen
                | Self::RBrack
                | Self::RBrace
                | Self::Break
                | Self::Continue
                | Self::Fallthrough
                | Self::Return
                | Self::Inc
                | Self::Dec
        )
    }
}
/// Source-backed token; inserted semicolons have empty byte spans.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Token {
    pub kind: TokenKind,
    pub span: Range<usize>,
    pub inserted: bool,
}
