//! Single-pass AST lowering of interface literals, constraints, unions, and terms.
use super::Method;
use crate::analysis::engine::types::lower::{TypeLowerCtx, default_const_eval};
use crate::analysis::engine::types::ty::Term;
use crate::analysis::engine::types::{
    CheckOutcome, MAX_BYTES, MAX_DEPTH, Ty, TypeArena, TypeId, UnknownReason, sets,
};
use crate::fxhash::FxHashSet;
use crate::syntax::{InterfaceMemberNode, TypeNodeId, TypeSyntax, TypeTreeKind};
use std::ops::Range;
use std::path::Path;

fn unwrap_parens(parsed: &TypeSyntax, mut node_id: TypeNodeId) -> CheckOutcome<TypeNodeId> {
    let mut unwrap_depth = 0;
    while let Some(node) = parsed.tree_node(node_id) {
        match node.kind {
            TypeTreeKind::Parenthesized(inner) => {
                unwrap_depth += 1;
                if unwrap_depth >= MAX_DEPTH {
                    return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
                }
                node_id = inner;
            }
            _ => break,
        }
    }
    CheckOutcome::Ok(node_id)
}

macro_rules! try_outcome {
    ($expr:expr) => {
        match $expr {
            CheckOutcome::Ok(val) => val,
            CheckOutcome::Invalid(()) => return CheckOutcome::Invalid(()),
            CheckOutcome::Unknown(reason) => return CheckOutcome::Unknown(reason),
        }
    };
}

impl<'a> TypeArena<'a> {
    fn is_env_type_param(&self, environment: &[(&str, TypeId)], name: &str) -> bool {
        environment
            .iter()
            .find(|(n, _)| *n == name)
            .is_some_and(|(_, ty)| matches!(self.node(*ty), Some(Ty::TypeParam(_))))
    }

    fn has_underlying_type(&mut self, unaliased: TypeId) -> bool {
        if self.named_info(unaliased).is_some() {
            self.expand_origin_rhs(unaliased).is_some()
        } else {
            self.underlying(unaliased).is_some()
        }
    }

    /// Parse a type parameter constraint (bare term, union, `any`, `comparable`,
    /// named interface, or interface literal) into a single unified interface `TypeId`.
    pub(in crate::analysis::engine::types) fn parse_constraint_checked(
        &mut self,
        origin: &Path,
        source: &str,
        file_offset: Option<usize>,
        environment: &[(&str, TypeId)],
        depth: usize,
    ) -> CheckOutcome<TypeId> {
        if self.step().is_none() || depth >= MAX_DEPTH || source.len() > MAX_BYTES {
            return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
        }
        let Some(origin) = self.workspace_origin(origin) else {
            return CheckOutcome::Unknown(UnknownReason::MissingMetadata);
        };
        let parsed = crate::syntax::parse_constraint(source);
        if parsed.tree_overflowed() {
            return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
        }
        if !parsed.diagnostics.is_empty() {
            return CheckOutcome::Unknown(UnknownReason::SyntaxError);
        }
        let Some(root) = parsed.root() else {
            return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
        };
        let mut eval = default_const_eval;
        let mut ctx = TypeLowerCtx {
            origin,
            source,
            parsed: &parsed,
            file_offset,
            environment,
            const_eval: &mut eval,
        };
        self.lower_constraint_node(origin, &mut ctx, root, depth)
    }

    fn store_type_elem_interface(
        &mut self,
        origin: &'a Path,
        elem: TypeId,
    ) -> CheckOutcome<TypeId> {
        match self.store_interface_nodes(origin, Vec::new(), vec![elem], true, false, true, false) {
            Some(id) => CheckOutcome::Ok(id),
            None => CheckOutcome::Unknown(UnknownReason::BudgetExceeded),
        }
    }

    fn lower_union_or_approx(
        &mut self,
        origin: &'a Path,
        ctx: &mut TypeLowerCtx<'_, '_, 'a>,
        node_id: TypeNodeId,
        terms: Option<Range<u32>>,
        depth: usize,
    ) -> CheckOutcome<TypeId> {
        let lowered = if let Some(terms) = terms {
            let term_ids = ctx.parsed.type_node_list(terms);
            if term_ids.len() > sets::MAX_TERMS {
                return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
            }
            let mut out = Vec::with_capacity(term_ids.len());
            for &term_id in term_ids {
                try_outcome!(self.lower_union_term_list(origin, ctx, term_id, depth + 1, &mut out));
            }
            out
        } else {
            vec![try_outcome!(self.lower_single_term(
                origin,
                ctx,
                node_id,
                depth + 1
            ))]
        };
        match self.store_union(lowered) {
            Some(union_ty) => CheckOutcome::Ok(union_ty),
            None => CheckOutcome::Unknown(UnknownReason::BudgetExceeded),
        }
    }

    fn lower_constraint_node(
        &mut self,
        origin: &'a Path,
        ctx: &mut TypeLowerCtx<'_, '_, 'a>,
        node_id: TypeNodeId,
        depth: usize,
    ) -> CheckOutcome<TypeId> {
        if depth >= MAX_DEPTH {
            return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
        }
        let node_id = try_outcome!(unwrap_parens(ctx.parsed, node_id));
        let Some(node) = ctx.parsed.tree_node(node_id) else {
            return CheckOutcome::Unknown(UnknownReason::SyntaxError);
        };
        let Some(text) = ctx.source.get(node.byte_range()) else {
            return CheckOutcome::Unknown(UnknownReason::SyntaxError);
        };
        match node.kind {
            TypeTreeKind::Missing => CheckOutcome::Unknown(UnknownReason::SyntaxError),
            TypeTreeKind::Union { ref terms } => {
                let union_ty = try_outcome!(self.lower_union_or_approx(
                    origin,
                    ctx,
                    node_id,
                    Some(terms.clone()),
                    depth
                ));
                self.store_type_elem_interface(origin, union_ty)
            }
            TypeTreeKind::Approx(_) => {
                let union_ty =
                    try_outcome!(self.lower_union_or_approx(origin, ctx, node_id, None, depth));
                self.store_type_elem_interface(origin, union_ty)
            }
            TypeTreeKind::Interface { ref members } => {
                self.lower_interface_members_checked(origin, ctx, members.clone(), depth + 1)
            }
            TypeTreeKind::Name { .. }
                if matches!(text, "any" | "comparable")
                    && self.universe_constraint(origin, text, ctx.environment) == Some(true) =>
            {
                let id = if text == "comparable" {
                    self.builtin_comparable_interface(origin)
                } else {
                    self.builtin_interface(origin, false)
                };
                match id {
                    Some(id) => CheckOutcome::Ok(id),
                    None => CheckOutcome::Unknown(UnknownReason::BudgetExceeded),
                }
            }
            _ => {
                if self.is_env_type_param(ctx.environment, text) {
                    return CheckOutcome::Invalid(());
                }
                let ty = try_outcome!(self.lower_type_tree_node(ctx, node_id, depth + 1));
                match self.interface_constructor(ty) {
                    Some(true) => CheckOutcome::Ok(ty),
                    Some(false) => {
                        let Some(unaliased) = self.unalias(ty) else {
                            return CheckOutcome::Unknown(UnknownReason::MissingMetadata);
                        };
                        if matches!(self.node(unaliased), Some(Ty::TypeParam(_))) {
                            return CheckOutcome::Invalid(());
                        }
                        if !self.has_underlying_type(unaliased) {
                            return CheckOutcome::Unknown(UnknownReason::MissingMetadata);
                        }
                        self.store_type_elem_interface(origin, unaliased)
                    }
                    None => CheckOutcome::Unknown(UnknownReason::MissingMetadata),
                }
            }
        }
    }

    pub(in crate::analysis::engine::types) fn lower_interface_members_checked(
        &mut self,
        origin: &'a Path,
        ctx: &mut TypeLowerCtx<'_, '_, 'a>,
        members_range: Range<u32>,
        depth: usize,
    ) -> CheckOutcome<TypeId> {
        if depth >= MAX_DEPTH {
            return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
        }
        let mut methods = Vec::new();
        let mut embeddeds = Vec::new();
        let mut has_type_elements = false;
        let mut comparable = false;
        let mut explicit = FxHashSet::default();
        for member in ctx.parsed.interface_members(members_range) {
            match member {
                InterfaceMemberNode::Method {
                    name: name_span,
                    sig,
                } => {
                    let name_range = name_span.start as usize..name_span.end as usize;
                    let Some(name) = ctx.source.get(name_range.clone()) else {
                        return CheckOutcome::Unknown(UnknownReason::SyntaxError);
                    };
                    if name == "_" || !explicit.insert(name) {
                        return CheckOutcome::Invalid(());
                    }
                    let signature = match self.lower_sig_node_checked(ctx, *sig, depth + 1) {
                        CheckOutcome::Ok(sig_ty) => sig_ty,
                        CheckOutcome::Invalid(()) => {
                            return CheckOutcome::Unknown(UnknownReason::Unsupported);
                        }
                        CheckOutcome::Unknown(reason) => return CheckOutcome::Unknown(reason),
                    };
                    let selection = ctx
                        .file_offset
                        .and_then(|base| {
                            Some([
                                u32::try_from(base + name_range.start).ok()?,
                                u32::try_from(base + name_range.end).ok()?,
                            ])
                        })
                        .unwrap_or([0, 0]);
                    methods.push(Method {
                        name: name.to_owned(),
                        origin,
                        signature,
                        declared_on: None,
                        selection,
                        builtin: false,
                    });
                }
                InterfaceMemberNode::Embedded(emb_node) => {
                    try_outcome!(self.lower_interface_embedded_node(
                        origin,
                        ctx,
                        *emb_node,
                        depth + 1,
                        &mut methods,
                        &mut embeddeds,
                        &mut has_type_elements,
                        &mut comparable,
                    ));
                }
            }
            if methods.len() > self.active_node_limit()
                || embeddeds.len() > self.active_node_limit()
            {
                return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
            }
        }
        self.store_unified_interface_checked(
            origin,
            methods,
            embeddeds,
            has_type_elements,
            comparable,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_interface_embedded_node(
        &mut self,
        origin: &'a Path,
        ctx: &mut TypeLowerCtx<'_, '_, 'a>,
        node_id: TypeNodeId,
        depth: usize,
        methods: &mut Vec<Method<'a>>,
        embeddeds: &mut Vec<TypeId>,
        has_type_elements: &mut bool,
        comparable: &mut bool,
    ) -> CheckOutcome<()> {
        if depth >= MAX_DEPTH {
            return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
        }
        let node_id = try_outcome!(unwrap_parens(ctx.parsed, node_id));
        let Some(node) = ctx.parsed.tree_node(node_id) else {
            return CheckOutcome::Unknown(UnknownReason::SyntaxError);
        };
        let Some(text) = ctx.source.get(node.byte_range()) else {
            return CheckOutcome::Unknown(UnknownReason::SyntaxError);
        };
        match node.kind {
            TypeTreeKind::Missing => CheckOutcome::Unknown(UnknownReason::SyntaxError),
            TypeTreeKind::Union { ref terms } => {
                *has_type_elements = true;
                embeddeds.push(try_outcome!(self.lower_union_or_approx(
                    origin,
                    ctx,
                    node_id,
                    Some(terms.clone()),
                    depth
                )));
                CheckOutcome::Ok(())
            }
            TypeTreeKind::Approx(_) => {
                *has_type_elements = true;
                embeddeds.push(try_outcome!(
                    self.lower_union_or_approx(origin, ctx, node_id, None, depth)
                ));
                CheckOutcome::Ok(())
            }
            TypeTreeKind::Name { .. }
                if matches!(text, "any" | "comparable")
                    && self.universe_constraint(origin, text, ctx.environment) == Some(true) =>
            {
                if text == "comparable" {
                    *comparable = true;
                    *has_type_elements = true;
                }
                CheckOutcome::Ok(())
            }
            _ => {
                if self.is_env_type_param(ctx.environment, text) {
                    return CheckOutcome::Invalid(());
                }
                let ty = try_outcome!(self.lower_type_tree_node(ctx, node_id, depth + 1));
                match self.interface_constructor(ty) {
                    Some(true) => {
                        let Some(under) = self.underlying(ty) else {
                            return CheckOutcome::Unknown(UnknownReason::MissingMetadata);
                        };
                        let Some(iface) = self.interface_data(under).cloned() else {
                            return CheckOutcome::Unknown(UnknownReason::Unsupported);
                        };
                        methods.extend(self.methods_slice(under, iface.methods).iter().cloned());
                        *comparable |= iface.comparable;
                        *has_type_elements |= iface.has_type_elements;
                        if iface.has_type_elements
                            || iface.comparable
                            || !iface.embeddeds.is_empty()
                        {
                            embeddeds.push(ty);
                        }
                        CheckOutcome::Ok(())
                    }
                    Some(false) => {
                        let Some(unaliased) = self.unalias(ty) else {
                            return CheckOutcome::Unknown(UnknownReason::MissingMetadata);
                        };
                        if matches!(self.node(unaliased), Some(Ty::TypeParam(_))) {
                            return CheckOutcome::Invalid(());
                        }
                        *has_type_elements = true;
                        embeddeds.push(ty);
                        CheckOutcome::Ok(())
                    }
                    None => CheckOutcome::Unknown(UnknownReason::MissingMetadata),
                }
            }
        }
    }

    fn lower_union_term_list(
        &mut self,
        origin: &'a Path,
        ctx: &mut TypeLowerCtx<'_, '_, 'a>,
        node_id: TypeNodeId,
        depth: usize,
        out: &mut Vec<Term>,
    ) -> CheckOutcome<()> {
        if depth >= MAX_DEPTH {
            return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
        }
        let node_id = try_outcome!(unwrap_parens(ctx.parsed, node_id));
        if let Some(TypeTreeKind::Union { terms }) = ctx.parsed.tree_node(node_id).map(|n| &n.kind)
        {
            for &sub_id in ctx.parsed.type_node_list(terms.clone()) {
                try_outcome!(self.lower_union_term_list(origin, ctx, sub_id, depth + 1, out));
                if out.len() > sets::MAX_TERMS {
                    return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
                }
            }
            return CheckOutcome::Ok(());
        }
        let term = try_outcome!(self.lower_single_term(origin, ctx, node_id, depth + 1));
        if out.len() >= sets::MAX_TERMS {
            return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
        }
        out.push(term);
        CheckOutcome::Ok(())
    }

    fn lower_single_term(
        &mut self,
        origin: &'a Path,
        ctx: &mut TypeLowerCtx<'_, '_, 'a>,
        mut node_id: TypeNodeId,
        depth: usize,
    ) -> CheckOutcome<Term> {
        if depth >= MAX_DEPTH {
            return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
        }
        let mut approximate = false;
        loop {
            node_id = try_outcome!(unwrap_parens(ctx.parsed, node_id));
            match ctx.parsed.tree_node(node_id).map(|n| &n.kind) {
                Some(TypeTreeKind::Approx(inner)) if !approximate => {
                    approximate = true;
                    node_id = *inner;
                }
                Some(TypeTreeKind::Approx(_)) => {
                    return CheckOutcome::Unknown(UnknownReason::SyntaxError);
                }
                _ => break,
            }
        }
        let Some(node) = ctx.parsed.tree_node(node_id) else {
            return CheckOutcome::Unknown(UnknownReason::SyntaxError);
        };
        let Some(term_str) = ctx.source.get(node.byte_range()) else {
            return CheckOutcome::Unknown(UnknownReason::SyntaxError);
        };
        if matches!(node.kind, TypeTreeKind::Name { .. })
            && matches!(term_str, "any" | "comparable")
            && self.universe_constraint(origin, term_str, ctx.environment) == Some(true)
        {
            if approximate || term_str == "comparable" {
                return CheckOutcome::Invalid(());
            }
            return match self.builtin_interface(origin, false) {
                Some(ty) => CheckOutcome::Ok(Term {
                    ty,
                    approximate: false,
                }),
                None => CheckOutcome::Unknown(UnknownReason::BudgetExceeded),
            };
        }
        if self.is_env_type_param(ctx.environment, term_str) {
            return CheckOutcome::Invalid(());
        }
        if let TypeTreeKind::Interface { ref members } = node.kind {
            if approximate {
                return CheckOutcome::Invalid(());
            }
            let iface = try_outcome!(self.lower_interface_members_checked(
                origin,
                ctx,
                members.clone(),
                depth + 1
            ));
            return CheckOutcome::Ok(Term {
                ty: iface,
                approximate: false,
            });
        }
        let ty = try_outcome!(self.lower_type_tree_node(ctx, node_id, depth + 1));
        let Some(is_iface) = self.interface_constructor(ty) else {
            return CheckOutcome::Unknown(UnknownReason::MissingMetadata);
        };
        if is_iface {
            if approximate {
                return CheckOutcome::Invalid(());
            }
            return CheckOutcome::Ok(Term {
                ty,
                approximate: false,
            });
        }
        let Some(unaliased) = self.unalias(ty) else {
            return CheckOutcome::Unknown(UnknownReason::MissingMetadata);
        };
        if matches!(self.node(unaliased), Some(Ty::TypeParam(_)))
            || (approximate && matches!(self.node(unaliased), Some(Ty::Named { .. })))
        {
            return CheckOutcome::Invalid(());
        }
        if !self.has_underlying_type(unaliased) {
            return CheckOutcome::Unknown(UnknownReason::MissingMetadata);
        }
        CheckOutcome::Ok(Term {
            ty: unaliased,
            approximate,
        })
    }
}
