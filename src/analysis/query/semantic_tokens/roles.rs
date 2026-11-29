//! Streaming syntax-role classification for semantic tokens without `Locals`.
use super::lexical::{self, LexicalScan};
use crate::fxhash::FxHashMap;
use crate::index::IndexedFile;
use crate::syntax::{
    BlockTree, Expr, ExprId, ExprKind, InterfaceMemberNode, Lexer, Signature, SignatureName,
    SignatureNameKind, StmtKind, TokenKind, TypeReference, TypeSyntax, TypeTreeKind,
};
use crate::workspace::Workspace;
use std::ops::Range;
use std::path::Path;

pub(super) type Span = [u32; 2];

#[inline]
pub(super) fn span_range(span: Span) -> Range<usize> {
    span[0] as usize..span[1] as usize
}

#[inline]
fn offset_span(base: usize, span: &Range<usize>) -> Span {
    [(base + span.start) as u32, (base + span.end) as u32]
}

#[derive(Clone, Copy)]
pub(super) enum TokenRole {
    Name,
    Type(Option<Span>),
    EmbeddedType(Option<Span>),
    Member(Option<Span>),
    ExpressionMember(Span),
    Field,
    FieldDeclaration { interface_method: bool },
    LiteralKey(Span),
    LiteralElementKey(u32),
    BlankDeclaration { is_type: bool, constant: bool },
    Parameter,
    Result,
    Namespace,
    Ignored,
}

#[derive(Clone, Copy)]
pub(super) struct TokenName {
    pub(super) span: Span,
    pub(super) role: TokenRole,
}

enum LiteralType {
    Explicit(Span),
    Element { container: u32, key: bool },
}

#[derive(Default)]
struct AuxTables {
    decl_ops: Vec<u32>,
    sig_types: Vec<(u32, Span, bool)>,
}

impl AuxTables {
    fn clear(&mut self) {
        self.decl_ops.clear();
        self.sig_types.clear();
    }

    fn sort_dedup(&mut self) {
        self.decl_ops.sort_unstable();
        self.decl_ops.dedup();
        self.sig_types.sort_unstable_by_key(|(start, _, _)| *start);
        self.sig_types.dedup_by_key(|(start, _, _)| *start);
    }

    fn has_decl_op(&self, offset: u32) -> bool {
        self.decl_ops.binary_search(&offset).is_ok()
    }

    fn sig_type(&self, offset: u32) -> Option<(Span, bool)> {
        let idx = self
            .sig_types
            .binary_search_by_key(&offset, |(start, _, _)| *start)
            .ok()?;
        Some((self.sig_types[idx].1, self.sig_types[idx].2))
    }
}

pub(super) struct TokenLayout {
    pub(super) names: Vec<TokenName>,
    active_names: Range<usize>,
    literal_types: Vec<LiteralType>,
    literal_limit: bool,
    toplevel: AuxTables,
    region: AuxTables,
    in_region: bool,
}

pub(super) struct CollectedTokens {
    pub(super) layout: TokenLayout,
    pub(super) lexical: Vec<(Span, super::SemanticTokenKind)>,
    pub(super) format_strings: Vec<u32>,
}

impl TokenLayout {
    pub(super) fn collect(
        workspace: &Workspace,
        file: &Path,
        source: &str,
        stub: &IndexedFile,
        window: Option<(usize, usize)>,
    ) -> Result<CollectedTokens, (i32, String)> {
        let LexicalScan {
            names,
            tokens,
            format_strings,
        } = lexical::scan(workspace, file, source, window);
        let name_count = names.len();
        let mut layout = Self {
            names,
            active_names: 0..name_count,
            literal_types: Vec::new(),
            literal_limit: false,
            toplevel: AuxTables::default(),
            region: AuxTables::default(),
            in_region: false,
        };
        let in_window = |s: usize, e: usize| window.is_none_or(|(ws, we)| s < we && e > ws);
        let mut literals = Vec::new();

        for (idx, symbol) in stub.symbols.iter().enumerate() {
            if symbol.body().is_some() {
                continue;
            }
            let Some(decl) = symbol.declaration() else {
                continue;
            };
            let (decl_start, end) = (decl.start, decl.end);
            if !in_window(decl_start, end) {
                continue;
            }
            if symbol.is_callable() {
                let sig = crate::syntax::parse_signature(&source[decl_start..end]);
                layout.classify_header(source, &sig, decl_start, &mut literals);
                continue;
            }
            if !symbol.is_nameable()
                || (!symbol.is_type()
                    && stub
                        .symbols
                        .get(idx + 1)
                        .and_then(|next| next.declaration())
                        .is_some_and(|next_decl| next_decl == decl))
            {
                continue;
            }

            if let Some(offset) = declaration_assignment(&source[decl_start..end]) {
                layout.aux_mut().decl_ops.push((decl_start + offset) as u32);
            }
            let mut start = if symbol.is_type() {
                layout.generic_type(source, symbol.end, end)
            } else {
                symbol.end
            };
            let Some(tail) = source.get(start..end) else {
                continue;
            };
            let mut leading = Lexer::new(tail).peekable();
            let mut expr_base = None;
            if leading.peek().is_some_and(|t| t.kind == TokenKind::Assign) {
                let assign = leading.next().expect("peeked assignment");
                if symbol.is_type() {
                    start += assign.span.end;
                } else {
                    expr_base = Some(start + assign.span.end);
                }
            }

            if expr_base.is_none() {
                let parsed = crate::syntax::parse_type(&source[start..end]);
                let parsed_ok = parsed
                    .diagnostics
                    .iter()
                    .all(|e| e.message == "unexpected token after type");
                if parsed_ok {
                    layout.aggregate_names(offset_span(start, &parsed.span));
                    layout.types(&parsed.references, start);
                    layout.aggregate_embedded(&parsed, start);
                    layout.signature_names(&parsed.signature_names, start);
                    layout.expressions(source, &parsed.expressions, start, None, &mut literals);
                }
                if symbol.is_type()
                    && let Some(info) = symbol.type_info.as_ref()
                    && (!info.members.is_empty() || !info.embedded.is_empty())
                {
                    layout.mark_root_aggregate(
                        source,
                        &parsed,
                        parsed_ok,
                        start,
                        symbol.end,
                        end,
                        info.is_interface(),
                    );
                }
                if !symbol.is_type() {
                    expr_base = Lexer::new(&source[start..end])
                        .find(|t| t.kind == TokenKind::Assign)
                        .map(|t| start + t.span.end);
                }
            }

            if let Some(base) = expr_base {
                let parsed = crate::syntax::parse_expression(&source[base..end]);
                layout.types(&parsed.type_references, base);
                layout.expressions(source, &parsed.nodes, base, None, &mut literals);
            }
        }

        layout.drain_literals(source, &mut literals)?;
        layout.promote_anonymous_fields([0, source.len() as u32]);
        layout.toplevel.sort_dedup();
        Ok(CollectedTokens {
            layout,
            lexical: tokens,
            format_strings,
        })
    }

    pub(super) fn classify_region(
        &mut self,
        source: &str,
        region_span: Span,
        signature: Option<(usize, &Signature)>,
        body: Option<(usize, &BlockTree)>,
    ) -> Result<(), (i32, String)> {
        self.region.clear();
        if signature.is_none() && body.is_none() {
            return Ok(());
        }
        let lo = self.names.partition_point(|n| n.span[0] < region_span[0]);
        let hi = lo + self.names[lo..].partition_point(|n| n.span[0] < region_span[1]);
        self.active_names = lo..hi;
        self.in_region = true;

        let mut literals = Vec::new();
        let result = (|| {
            if let Some((sig_base, sig)) = signature {
                self.classify_header(source, sig, sig_base, &mut literals);
                self.expressions(source, &sig.expressions, sig_base, None, &mut literals);
            }
            if let Some((body_base, block)) = body {
                self.classify_inlined_block(source, block, body_base, 0, &mut literals)?;
            }
            self.drain_literals(source, &mut literals)?;
            self.promote_anonymous_fields(region_span);
            Ok(())
        })();

        self.in_region = false;
        self.active_names = 0..self.names.len();
        self.region.sort_dedup();
        result
    }

    pub(super) fn declaration_operator(&self, offset: u32) -> bool {
        self.region.has_decl_op(offset) || self.toplevel.has_decl_op(offset)
    }

    pub(super) fn signature_type(&self, offset: u32) -> Option<(Span, bool)> {
        self.region
            .sig_type(offset)
            .or_else(|| self.toplevel.sig_type(offset))
    }

    pub(super) fn literal_element_projection(&self, mut context: u32) -> Option<(Span, Vec<bool>)> {
        let mut projections = Vec::new();
        let span = loop {
            if projections.len() > 64 {
                return None;
            }
            match *self.literal_types.get(context as usize)? {
                LiteralType::Explicit(span) => break span,
                LiteralType::Element { container, key } => {
                    projections.push(key);
                    context = container;
                }
            }
        };
        ((span[1] - span[0]) as usize <= 16 * 1024).then_some((span, projections))
    }

    fn aux_mut(&mut self) -> &mut AuxTables {
        if self.in_region {
            &mut self.region
        } else {
            &mut self.toplevel
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn mark_root_aggregate(
        &mut self,
        source: &str,
        parsed: &TypeSyntax,
        parsed_ok: bool,
        start: usize,
        sym_end: usize,
        end: usize,
        is_interface: bool,
    ) {
        if parsed_ok
            && !parsed.tree_overflowed()
            && let Some(root) = parsed.root()
        {
            match parsed.tree_node(root).map(|n| &n.kind) {
                Some(TypeTreeKind::Struct { fields }) => {
                    for f in parsed.struct_fields(fields.clone()) {
                        if !f.embedded
                            && let Some(name) = &f.name
                        {
                            self.mark(
                                [start as u32 + name.start, start as u32 + name.end],
                                TokenRole::FieldDeclaration {
                                    interface_method: false,
                                },
                            );
                        }
                    }
                    return;
                }
                Some(TypeTreeKind::Interface { members }) => {
                    for m in parsed.interface_members(members.clone()) {
                        if let InterfaceMemberNode::Method { name, .. } = m {
                            self.mark(
                                [start as u32 + name.start, start as u32 + name.end],
                                TokenRole::FieldDeclaration {
                                    interface_method: is_interface,
                                },
                            );
                        }
                    }
                    return;
                }
                _ => {}
            }
        }
        // Fallback when `parse_type` hit diagnostics or tree overflow.
        let decl = &source[sym_end..end];
        let root = crate::syntax::aggregate_offset(decl);
        for entry in crate::syntax::aggregate_members(decl)
            .into_iter()
            .filter(|e| Some(e.container) == root)
        {
            if entry.selection.start != entry.annotation.start {
                self.mark(
                    offset_span(sym_end, &entry.selection),
                    TokenRole::FieldDeclaration {
                        interface_method: is_interface,
                    },
                );
            } else if !is_interface
                && let Some(name) = Lexer::new(&decl[entry.annotation.clone()])
                    .take_while(|t| t.kind != TokenKind::LBrack)
                    .filter(|t| t.kind == TokenKind::Ident)
                    .last()
            {
                self.embedded_type(offset_span(sym_end + entry.annotation.start, &name.span));
            }
        }
    }

    fn classify_inlined_block(
        &mut self,
        source: &str,
        block: &BlockTree,
        base: usize,
        base_depth: usize,
        literals: &mut Vec<(Range<usize>, Range<usize>, usize)>,
    ) -> Result<(), (i32, String)> {
        self.classify_block(source, block, base, literals);
        let old = literals.len();
        self.expressions(
            source,
            &block.expressions,
            base,
            block.closures_inlined().then_some(block),
            literals,
        );
        for literal in &mut literals[old..] {
            literal.2 = base_depth;
        }
        if block.closures_inlined() {
            for closure in block.closures() {
                let sig_r =
                    base + closure.signature_span().start..base + closure.signature_span().end;
                let body_r = base + closure.body_span().start..base + closure.body_span().end;
                let depth = base_depth + closure.depth() as usize;
                if closure.body().is_some() {
                    if depth >= 128 {
                        return Err((
                            crate::error::REQUEST_FAILED,
                            "source query exceeds 128 nested function scopes".into(),
                        ));
                    }
                    self.classify_header(source, closure.signature(), sig_r.start, literals);
                } else if !literals.iter().any(|(_, existing, _)| *existing == body_r) {
                    literals.push((sig_r, body_r, depth));
                }
            }
        }
        Ok(())
    }

    fn drain_literals(
        &mut self,
        source: &str,
        literals: &mut Vec<(Range<usize>, Range<usize>, usize)>,
    ) -> Result<(), (i32, String)> {
        while let Some((signature, body, depth)) = literals.pop() {
            if body.len() > crate::analysis::budget::MAX_BODY_BYTES
                || signature.len() > crate::analysis::budget::MAX_BYTES
            {
                continue;
            }
            if depth >= 128 {
                return Err((
                    crate::error::REQUEST_FAILED,
                    "source query exceeds 128 nested function scopes".into(),
                ));
            }
            let header = crate::syntax::parse_literal_signature(&source[signature.clone()]);
            self.classify_header(source, &header, signature.start, literals);
            let parsed = BlockTree::parse_with_closures(&source[body.clone()]);
            self.classify_inlined_block(source, &parsed, body.start, depth + 1, literals)?;
        }
        if self.literal_limit {
            return Err((
                crate::error::REQUEST_FAILED,
                "source query exceeds 4096 literal contexts or 64 elision levels".into(),
            ));
        }
        Ok(())
    }

    fn names_in_mut(&mut self, span: Span) -> impl Iterator<Item = &mut TokenName> {
        let slice = &mut self.names[self.active_names.clone()];
        let start = slice.partition_point(|n| n.span[0] < span[0]);
        slice[start..]
            .iter_mut()
            .take_while(move |n| n.span[1] <= span[1])
    }

    fn promote_anonymous_fields(&mut self, span: Span) {
        for name in self.names_in_mut(span) {
            if matches!(name.role, TokenRole::Field) {
                name.role = TokenRole::FieldDeclaration {
                    interface_method: false,
                };
            }
        }
    }

    fn aggregate_names(&mut self, span: Span) {
        for name in self.names_in_mut(span) {
            name.role = TokenRole::Field;
        }
    }

    fn mark(&mut self, span: Span, role: TokenRole) {
        let slice = &mut self.names[self.active_names.clone()];
        if let Ok(idx) = slice.binary_search_by_key(&span[0], |n| n.span[0])
            && slice[idx].span == span
            && (!matches!(slice[idx].role, TokenRole::BlankDeclaration { .. })
                || !matches!(role, TokenRole::Name))
        {
            slice[idx].role = role;
        }
    }

    fn embedded_type(&mut self, span: Span) {
        let slice = &mut self.names[self.active_names.clone()];
        if let Ok(idx) = slice.binary_search_by_key(&span[0], |n| n.span[0])
            && slice[idx].span == span
        {
            let qualifier = match slice[idx].role {
                TokenRole::Type(q) | TokenRole::EmbeddedType(q) => q,
                _ => None,
            };
            slice[idx].role = TokenRole::EmbeddedType(qualifier);
        }
    }

    fn contains_name(&self, span: Span) -> bool {
        let slice = &self.names[self.active_names.clone()];
        let idx = slice.partition_point(|n| n.span[0] < span[0]);
        slice.get(idx).is_some_and(|n| n.span[1] <= span[1])
    }

    fn types(&mut self, references: &[TypeReference], base: usize) {
        for reference in references {
            let qualifier = reference.qualifier.as_ref().map(|q| offset_span(base, q));
            if let Some(q) = qualifier {
                self.mark(q, TokenRole::Namespace);
            }
            self.mark(
                offset_span(base, &reference.name),
                TokenRole::Type(qualifier),
            );
        }
    }

    fn signature_names(&mut self, names: &[SignatureName], base: usize) {
        for name in names {
            let span = offset_span(base, &name.name);
            self.aux_mut().sig_types.push((
                span[0],
                offset_span(base, &name.annotation),
                name.variadic,
            ));
            let role = match name.kind {
                SignatureNameKind::Parameter => TokenRole::Parameter,
                SignatureNameKind::Result => TokenRole::Result,
            };
            self.mark(span, role);
        }
    }

    fn classify_header(
        &mut self,
        source: &str,
        signature: &Signature,
        base: usize,
        literals: &mut Vec<(Range<usize>, Range<usize>, usize)>,
    ) {
        for param in signature
            .receiver
            .iter()
            .chain(&signature.parameters)
            .chain(&signature.results)
            .chain(&signature.type_parameters)
        {
            self.annotate_nested_type(
                source,
                base + param.annotation.start..base + param.annotation.end,
                literals,
            );
        }
        self.types(&signature.type_references, base);
        for (param, role) in signature
            .receiver
            .iter()
            .chain(&signature.parameters)
            .map(|p| (p, TokenRole::Parameter))
            .chain(signature.results.iter().map(|p| (p, TokenRole::Result)))
        {
            if let Some(name) = &param.name {
                self.mark(offset_span(base, name), role);
            }
        }
    }

    fn classify_block(
        &mut self,
        source: &str,
        block: &BlockTree,
        base: usize,
        literals: &mut Vec<(Range<usize>, Range<usize>, usize)>,
    ) {
        for entry in &block.type_parameters {
            for param in &entry.parameters {
                if let Some(name) = &param.name {
                    self.mark(offset_span(base, name), TokenRole::Name);
                }
            }
        }
        for (index, statement) in block.statements.iter().enumerate() {
            if let Some(offset) = block.declaration_equals(crate::syntax::StmtId(index)) {
                self.aux_mut().decl_ops.push((base + offset) as u32);
            }
            match &statement.kind {
                StmtKind::Declaration {
                    names,
                    keyword,
                    annotation,
                    ..
                } => {
                    let kw = source.get(base + keyword.start..base + keyword.end);
                    for name in names {
                        let role = if source.get(base + name.start..base + name.end) == Some("_") {
                            TokenRole::BlankDeclaration {
                                is_type: kw == Some("type"),
                                constant: kw == Some("const"),
                            }
                        } else {
                            TokenRole::Name
                        };
                        self.mark(offset_span(base, name), role);
                    }
                    if let Some(ann) = annotation {
                        self.annotate_nested_type(
                            source,
                            base + ann.start..base + ann.end,
                            literals,
                        );
                    }
                }
                StmtKind::Assignment { left, operator, .. }
                    if source.get(base + operator.start..base + operator.end) == Some(":=") =>
                {
                    for id in left {
                        let expr = &block.expressions[id.0];
                        if matches!(expr.kind, ExprKind::Name)
                            && source.get(base + expr.span.start..base + expr.span.end) == Some("_")
                        {
                            self.mark(
                                offset_span(base, &expr.span),
                                TokenRole::BlankDeclaration {
                                    is_type: false,
                                    constant: false,
                                },
                            );
                        }
                    }
                }
                StmtKind::TypeSwitch { cases, .. } => {
                    for case in cases {
                        if let StmtKind::Case { values, .. } = &block.statements[case.0].kind {
                            for value in values {
                                let span = &block.expressions[value.0].span;
                                if span.len() <= 16 * 1024 {
                                    self.annotate_type(
                                        source,
                                        base + span.start..base + span.end,
                                        literals,
                                    );
                                }
                            }
                        }
                    }
                }
                StmtKind::RangeClause {
                    operator: Some(op), ..
                } => self.aux_mut().decl_ops.push((base + op.start) as u32),
                StmtKind::Label { name, .. }
                | StmtKind::Branch {
                    label: Some(name), ..
                } => self.mark(offset_span(base, name), TokenRole::Ignored),
                _ => {}
            }
        }
        self.types(&block.type_references, base);
    }

    fn mark_composite_keys(
        &mut self,
        expressions: &[Expr],
        elements: &[ExprId],
        base: usize,
        role: TokenRole,
    ) {
        for element in elements {
            if let ExprKind::KeyValue { key, .. } = &expressions[element.0].kind
                && matches!(expressions[key.0].kind, ExprKind::Name)
            {
                self.mark(offset_span(base, &expressions[key.0].span), role);
            }
        }
    }

    fn expressions(
        &mut self,
        source: &str,
        expressions: &[Expr],
        base: usize,
        inlined_block: Option<&BlockTree>,
        literals: &mut Vec<(Range<usize>, Range<usize>, usize)>,
    ) {
        let mut has_composite = false;
        for expression in expressions {
            match &expression.kind {
                ExprKind::Type => self.annotate_nested_type(
                    source,
                    base + expression.span.start..base + expression.span.end,
                    literals,
                ),
                ExprKind::Name => self.mark(offset_span(base, &expression.span), TokenRole::Name),
                ExprKind::Selector { operand, field } => {
                    let original = &expressions[operand.0].span;
                    let mut op = &expressions[operand.0];
                    while let ExprKind::Parenthesized { expression } = op.kind {
                        op = &expressions[expression.0];
                    }
                    let role = if matches!(op.kind, ExprKind::Name) {
                        TokenRole::Member(Some(offset_span(base, &op.span)))
                    } else {
                        TokenRole::ExpressionMember(offset_span(base, original))
                    };
                    self.mark(offset_span(base, field), role);
                }
                ExprKind::FunctionLiteral { signature, body } => {
                    if inlined_block.is_some_and(|b| b.closure_at(signature, body).is_some()) {
                        continue;
                    }
                    let body_r = base + body.start..base + body.end;
                    if !literals.iter().any(|(_, existing, _)| *existing == body_r) {
                        literals.push((base + signature.start..base + signature.end, body_r, 0));
                    }
                }
                ExprKind::Composite {
                    literal_type: Some(ty),
                    elements,
                } => {
                    has_composite = true;
                    let ann = &expressions[ty.0];
                    let anon_struct = matches!(ann.kind, ExprKind::Type)
                        && source
                            .get(base + ann.span.start..base + ann.span.end)
                            .and_then(|text| Lexer::new(text).next())
                            .is_some_and(|t| t.kind == TokenKind::Struct);
                    if matches!(
                        ann.kind,
                        ExprKind::Name | ExprKind::Selector { .. } | ExprKind::Index { .. }
                    ) || anon_struct
                    {
                        let role = TokenRole::LiteralKey(offset_span(base, &ann.span));
                        self.mark_composite_keys(expressions, elements, base, role);
                    }
                }
                _ => {}
            }
        }
        if has_composite {
            self.literal_elements(expressions, base);
        }
    }

    fn literal_elements(&mut self, expressions: &[Expr], base: usize) {
        let mut contexts: FxHashMap<(u32, bool), u32> = FxHashMap::default();
        for (id, expression) in expressions.iter().enumerate() {
            let ExprKind::Composite {
                literal_type: Some(ty),
                elements,
            } = &expression.kind
            else {
                continue;
            };
            if !elided_children(expressions, elements)
                .any(|(child, _)| self.contains_name(offset_span(base, &expressions[child.0].span)))
            {
                continue;
            }
            if self.literal_types.len() >= 4096 {
                self.literal_limit = true;
                return;
            }
            let context = self.literal_types.len() as u32;
            self.literal_types.push(LiteralType::Explicit(offset_span(
                base,
                &expressions[ty.0].span,
            )));
            let mut pending = vec![(ExprId(id), context, 0usize)];
            while let Some((id, context, depth)) = pending.pop() {
                let ExprKind::Composite {
                    literal_type,
                    elements,
                } = &expressions[id.0].kind
                else {
                    continue;
                };
                if literal_type.is_none() {
                    self.mark_composite_keys(
                        expressions,
                        elements,
                        base,
                        TokenRole::LiteralElementKey(context),
                    );
                }
                if depth >= 64 {
                    self.literal_limit |= elided_children(expressions, elements).next().is_some();
                    continue;
                }
                for (child, key) in elided_children(expressions, elements) {
                    if !self.contains_name(offset_span(base, &expressions[child.0].span)) {
                        continue;
                    }
                    let next = match contexts.get(&(context, key)) {
                        Some(&next) => next,
                        None => {
                            if self.literal_types.len() >= 4096 {
                                self.literal_limit = true;
                                return;
                            }
                            let next = self.literal_types.len() as u32;
                            self.literal_types.push(LiteralType::Element {
                                container: context,
                                key,
                            });
                            contexts.insert((context, key), next);
                            next
                        }
                    };
                    pending.push((child, next, depth + 1));
                }
            }
        }
    }

    fn annotate_nested_type(
        &mut self,
        source: &str,
        span: Range<usize>,
        literals: &mut Vec<(Range<usize>, Range<usize>, usize)>,
    ) {
        if source
            .get(span.clone())
            .is_some_and(needs_nested_type_parse)
        {
            self.annotate_type(source, span, literals);
        }
    }

    fn annotate_type(
        &mut self,
        source: &str,
        span: Range<usize>,
        literals: &mut Vec<(Range<usize>, Range<usize>, usize)>,
    ) {
        let Some(slice) = source.get(span.clone()) else {
            return;
        };
        let parsed = crate::syntax::parse_type(slice);
        if parsed.diagnostics.is_empty() {
            self.aggregate_names([span.start as u32, span.end as u32]);
            self.types(&parsed.references, span.start);
            self.aggregate_embedded(&parsed, span.start);
            self.expressions(source, &parsed.expressions, span.start, None, literals);
            self.signature_names(&parsed.signature_names, span.start);
        }
    }

    fn aggregate_embedded(&mut self, parsed: &TypeSyntax, base: usize) {
        for field in &parsed.fields {
            if field.embedded {
                self.embedded_type(offset_span(base, &field.name));
            }
        }
    }

    fn generic_type(&mut self, source: &str, start: usize, end: usize) -> usize {
        let Some(parameters) = source
            .get(start..end)
            .and_then(crate::syntax::type_parameter_end)
            .filter(|&len| len <= 16 * 1024)
        else {
            return start;
        };
        let limit = start + parameters;
        let sig = crate::syntax::parse_type_parameters(&source[start..limit]);
        if !sig.diagnostics.is_empty() {
            return limit;
        }
        let mut literals = Vec::new();
        for param in &sig.type_parameters {
            self.annotate_nested_type(
                source,
                start + param.annotation.start..start + param.annotation.end,
                &mut literals,
            );
        }
        self.types(&sig.type_references, start);
        limit
    }
}

fn needs_nested_type_parse(slice: &str) -> bool {
    let bytes = slice.as_bytes();
    bytes.iter().enumerate().any(|(i, &b)| match b {
        b'{' | b'(' => true,
        b'[' => bytes.get(i + 1) != Some(&b']'),
        _ => false,
    })
}

fn elided_children<'a>(
    expressions: &'a [Expr],
    elements: &'a [ExprId],
) -> impl Iterator<Item = (ExprId, bool)> + 'a {
    elements
        .iter()
        .flat_map(|el| match expressions[el.0].kind {
            ExprKind::KeyValue { key, value } => [Some((key, true)), Some((value, false))],
            _ => [None, Some((*el, false))],
        })
        .flatten()
}

fn declaration_assignment(source: &str) -> Option<usize> {
    let mut depth = 0usize;
    for token in Lexer::new(source) {
        match token.kind {
            TokenKind::Assign if depth == 0 => return Some(token.span.start),
            TokenKind::LParen | TokenKind::LBrack | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBrack | TokenKind::RBrace => {
                depth = depth.checked_sub(1)?
            }
            _ => {}
        }
    }
    None
}
