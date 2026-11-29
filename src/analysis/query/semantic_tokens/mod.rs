//! Semantic token classification and type-shape modifiers backed by `Semantics`.
mod comments;
mod format;
mod lexical;
mod roles;

use crate::analysis::query::Context;
use crate::analysis::query::documentation::{self, DocLinkTarget};
use crate::analysis::sema::{
    DeclId, LocalDeclKind, LocalId, MethodOrigin, PackageView, RecordMask, RegionView,
    SemanticObject, SymbolOrigin, TypeForm, TypeInspector, TypeRef, TypeShape, VarKind,
    decl_object, imported_name_in as imported_name, is_builtin_function as builtin_function,
    is_builtin_type as builtin_type, is_builtin_universe as builtin,
};
use crate::fxhash::{FxHashMap, FxHashSet};
use crate::index::IndexedSymbol;
use crate::workspace::Workspace;
use roles::{CollectedTokens, Span, TokenLayout, TokenName, TokenRole, span_range};
use std::borrow::Cow;
use std::ops::Range;
use std::path::{Path, PathBuf};

const MAX_CACHED_DECL_SHAPES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SemanticTokenKind {
    Namespace,
    Type,
    Function,
    Method,
    Variable,
    Property,
    Parameter,
    Keyword,
    String,
    Number,
    Comment,
    Operator,
    TypeParameter,
}

impl SemanticTokenKind {
    pub(crate) const ALL: [Self; 13] = [
        Self::Namespace,
        Self::Type,
        Self::Function,
        Self::Method,
        Self::Variable,
        Self::Property,
        Self::Parameter,
        Self::Keyword,
        Self::String,
        Self::Number,
        Self::Comment,
        Self::Operator,
        Self::TypeParameter,
    ];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Namespace => "namespace",
            Self::Type => "type",
            Self::Function => "function",
            Self::Method => "method",
            Self::Variable => "variable",
            Self::Property => "property",
            Self::Parameter => "parameter",
            Self::Keyword => "keyword",
            Self::String => "string",
            Self::Number => "number",
            Self::Comment => "comment",
            Self::Operator => "operator",
            Self::TypeParameter => "typeParameter",
        }
    }
}

pub(crate) mod modifiers {
    pub(crate) const DEFINITION: u64 = 1 << 1;
    pub(crate) const READONLY: u64 = 1 << 2;
    pub(crate) const DEFAULT_LIBRARY: u64 = 1 << 3;
    pub(crate) const STATIC: u64 = 1 << 4;
    pub(crate) const SIGNATURE: u64 = 1 << 5;
    pub(crate) const NUMBER: u64 = 1 << 6;
    pub(crate) const BOOL: u64 = 1 << 7;
    pub(crate) const STRING: u64 = 1 << 8;
    pub(crate) const INTERFACE: u64 = 1 << 9;
    pub(crate) const STRUCT: u64 = 1 << 10;
    pub(crate) const POINTER: u64 = 1 << 11;
    pub(crate) const ARRAY: u64 = 1 << 12;
    pub(crate) const SLICE: u64 = 1 << 13;
    pub(crate) const MAP: u64 = 1 << 14;
    pub(crate) const CHAN: u64 = 1 << 15;
    pub(crate) const SHADOWING: u64 = 1 << 16;
    /// Non-standard modifier for printf format directives inside string literals.
    pub(crate) const FORMAT: u64 = 1 << 17;
}

pub(crate) struct SemanticToken {
    pub(crate) span: Range<usize>,
    pub(crate) kind: SemanticTokenKind,
    pub(crate) modifiers: u64,
}

impl<'a> Context<'a> {
    pub(crate) fn semantic_tokens(
        &mut self,
        window: Option<Range<usize>>,
        include_shapes: bool,
    ) -> Result<Vec<SemanticToken>, (i32, String)> {
        let workspace = self.workspace();
        let file = self.file();
        let source = self.source();
        let Some(stub) = workspace.files.get(file) else {
            return Ok(Vec::new());
        };
        let window_bounds = window.as_ref().map(|w| (w.start, w.end));
        let CollectedTokens {
            mut layout,
            lexical: lexical_tokens,
            format_strings,
        } = TokenLayout::collect(workspace, file, source, stub, window_bounds)?;
        let builtin_buf = workspace.builtin_file();
        let builtin_file = builtin_buf.as_deref();

        let exact_symbols: FxHashMap<Span, (&'a Path, &'a IndexedSymbol)> = stub
            .symbols
            .iter()
            .map(|s| ([s.start as u32, s.end as u32], (file, s)))
            .collect();

        let mut outer_package: FxHashMap<&'a str, Option<(&'a PathBuf, &'a IndexedSymbol)>> =
            FxHashMap::default();
        for (path, symbol) in crate::analysis::resolve::file_symbol_iter(workspace, file) {
            if symbol.name != "_" {
                outer_package
                    .entry(symbol.name.as_str())
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some((path, symbol)));
            }
        }

        let imported_names: FxHashSet<&'a str> = stub
            .imports
            .iter()
            .filter(|i| !i.is_dot() && !i.is_blank())
            .filter_map(|i| workspace.import_name(i))
            .collect();

        let has_potential_format = !format_strings.is_empty();
        let (doc, sema) = self.split();
        let source = doc.source();

        let mut emitter = TokenEmitter {
            workspace,
            file,
            source,
            builtin_file,
            exact_symbols: &exact_symbols,
            outer_package: &outer_package,
            imported_names: &imported_names,
            include_shapes,
            window_bounds,
            lexical: &lexical_tokens,
            lex_idx: 0,
            name_idx: 0,
            formatting: FxHashMap::default(),
            decl_shapes: FxHashMap::default(),
            tokens: Vec::with_capacity(layout.names.len() + lexical_tokens.len()),
        };

        let mut printf_candidates = 0usize;
        let mut fmt_idx = 0usize;
        let mut region_error = None;
        let base_mask =
            RecordMask::DEFS | RecordMask::USES | RecordMask::TYPES | RecordMask::SELECTIONS;
        let token_mask = if has_potential_format {
            base_mask | RecordMask::CALLS
        } else {
            base_mask
        };

        sema.visit_file_regions(file, source, window, token_mask, |view| {
            if region_error.is_some() {
                return;
            }
            let region_span = view.span();
            emitter.emit_names_before(&layout, region_span[0], &mut SemaScope::Region(view, false));
            if let Err(err) = layout.classify_region(
                source,
                region_span,
                view.syntax_signature(),
                view.syntax_body(),
            ) {
                region_error = Some(err);
                return;
            }
            if has_potential_format {
                while format_strings
                    .get(fmt_idx)
                    .is_some_and(|&off| off < region_span[0])
                {
                    fmt_idx += 1;
                }
                if format_strings
                    .get(fmt_idx)
                    .is_some_and(|&off| off < region_span[1])
                {
                    crate::analysis::query::highlight::collect_region_format_directives(
                        workspace,
                        file,
                        source,
                        view,
                        window_bounds,
                        &mut printf_candidates,
                        &mut emitter.formatting,
                    );
                }
            }
            emitter.emit_names_before(&layout, region_span[1], &mut SemaScope::Region(view, true));
        })?;
        if let Some(err) = region_error {
            return Err(err);
        }
        doc.check_cancelled()?;

        if let Some(mut pkg) = sema.package_view(file, source) {
            let mut scope = SemaScope::Package(&mut pkg);
            emitter.emit_names_before(&layout, u32::MAX, &mut scope);
            emitter.emit_lexical_before(&layout, u32::MAX, &mut scope);
        }

        Ok(emitter.tokens)
    }
}

enum SemaScope<'b, 'r, 'a> {
    Region(&'b mut RegionView<'r, 'a>, bool),
    Package(&'b mut PackageView<'r, 'a>),
}

impl<'r, 'a> SemaScope<'_, 'r, 'a> {
    fn region(&self) -> Option<&RegionView<'r, 'a>> {
        match self {
            Self::Region(view, true) => Some(view),
            _ => None,
        }
    }

    fn region_mut(&mut self) -> Option<&mut RegionView<'r, 'a>> {
        match self {
            Self::Region(view, true) => Some(view),
            _ => None,
        }
    }

    fn reset_steps(&mut self) {
        match self {
            Self::Region(v, _) => v.reset_steps(),
            Self::Package(p) => p.reset_steps(),
        }
    }

    fn decl_type_shape(&mut self, decl: DeclId<'a>, constant: bool) -> TypeShape {
        match self {
            Self::Region(v, _) => v.decl_type_shape(decl, constant),
            Self::Package(p) => p.decl_type_shape(decl, constant),
        }
    }

    fn types(&mut self) -> TypeInspector<'_, 'r, 'a> {
        match self {
            Self::Region(v, _) => v.types(),
            Self::Package(p) => p.types(),
        }
    }

    fn type_shape(&mut self, ty: TypeRef<'r>, constant: bool) -> TypeShape {
        self.types().type_shape(ty, constant)
    }

    fn type_form_in_scope(
        &mut self,
        file: &Path,
        annotation: &str,
        scope_offset: Option<u32>,
    ) -> Option<TypeForm> {
        match self {
            Self::Region(v, _) => v.type_form_in_scope(file, annotation, scope_offset),
            Self::Package(p) => p.types().type_form_in_scope(file, annotation, |_| false),
        }
    }

    fn is_local_defined_at(&self, offset: u32, ident: &str) -> bool {
        match self {
            Self::Region(v, _) => v.is_local_defined_at(offset, ident),
            Self::Package(_) => false,
        }
    }

    fn resolve_doc_link(&mut self, file: &Path, name: &str) -> Vec<DocLinkTarget<'a>> {
        match self {
            Self::Region(v, _) => {
                let r = v.resolver();
                documentation::resolve_doc_link(r, file, name, |d, m| v.declaration_member(d, m))
            }
            Self::Package(p) => {
                let r = p.resolver();
                documentation::resolve_doc_link(r, file, name, |d, m| p.declaration_member(d, m))
            }
        }
    }

    fn imported_name(&self, qualifier: &str) -> bool {
        match self {
            Self::Region(v, _) => v.imported_name(qualifier),
            Self::Package(p) => p.imported_name(qualifier),
        }
    }
}

struct TokenEmitter<'a, 'q> {
    workspace: &'a Workspace,
    file: &'a Path,
    source: &'q str,
    builtin_file: Option<&'q Path>,
    exact_symbols: &'q FxHashMap<Span, (&'a Path, &'a IndexedSymbol)>,
    outer_package: &'q FxHashMap<&'a str, Option<(&'a PathBuf, &'a IndexedSymbol)>>,
    imported_names: &'q FxHashSet<&'a str>,
    include_shapes: bool,
    window_bounds: Option<(usize, usize)>,
    lexical: &'q [(Span, SemanticTokenKind)],
    lex_idx: usize,
    name_idx: usize,
    formatting: FxHashMap<Range<usize>, Vec<Range<usize>>>,
    decl_shapes: FxHashMap<(usize, bool), u64>,
    tokens: Vec<SemanticToken>,
}

impl<'a, 'q> TokenEmitter<'a, 'q> {
    #[inline]
    fn in_window_span(&self, span: Span) -> bool {
        self.window_bounds
            .is_none_or(|(ws, we)| (span[0] as usize) < we && (span[1] as usize) > ws)
    }

    fn has_outer_name(&self, name: &str) -> bool {
        self.outer_package.get(name).copied().flatten().is_some()
            || self.imported_names.contains(name)
    }

    fn emit_lexical_before<'r>(
        &mut self,
        layout: &TokenLayout,
        limit: u32,
        scope: &mut SemaScope<'_, 'r, 'a>,
    ) {
        while let Some(&(span, kind)) = self.lexical.get(self.lex_idx) {
            if span[0] >= limit {
                break;
            }
            self.lex_idx += 1;
            self.emit_lexical_token(layout, span, kind, scope);
        }
    }

    fn emit_lexical_token<'r>(
        &mut self,
        layout: &TokenLayout,
        span: Span,
        kind: SemanticTokenKind,
        scope: &mut SemaScope<'_, 'r, 'a>,
    ) {
        let range = span_range(span);
        let window_bounds = self.window_bounds;
        let push_windowed = |tokens: &mut Vec<SemanticToken>, s: Range<usize>, k, m| {
            if window_bounds.is_none_or(|(ws, we)| s.start < we && s.end > ws) {
                tokens.push(SemanticToken {
                    span: s,
                    kind: k,
                    modifiers: m,
                });
            }
        };
        match kind {
            SemanticTokenKind::Comment => {
                let (source, file, tokens) = (self.source, self.file, &mut self.tokens);
                comments::emit(
                    source,
                    range,
                    |name| scope.resolve_doc_link(file, name),
                    |s, k, m| push_windowed(tokens, s, k, m),
                );
            }
            // gopls colors multiline strings as plain string tokens and skips
            // printf splitting for them entirely.
            SemanticTokenKind::String
                if !self.source[range.clone()].contains('\n')
                    && let Some(directives) = self.formatting.get(&range) =>
            {
                let tokens = &mut self.tokens;
                format::emit(range, directives, |s, k, m| push_windowed(tokens, s, k, m));
            }
            SemanticTokenKind::Operator
                if matches!(&self.source[range.clone()], "=" | ":=")
                    && layout.declaration_operator(span[0]) => {}
            _ => self.tokens.push(SemanticToken {
                span: range,
                kind,
                modifiers: 0,
            }),
        }
    }

    fn emit_names_before<'r>(
        &mut self,
        layout: &TokenLayout,
        limit: u32,
        scope: &mut SemaScope<'_, 'r, 'a>,
    ) {
        while let Some(&name) = layout.names.get(self.name_idx) {
            if name.span[0] >= limit {
                break;
            }
            self.name_idx += 1;
            if !self.in_window_span(name.span) {
                continue;
            }
            self.emit_lexical_before(layout, name.span[0], scope);

            let range = span_range(name.span);
            if matches!(name.role, TokenRole::Ignored)
                || matches!(name.role, TokenRole::Namespace) && &self.source[range.clone()] == "_"
            {
                continue;
            }
            let (kind, modifiers) = if matches!(name.role, TokenRole::Namespace) {
                (SemanticTokenKind::Namespace, 0)
            } else {
                self.classify_name(layout, scope, name)
            };
            self.tokens.push(SemanticToken {
                span: range,
                kind,
                modifiers,
            });
        }
    }

    fn decl_shape<'r>(
        &mut self,
        scope: &mut SemaScope<'_, 'r, 'a>,
        decl: DeclId<'a>,
        constant: bool,
    ) -> u64 {
        if !self.include_shapes {
            return 0;
        }
        let key = (decl.symbol as *const IndexedSymbol as usize, constant);
        if let Some(&shape) = self.decl_shapes.get(&key) {
            return shape;
        }
        let shape = shape_of_result(scope.decl_type_shape(decl, constant));
        if self.decl_shapes.len() < MAX_CACHED_DECL_SHAPES {
            self.decl_shapes.insert(key, shape);
        }
        shape
    }

    fn handle_shape<'r>(
        &self,
        scope: &mut SemaScope<'_, 'r, 'a>,
        ty: Option<TypeRef<'r>>,
        constant: bool,
    ) -> u64 {
        if !self.include_shapes {
            return 0;
        }
        ty.map_or(0, |ty| shape_of_result(scope.type_shape(ty, constant)))
    }

    fn builtin_shape(&self, name: &str) -> u64 {
        if self.include_shapes {
            TypeForm::builtin(name).map_or(0, shape_of_form)
        } else {
            0
        }
    }

    fn builtin_const_modifiers(&self, name: &str) -> u64 {
        let shape = if self.include_shapes && name == "iota" {
            modifiers::NUMBER
        } else {
            0
        };
        modifiers::DEFAULT_LIBRARY | modifiers::READONLY | shape
    }

    fn local_callable_and_shape<'r>(
        &self,
        scope: &mut SemaScope<'_, 'r, 'a>,
        ty: Option<TypeRef<'r>>,
        constant: bool,
    ) -> u64 {
        let sig = if ty.is_some_and(|ty| {
            scope
                .region_mut()
                .is_some_and(|r| r.types().is_callable(ty) == Some(true))
        }) {
            modifiers::SIGNATURE
        } else {
            0
        };
        sig | self.handle_shape(scope, ty, constant)
    }

    fn range_blank_token<'r>(
        &self,
        scope: &mut SemaScope<'_, 'r, 'a>,
        span: Span,
    ) -> (SemanticTokenKind, u64) {
        let shape = if self.include_shapes {
            let ty = expr_ty(scope, span);
            self.handle_shape(scope, ty, false)
        } else {
            0
        };
        (SemanticTokenKind::Variable, modifiers::DEFINITION | shape)
    }

    fn classify_name<'r>(
        &mut self,
        layout: &TokenLayout,
        scope: &mut SemaScope<'_, 'r, 'a>,
        name: TokenName,
    ) -> (SemanticTokenKind, u64) {
        scope.reset_steps();
        let span = name.span;
        let spelling = &self.source[span_range(span)];

        let mut is_def = false;
        let mut obj = None;
        let mut sel_ty: Option<TypeRef<'r>> = None;

        if let Some(region) = scope.region() {
            if let Some(found) = region.def_by_span(span) {
                is_def = true;
                obj = Some(found);
            } else if let Some(found) = region.use_by_span(span) {
                obj = Some(found);
            }
            if (obj.is_none()
                || (self.include_shapes && matches!(obj, Some(SemanticObject::Field(_)))))
                && let Some(sel) = region.selection_by_span(span)
            {
                sel_ty = Some(sel.ty);
                obj = obj.or(Some(sel.obj));
            }
        }

        if obj.is_none()
            && let Some(&(decl_file, sym)) = self.exact_symbols.get(&span)
        {
            is_def = true;
            obj = Some(decl_object(DeclId {
                file: decl_file,
                symbol: sym,
            }));
        }

        if let TokenRole::EmbeddedType(qualifier) = name.role {
            let shape = if !self.include_shapes {
                0
            } else if let Some(SemanticObject::TypeName { origin, .. }) = obj {
                match origin {
                    SymbolOrigin::Package(decl) => self.decl_shape(scope, decl, false),
                    SymbolOrigin::Local { id, .. } => {
                        let ty = local_or_expr_ty(scope, id, span);
                        self.handle_shape(scope, ty, false)
                    }
                }
            } else if obj.is_none() {
                let target = qualifier
                    .and_then(|q| Some(format!("{}.{spelling}", self.source.get(span_range(q))?)))
                    .map(Cow::Owned)
                    .unwrap_or(Cow::Borrowed(spelling));
                crate::analysis::resolve::resolve_type_declaration(
                    self.workspace,
                    self.file,
                    &target,
                )
                .and_then(|(decl_file, sym)| scope.type_form_in_scope(decl_file, &sym.name, None))
                .map_or(0, shape_of_form)
            } else {
                0
            };
            return (SemanticTokenKind::Property, modifiers::DEFINITION | shape);
        }

        if let Some(found) = obj {
            return self.classify_object(scope, name, spelling, is_def, found, sel_ty);
        }

        self.classify_fallback(layout, scope, name, spelling)
    }

    fn classify_object<'r>(
        &mut self,
        scope: &mut SemaScope<'_, 'r, 'a>,
        name: TokenName,
        spelling: &str,
        is_def: bool,
        obj: SemanticObject<'a>,
        sel_ty: Option<TypeRef<'r>>,
    ) -> (SemanticTokenKind, u64) {
        let span = name.span;
        let is_field_decl = matches!(name.role, TokenRole::FieldDeclaration { .. });
        let mut mods = if is_field_decl {
            modifiers::DEFINITION
        } else {
            0
        };

        match obj {
            SemanticObject::PkgName { .. } => (SemanticTokenKind::Namespace, 0),
            SemanticObject::BuiltinFunction(_) => {
                (SemanticTokenKind::Function, modifiers::DEFAULT_LIBRARY)
            }
            SemanticObject::BuiltinType(b) => (
                SemanticTokenKind::Type,
                modifiers::DEFAULT_LIBRARY | self.builtin_shape(b),
            ),
            SemanticObject::BuiltinConst(b) => {
                (SemanticTokenKind::Variable, self.builtin_const_modifiers(b))
            }
            SemanticObject::Nil => (
                SemanticTokenKind::Variable,
                modifiers::DEFAULT_LIBRARY | modifiers::READONLY,
            ),
            SemanticObject::Label { span: def_span, .. } => {
                if is_def || def_span == span {
                    mods |= modifiers::DEFINITION;
                }
                (SemanticTokenKind::Variable, mods)
            }
            SemanticObject::TypeParam { span: def_span, .. } => {
                mods |= self.local_def_modifiers(scope, is_def, def_span, span, spelling);
                (SemanticTokenKind::TypeParameter, mods)
            }
            SemanticObject::TypeName { origin, .. } => {
                mods |=
                    self.origin_modifiers_and_shape(scope, origin, span, spelling, is_def, false);
                (SemanticTokenKind::Type, mods)
            }
            SemanticObject::Const(origin) => {
                mods |= modifiers::READONLY
                    | self.origin_modifiers_and_shape(scope, origin, span, spelling, is_def, true);
                (SemanticTokenKind::Variable, mods)
            }
            SemanticObject::Var {
                origin,
                kind: var_kind,
                ..
            } => {
                let kind = match var_kind {
                    VarKind::Receiver | VarKind::Param => SemanticTokenKind::Parameter,
                    VarKind::ResultVar | VarKind::Local | VarKind::Package => {
                        SemanticTokenKind::Variable
                    }
                };
                match origin {
                    SymbolOrigin::Package(decl) => {
                        mods |= modifiers::STATIC
                            | self.package_decl_modifiers(decl, span, spelling)
                            | self.decl_shape(scope, decl, false);
                    }
                    SymbolOrigin::Local {
                        id, span: def_span, ..
                    } => {
                        mods |= self.local_def_modifiers(scope, is_def, def_span, span, spelling);
                        // gopls omits shadowing for parameters in a function
                        // type: there is no function body in which to use them.
                        if scope
                            .region()
                            .is_some_and(|r| r.binding_is_header_only_param(id))
                        {
                            mods &= !modifiers::SHADOWING;
                        }
                        let ty = local_or_expr_ty(scope, id, span);
                        mods |= self.local_callable_and_shape(scope, ty, false);
                    }
                }
                (kind, mods)
            }
            SemanticObject::Func(decl) => {
                mods |= modifiers::SIGNATURE | self.package_decl_modifiers(decl, span, spelling);
                (SemanticTokenKind::Function, mods)
            }
            SemanticObject::Method(origin) => {
                mods |= modifiers::SIGNATURE;
                let (def, default_lib) = match origin {
                    MethodOrigin::Concrete(decl) => (
                        decl.file == self.file
                            && decl.symbol.start == span[0] as usize
                            && decl.symbol.end == span[1] as usize,
                        self.builtin_file == Some(decl.file),
                    ),
                    MethodOrigin::Interface(m) => (
                        m.file == self.file && is_field_decl,
                        m.builtin || self.builtin_file == Some(m.file),
                    ),
                };
                if def {
                    mods |= modifiers::DEFINITION;
                }
                if default_lib {
                    mods |= modifiers::DEFAULT_LIBRARY;
                }
                (SemanticTokenKind::Method, mods)
            }
            SemanticObject::Field(member) => {
                if member.file == self.file && is_field_decl {
                    mods |= modifiers::DEFINITION;
                }
                if member.builtin || self.builtin_file == Some(member.file) {
                    mods |= modifiers::DEFAULT_LIBRARY;
                }
                let shape = if !self.include_shapes {
                    0
                } else if let Some(ty) = sel_ty.or_else(|| expr_ty(scope, span)) {
                    self.handle_shape(scope, Some(ty), false)
                } else {
                    member
                        .describe(self.workspace)
                        .and_then(|decl| decl.data(self.workspace))
                        .and_then(|data| data.annotation)
                        .and_then(|ann| scope.type_form_in_scope(member.file, &ann, None))
                        .map_or(0, shape_of_form)
                };
                (SemanticTokenKind::Property, mods | shape)
            }
        }
    }

    fn origin_modifiers_and_shape<'r>(
        &mut self,
        scope: &mut SemaScope<'_, 'r, 'a>,
        origin: SymbolOrigin<'a>,
        span: Span,
        spelling: &str,
        is_def: bool,
        constant: bool,
    ) -> u64 {
        match origin {
            SymbolOrigin::Package(decl) => {
                self.package_decl_modifiers(decl, span, spelling)
                    | self.decl_shape(scope, decl, constant)
            }
            SymbolOrigin::Local {
                id, span: def_span, ..
            } => {
                let mut mods = self.local_def_modifiers(scope, is_def, def_span, span, spelling);
                if self.include_shapes {
                    let ty = local_or_expr_ty(scope, id, span);
                    mods |= self.handle_shape(scope, ty, constant);
                }
                mods
            }
        }
    }

    fn classify_fallback<'r>(
        &mut self,
        layout: &TokenLayout,
        scope: &mut SemaScope<'_, 'r, 'a>,
        name: TokenName,
        spelling: &str,
    ) -> (SemanticTokenKind, u64) {
        let span = name.span;
        if let Some(binding) = scope
            .region()
            .filter(|_| {
                matches!(
                    name.role,
                    TokenRole::Name
                        | TokenRole::Type(None)
                        | TokenRole::LiteralKey(_)
                        | TokenRole::LiteralElementKey(_)
                )
            })
            .and_then(|r| r.local_binding_at_span(span))
        {
            let kind = match binding.kind {
                LocalDeclKind::Type => SemanticTokenKind::Type,
                LocalDeclKind::Param => SemanticTokenKind::Parameter,
                LocalDeclKind::TypeParam => SemanticTokenKind::TypeParameter,
                LocalDeclKind::Var | LocalDeclKind::Const | LocalDeclKind::TypeSwitchVar => {
                    SemanticTokenKind::Variable
                }
            };
            let mut mods = if binding.is_def {
                self.local_def_modifiers(scope, true, binding.def_span, span, spelling)
            } else {
                0
            };
            match binding.kind {
                LocalDeclKind::Const => mods |= modifiers::READONLY,
                LocalDeclKind::TypeParam => return (SemanticTokenKind::TypeParameter, mods),
                _ => {}
            }
            let ty = if binding.is_def && binding.kind == LocalDeclKind::TypeSwitchVar {
                None
            } else {
                local_or_expr_ty(scope, binding.id, span)
            };
            mods |= self.local_callable_and_shape(scope, ty, binding.kind == LocalDeclKind::Const);
            return (kind, mods);
        }

        match name.role {
            TokenRole::BlankDeclaration { is_type, constant } => (
                if is_type {
                    SemanticTokenKind::Type
                } else {
                    SemanticTokenKind::Variable
                },
                modifiers::DEFINITION | if constant { modifiers::READONLY } else { 0 },
            ),
            TokenRole::FieldDeclaration { interface_method } => {
                if interface_method {
                    (
                        SemanticTokenKind::Method,
                        modifiers::DEFINITION | modifiers::SIGNATURE,
                    )
                } else {
                    let shape = if self.include_shapes {
                        let ty = expr_ty(scope, span);
                        self.handle_shape(scope, ty, false)
                    } else {
                        0
                    };
                    (SemanticTokenKind::Property, modifiers::DEFINITION | shape)
                }
            }
            TokenRole::Parameter | TokenRole::Result => {
                let kind = if matches!(name.role, TokenRole::Parameter) {
                    SemanticTokenKind::Parameter
                } else {
                    SemanticTokenKind::Variable
                };
                let shape = if !self.include_shapes {
                    0
                } else if let Some(ty) = expr_ty(scope, span) {
                    self.handle_shape(scope, Some(ty), false)
                } else if let Some((sig_span, variadic)) = layout.signature_type(span[0]) {
                    if variadic {
                        modifiers::SLICE
                    } else {
                        self.source
                            .get(span_range(sig_span))
                            .and_then(|t| scope.type_form_in_scope(self.file, t, Some(sig_span[0])))
                            .map_or(0, shape_of_form)
                    }
                } else {
                    0
                };
                (kind, modifiers::DEFINITION | shape)
            }
            TokenRole::Type(Some(qualifier)) => {
                let q_text = self.source.get(span_range(qualifier)).unwrap_or_default();
                let kind = if imported_name(self.workspace, self.file, q_text) {
                    unresolved_selector_token_kind(self.source, span[1] as usize)
                } else {
                    SemanticTokenKind::Type
                };
                (kind, 0)
            }
            TokenRole::Type(None) => {
                if spelling == "_" && scope.region().is_some_and(|r| r.is_range_blank(span)) {
                    return self.range_blank_token(scope, span);
                }
                if builtin_type(spelling) {
                    (
                        SemanticTokenKind::Type,
                        modifiers::DEFAULT_LIBRARY | self.builtin_shape(spelling),
                    )
                } else {
                    (SemanticTokenKind::Type, 0)
                }
            }
            TokenRole::Name => {
                if spelling == "_" {
                    return if scope.region().is_some_and(|r| r.is_range_blank(span)) {
                        self.range_blank_token(scope, span)
                    } else {
                        (SemanticTokenKind::Variable, 0)
                    };
                }
                if self.imported_names.contains(spelling) {
                    return (SemanticTokenKind::Namespace, 0);
                }
                if let Some((path, sym)) = self.outer_package.get(spelling).copied().flatten() {
                    let obj = decl_object(DeclId {
                        file: path.as_path(),
                        symbol: sym,
                    });
                    return self.classify_object(scope, name, spelling, false, obj, None);
                }
                if builtin_type(spelling) {
                    (
                        SemanticTokenKind::Type,
                        modifiers::DEFAULT_LIBRARY | self.builtin_shape(spelling),
                    )
                } else if builtin_function(spelling) {
                    (SemanticTokenKind::Function, modifiers::DEFAULT_LIBRARY)
                } else if matches!(spelling, "true" | "false" | "nil" | "iota") {
                    (
                        SemanticTokenKind::Variable,
                        self.builtin_const_modifiers(spelling),
                    )
                } else {
                    (SemanticTokenKind::Variable, 0)
                }
            }
            TokenRole::Member(_) | TokenRole::ExpressionMember(_) => {
                let mut kind = match unresolved_selector_token_kind(self.source, span[1] as usize) {
                    SemanticTokenKind::Function => SemanticTokenKind::Function,
                    other if self.is_unresolved_imported_selector(scope, name) => other,
                    _ => SemanticTokenKind::Property,
                };
                let mut mods = 0u64;
                if spelling == "Error"
                    && let Some(operand) = match name.role {
                        TokenRole::Member(Some(s)) | TokenRole::ExpressionMember(s) => Some(s),
                        _ => None,
                    }
                    && scope.region_mut().is_some_and(|region| {
                        let ty = region.expr_type(operand).map(|tv| tv.ty).or_else(|| {
                            let binding = region.local_binding_at_span(operand)?;
                            region.local_operand(binding.id).map(|tv| tv.ty)
                        });
                        ty.is_some_and(|ty| region.types().is_error(ty))
                    })
                {
                    kind = SemanticTokenKind::Method;
                    mods |= modifiers::DEFAULT_LIBRARY | modifiers::SIGNATURE;
                }
                (kind, mods)
            }
            TokenRole::LiteralKey(_) | TokenRole::LiteralElementKey(_) => (
                if unresolved_imported_literal_type(scope, layout, self.source, name) {
                    SemanticTokenKind::Variable
                } else {
                    SemanticTokenKind::Property
                },
                0,
            ),
            TokenRole::Field => (SemanticTokenKind::Property, 0),
            TokenRole::Ignored | TokenRole::Namespace | TokenRole::EmbeddedType(_) => {
                (SemanticTokenKind::Variable, 0)
            }
        }
    }

    fn package_decl_modifiers(&self, decl: DeclId<'a>, span: Span, spelling: &str) -> u64 {
        if decl.file == self.file
            && decl.symbol.start == span[0] as usize
            && decl.symbol.end == span[1] as usize
        {
            modifiers::DEFINITION
                | if !decl.symbol.is_method() && builtin(spelling) {
                    modifiers::SHADOWING
                } else {
                    0
                }
        } else {
            0
        }
    }

    fn local_def_modifiers<'r>(
        &self,
        scope: &SemaScope<'_, 'r, 'a>,
        is_def: bool,
        def_span: Span,
        span: Span,
        spelling: &str,
    ) -> u64 {
        if is_def || def_span == span {
            modifiers::DEFINITION
                | if self.local_shadows(scope, def_span, spelling) {
                    modifiers::SHADOWING
                } else {
                    0
                }
        } else {
            0
        }
    }

    fn local_shadows<'r>(
        &self,
        scope: &SemaScope<'_, 'r, 'a>,
        def_span: Span,
        spelling: &str,
    ) -> bool {
        scope
            .region()
            .is_some_and(|r| r.local_shadows(def_span, spelling))
            || self.has_outer_name(spelling)
            || builtin(spelling)
    }

    fn is_unresolved_imported_selector<'r>(
        &self,
        scope: &SemaScope<'_, 'r, 'a>,
        name: TokenName,
    ) -> bool {
        let (qualifier, offset) = match name.role {
            TokenRole::Member(Some(q)) => match self.source.get(span_range(q)) {
                Some(text) => (text, q[0]),
                None => return false,
            },
            TokenRole::ExpressionMember(op) => match self.source.get(span_range(op)) {
                Some(text) if is_simple_identifier(text) => (text, op[0]),
                _ => return false,
            },
            _ => return false,
        };
        !scope.is_local_defined_at(offset, qualifier) && self.imported_names.contains(qualifier)
    }
}

#[inline]
fn expr_ty<'r, 'a>(scope: &SemaScope<'_, 'r, 'a>, span: Span) -> Option<TypeRef<'r>> {
    scope
        .region()
        .and_then(|r| r.expr_type(span))
        .map(|op| op.ty)
}

#[inline]
fn local_or_expr_ty<'r, 'a>(
    scope: &SemaScope<'_, 'r, 'a>,
    id: LocalId,
    span: Span,
) -> Option<TypeRef<'r>> {
    let region = scope.region()?;
    region
        .local_operand(id)
        .map(|op| op.ty)
        .or_else(|| region.expr_type(span).map(|op| op.ty))
}

const fn shape_of_form(form: TypeForm) -> u64 {
    match form {
        TypeForm::Number => modifiers::NUMBER,
        TypeForm::Bool => modifiers::BOOL,
        TypeForm::String => modifiers::STRING,
        TypeForm::Interface => modifiers::INTERFACE,
        TypeForm::Struct => modifiers::STRUCT,
        TypeForm::Signature => modifiers::SIGNATURE,
        TypeForm::Pointer => modifiers::POINTER,
        TypeForm::Array => modifiers::ARRAY,
        TypeForm::Slice => modifiers::SLICE,
        TypeForm::Map => modifiers::MAP,
        TypeForm::Chan => modifiers::CHAN,
    }
}

const fn shape_of_result(shape: TypeShape) -> u64 {
    match shape {
        TypeShape::Form(form) => shape_of_form(form),
        TypeShape::Suppressed | TypeShape::Unknown => 0,
    }
}

fn unresolved_selector_token_kind(source: &str, end: usize) -> SemanticTokenKind {
    let mut index = end.min(source.len());
    loop {
        while index < source.len() && source.as_bytes()[index].is_ascii_whitespace() {
            index += 1;
        }
        if source.get(index..index + 2) == Some("//") {
            index = source[index..]
                .find('\n')
                .map_or(source.len(), |offset| index + offset + 1);
            continue;
        }
        if source.get(index..index + 2) == Some("/*") {
            index = source[index + 2..]
                .find("*/")
                .map_or(source.len(), |offset| index + 2 + offset + 2);
            continue;
        }
        break;
    }
    if source.as_bytes().get(index) == Some(&b'(') {
        SemanticTokenKind::Function
    } else {
        SemanticTokenKind::Variable
    }
}

fn unresolved_imported_literal_type<'r, 'a>(
    scope: &SemaScope<'_, 'r, 'a>,
    layout: &TokenLayout,
    source: &str,
    name: TokenName,
) -> bool {
    let (text, offset): (Cow<'_, str>, u32) = match name.role {
        TokenRole::LiteralKey(ty) => match source.get(span_range(ty)) {
            Some(text) => (Cow::Borrowed(text), ty[0]),
            None => return false,
        },
        TokenRole::LiteralElementKey(id) => {
            match unresolved_literal_element_spelling(layout, source, id) {
                Some((text, offset)) => (Cow::Owned(text), offset),
                None => return false,
            }
        }
        _ => return false,
    };
    let text = text.trim_start_matches(['*', '&']).trim_start();
    let Some((qualifier, _)) = text.split_once('.') else {
        return false;
    };
    is_simple_identifier(qualifier)
        && !scope.is_local_defined_at(offset, qualifier)
        && scope.imported_name(qualifier)
}

// Presentation-only fallback for unavailable literal imports. This spelling
// never establishes a field identity or enters reference/rename matching.
fn unresolved_literal_element_spelling(
    layout: &TokenLayout,
    source: &str,
    context: u32,
) -> Option<(String, u32)> {
    let (span, projections) = layout.literal_element_projection(context)?;
    let mut ty = source.get(span_range(span))?.to_owned();
    for key in projections.into_iter().rev() {
        ty = lexical::container_element(&ty, key)?.to_owned();
    }
    Some((ty, span[0]))
}

fn is_simple_identifier(text: &str) -> bool {
    let mut bytes = text.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}
