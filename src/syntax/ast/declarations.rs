use std::borrow::Borrow;
use std::fmt;
use std::ops::{Deref, Range};

/// Immutable heap string without spare capacity (16 bytes on 64-bit, with non-null niche).
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct CompactStr(Box<str>);

impl CompactStr {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Deref for CompactStr {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for CompactStr {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for CompactStr {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CompactStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl serde::Serialize for CompactStr {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl From<&str> for CompactStr {
    fn from(value: &str) -> Self {
        Self(value.into())
    }
}

impl From<String> for CompactStr {
    fn from(value: String) -> Self {
        Self(value.into_boxed_str())
    }
}

impl From<Box<str>> for CompactStr {
    fn from(value: Box<str>) -> Self {
        Self(value)
    }
}

impl From<CompactStr> for String {
    fn from(value: CompactStr) -> Self {
        value.0.into_string()
    }
}

impl PartialEq<str> for CompactStr {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for CompactStr {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for CompactStr {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<CompactStr> for str {
    fn eq(&self, other: &CompactStr) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<CompactStr> for &str {
    fn eq(&self, other: &CompactStr) -> bool {
        *self == other.as_str()
    }
}

impl PartialEq<CompactStr> for String {
    fn eq(&self, other: &CompactStr) -> bool {
        self.as_str() == other.as_str()
    }
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<CompactStr>() == 16);
    assert!(std::mem::size_of::<Option<CompactStr>>() == 16);
};

/// Go declaration categories, independent of editor protocol numeric values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolKind {
    Type,
    Constant,
    Variable,
    Function,
    Method,
}

/// Written underlying-constructor category of a named type declaration. Only a
/// declaration-header fact: `Named`/`Unknown` never prove a negative relation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TypeConstructor {
    Unknown,
    Named,
    Struct,
    Interface,
    Map,
    Chan,
    Func,
    Pointer,
    Array,
    Slice,
}

/// Compact parameter/result arity for a function or method declaration.
/// Stored as `Option<SignatureArity>` (3 bytes via `bool` niche, align 1),
/// fitting inside existing trailing padding of `Symbol<(), [u32; 2]>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::syntax) struct SignatureArity {
    pub(in crate::syntax) params: u8,
    pub(in crate::syntax) results: u8,
    pub(in crate::syntax) variadic: bool,
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Symbol<Span = Range<usize>, Body = Option<Range<usize>>> {
    pub name: CompactStr,
    pub kind: SymbolKind,
    /// Declaration-header facts, extracted once with the syntax stub.
    pub generic: bool,
    pub alias: bool,
    pub leaf: bool,
    pub constructor: TypeConstructor,
    pub(in crate::syntax) signature_arity: Option<SignatureArity>,
    pub selection: Span,
    pub range: Span,
    pub receiver: Option<Box<str>>,
    /// Opaque body span; consumers can parse this region on demand.
    pub body: Body,
    pub type_info: Option<Box<TypeInfo>>,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<SignatureArity>() == 3);
    assert!(std::mem::size_of::<Option<SignatureArity>>() == 3);
    assert!(std::mem::size_of::<Symbol<(), [u32; 2]>>() <= 56);
};

impl<Span, Body> Symbol<Span, Body> {
    /// Returns `(parameters, results, variadic)` for a syntactically valid
    /// method declaration whose header fits the stub budget and counts fit in
    /// `u8`, or `None` for non-methods, malformed signatures, or overflow.
    pub fn signature_arity(&self) -> Option<(usize, usize, bool)> {
        let arity = self.signature_arity?;
        Some((
            usize::from(arity.params),
            usize::from(arity.results),
            arity.variadic,
        ))
    }

    /// Indexed declarations keep positions separately and can elide these
    /// syntax spans without duplicating the shared declaration metadata.
    pub(crate) fn map_spans<Mapped, MappedBody>(
        self,
        mut map: impl FnMut(Span) -> Mapped,
        map_body: impl FnOnce(Body) -> MappedBody,
    ) -> Symbol<Mapped, MappedBody> {
        Symbol {
            name: self.name,
            kind: self.kind,
            generic: self.generic,
            alias: self.alias,
            leaf: self.leaf,
            constructor: self.constructor,
            signature_arity: self.signature_arity,
            selection: map(self.selection),
            range: map(self.range),
            receiver: self.receiver,
            body: map_body(self.body),
            type_info: self.type_info,
        }
    }
}

/// Declaration metadata only; aggregate members are not retained as syntax trees.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct TypeInfo {
    /// End of the declaration parameter list relative to its name end.
    /// u16::MAX means unavailable within the 16 KiB header budget.
    pub parameter_end: u16,
    pub constructor: TypeConstructor,
    /// Conservative proof for metadata-only negative embedding searches.
    /// False means the inventory may omit opaque or bounded member syntax.
    pub embeddings_complete: bool,
    /// 64-bit method-name bitmask of proven direct explicit methods declared on
    /// an interface body (`Ident (` at top level of a closed `interface { ... }`).
    /// Always 0 for non-interface types and unclosed interfaces; used strictly as
    /// a sound necessary-condition negative filter.
    pub direct_methods_mask: u64,
    /// Named alias or defined underlying type, without a retained type tree.
    pub target: Option<TypeTarget>,
    /// Shallow named embeddings; search entries add no edges or substitutions.
    pub embedded: Box<[CompactStr]>,
    /// Explicit member names that can shadow promoted selectors.
    pub members: Box<[CompactStr]>,
    /// Additional search names. These do not assert selector/type relationships.
    pub search_members: Box<[MemberName]>,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<TypeInfo>() <= 88);

impl TypeInfo {
    pub fn is_interface(&self) -> bool {
        self.constructor == TypeConstructor::Interface
    }

    /// Single-bit 64-bit mask for one Go method name, modeled after
    /// `gopls/internal/cache/methodsets`. Used strictly as a sound
    /// necessary-condition negative filter; positive hits still require exact
    /// semantic verification.
    pub fn method_name_bit(name: &str) -> u64 {
        let mut hash = 0xcbf29ce484222325u64;
        for &byte in name.as_bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
        // SplitMix64 avalanche spreads short Go method names evenly across 0..64.
        hash ^= hash >> 30;
        hash = hash.wrapping_mul(0xbf58476d1ce4e5b9);
        hash ^= hash >> 27;
        hash = hash.wrapping_mul(0x94d049bb133111eb);
        hash ^= hash >> 31;
        1u64 << (hash & 63)
    }
}

/// Compact named type indirection. Generic arguments remain syntax spellings.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct TypeTarget {
    /// RHS token offset relative to the declaration name's end. Trivia is not
    /// retained, and this offset asserts no semantic target relationship.
    pub body_start: u32,
    /// Target spelling, bounded to 16 KiB.
    pub name: CompactStr,
    pub alias: bool,
    pub generic: bool,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<TypeTarget>() <= 24);

/// Aggregate member categories, independent of protocol numeric values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MemberKind {
    Field,
    Method,
    Interface,
}

/// Compact search metadata without source positions or a syntax tree.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct MemberName {
    pub name: CompactStr,
    pub kind: MemberKind,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<MemberName>() <= 24);

/// Query-local member name and source selection, relative to the type expression.
#[derive(Debug)]
#[non_exhaustive]
pub struct AggregateMember {
    pub symbol: MemberName,
    pub selection: Range<usize>,
    /// Field type or interface method parameter/result signature.
    pub annotation: Range<usize>,
    /// Start of the containing struct/interface type expression.
    pub container: usize,
}
/// The local name written by an import specification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportName {
    /// No written name; package resolution supplies the declared package name.
    Package,
    Alias(CompactStr),
    Dot,
    Blank,
}

/// An import retains its written name; implicit names belong to package resolution.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Import {
    pub name: ImportName,
    /// Decoded UTF-8 import path.
    pub path: CompactStr,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Import>() <= 40);

impl Import {
    /// Explicit source-level name, including `.` and `_`; `None` means no alias.
    pub fn explicit_name(&self) -> Option<&str> {
        match &self.name {
            ImportName::Package => None,
            ImportName::Alias(name) => Some(name),
            ImportName::Dot => Some("."),
            ImportName::Blank => Some("_"),
        }
    }

    pub fn is_dot(&self) -> bool {
        self.name == ImportName::Dot
    }

    pub fn is_blank(&self) -> bool {
        self.name == ImportName::Blank
    }
}

#[derive(Default)]
#[non_exhaustive]
pub struct Stub {
    pub package: String,
    pub imports: Vec<Import>,
    pub symbols: Vec<Symbol>,
    /// Sparse source-only context for grouped constant inheritance and iota.
    pub constant_groups: Vec<Range<usize>>,
}
