//! Single-pass AST-driven type lowering from [`crate::syntax::TypeSyntax`] to compacted [`Ty`] nodes.
use super::{
    BasicKind, CheckOutcome, Direction, MAX_BYTES, MAX_DEPTH, Mode, Operand, Ty, TypeArena, TypeId,
    UnknownReason,
};
use crate::analysis::engine::obj::DeclId;
use crate::analysis::engine::resolve::TypeNameLookup;
use crate::syntax::{
    ChanDir, ExprId, ExprKind, Lexer, TokenKind, TypeNodeId, TypeSyntax, TypeTreeKind,
};
use std::path::Path;

/// Callback for evaluating non-literal `[N]T` array-length expressions during
/// single-pass [`TypeSyntax`] lowering, backed by `DeclResolver` / `RegionChecker`.
pub(crate) type ConstExprEval<'e, 'a> =
    &'e mut dyn FnMut(&mut TypeArena<'a>, &Path, &str, &TypeSyntax, ExprId) -> Option<Operand>;

pub(super) fn default_const_eval<'a>(
    arena: &mut TypeArena<'a>,
    origin: &Path,
    source: &str,
    parsed: &TypeSyntax,
    expr_id: ExprId,
) -> Option<Operand> {
    arena.step()?;
    crate::analysis::engine::check::decls::eval_package_const_expr(
        arena, origin, source, parsed, expr_id,
    )
}

/// Shared context for single-pass [`TypeSyntax`] lowering.
pub(super) struct TypeLowerCtx<'c, 'e, 'a> {
    pub(super) origin: &'c Path,
    pub(super) source: &'c str,
    pub(super) parsed: &'c TypeSyntax,
    pub(super) file_offset: Option<usize>,
    pub(super) environment: &'c [(&'c str, TypeId)],
    pub(super) const_eval: ConstExprEval<'e, 'a>,
}

macro_rules! try_lower {
    ($expr:expr) => {
        match $expr {
            CheckOutcome::Ok(val) => val,
            other => return other,
        }
    };
}

impl<'a> TypeArena<'a> {
    pub(super) fn workspace_origin(&self, origin: &Path) -> Option<&'a Path> {
        self.workspace
            .files
            .get_key_value(origin)
            .map(|(p, _)| p.as_path())
    }

    fn resolve_type_name(&mut self, origin: &Path, name: &str) -> TypeNameLookup<'a> {
        self.env_cache
            .resolve_type_name(self.workspace, origin, name)
    }

    pub(crate) fn parse_checked(&mut self, origin: &Path, source: &str) -> CheckOutcome<TypeId> {
        self.parse_in_checked(origin, source, None, &[])
    }

    pub(crate) fn parse(&mut self, origin: &Path, source: &str) -> Option<TypeId> {
        self.parse_in(origin, source, &[])
    }

    pub(crate) fn parse_in(
        &mut self,
        origin: &Path,
        source: &str,
        environment: &[(&str, TypeId)],
    ) -> Option<TypeId> {
        self.parse_in_internal(origin, source, None, environment)
    }

    pub(crate) fn parse_in_at(
        &mut self,
        origin: &Path,
        source: &str,
        file_offset: usize,
        environment: &[(&str, TypeId)],
    ) -> Option<TypeId> {
        self.parse_in_internal(origin, source, Some(file_offset), environment)
    }

    pub(crate) fn builtin_type(&mut self, origin: &Path, name: &str) -> Option<TypeId> {
        match name {
            "any" => self.builtin_interface(origin, false),
            "error" => self.builtin_interface(origin, true),
            _ => BasicKind::named(name).and_then(|kind| self.basic(kind)),
        }
    }

    pub(super) fn parse_in_internal(
        &mut self,
        origin: &Path,
        source: &str,
        file_offset: Option<usize>,
        environment: &[(&str, TypeId)],
    ) -> Option<TypeId> {
        self.parse_in_checked(origin, source, file_offset, environment)
            .ok()
    }

    pub(super) fn parse_in_checked(
        &mut self,
        origin: &Path,
        source: &str,
        file_offset: Option<usize>,
        environment: &[(&str, TypeId)],
    ) -> CheckOutcome<TypeId> {
        let mut eval = default_const_eval;
        self.parse_in_checked_with_eval(origin, source, file_offset, environment, &mut eval)
    }

    pub(super) fn parse_in_checked_with_eval(
        &mut self,
        origin: &Path,
        source: &str,
        file_offset: Option<usize>,
        environment: &[(&str, TypeId)],
        const_eval: ConstExprEval<'_, 'a>,
    ) -> CheckOutcome<TypeId> {
        if source.len() > MAX_BYTES {
            return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
        }
        let parsed = crate::syntax::parse_type(source);
        self.lower_type_syntax_with_eval(
            origin,
            source,
            &parsed,
            file_offset,
            environment,
            const_eval,
        )
    }

    pub(super) fn lower_type_syntax_checked(
        &mut self,
        origin: &Path,
        source: &str,
        parsed: &TypeSyntax,
        file_offset: Option<usize>,
        environment: &[(&str, TypeId)],
    ) -> CheckOutcome<TypeId> {
        let mut eval = default_const_eval;
        self.lower_type_syntax_with_eval(
            origin,
            source,
            parsed,
            file_offset,
            environment,
            &mut eval,
        )
    }

    pub(crate) fn lower_type_syntax_with_eval(
        &mut self,
        origin: &Path,
        source: &str,
        parsed: &TypeSyntax,
        file_offset: Option<usize>,
        environment: &[(&str, TypeId)],
        const_eval: ConstExprEval<'_, 'a>,
    ) -> CheckOutcome<TypeId> {
        if source.len() > MAX_BYTES || parsed.tree_overflowed() {
            return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
        }
        if !parsed.diagnostics.is_empty() {
            return CheckOutcome::Unknown(UnknownReason::SyntaxError);
        }
        let Some(root) = parsed.root() else {
            return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
        };
        let mut ctx = TypeLowerCtx {
            origin,
            source,
            parsed,
            file_offset,
            environment,
            const_eval,
        };
        self.lower_type_tree_node(&mut ctx, root, 0)
    }

    /// Lower one specific node inside an already-parsed [`TypeSyntax`] tree
    /// (e.g. a struct field or signature parameter) without re-parsing source.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn lower_type_node_with_eval(
        &mut self,
        origin: &Path,
        source: &str,
        parsed: &TypeSyntax,
        node_id: TypeNodeId,
        file_offset: Option<usize>,
        environment: &[(&str, TypeId)],
        const_eval: ConstExprEval<'_, 'a>,
    ) -> CheckOutcome<TypeId> {
        if source.len() > MAX_BYTES || parsed.tree_overflowed() {
            return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
        }
        let mut ctx = TypeLowerCtx {
            origin,
            source,
            parsed,
            file_offset,
            environment,
            const_eval,
        };
        self.lower_type_tree_node(&mut ctx, node_id, 0)
    }

    pub(super) fn lower_type_tree_node(
        &mut self,
        ctx: &mut TypeLowerCtx<'_, '_, 'a>,
        node_id: TypeNodeId,
        depth: usize,
    ) -> CheckOutcome<TypeId> {
        if depth >= MAX_DEPTH {
            return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
        }
        let Some(node) = ctx.parsed.tree_node(node_id) else {
            return CheckOutcome::Unknown(UnknownReason::SyntaxError);
        };

        let ty = match &node.kind {
            TypeTreeKind::Missing => {
                return CheckOutcome::Unknown(UnknownReason::SyntaxError);
            }
            TypeTreeKind::Parenthesized(inner) => {
                return self.lower_type_tree_node(ctx, *inner, depth + 1);
            }
            TypeTreeKind::Pointer(inner) => Ty::Pointer(try_lower!(self.lower_type_tree_node(
                ctx,
                *inner,
                depth + 1
            ))),
            TypeTreeKind::Slice(inner) => Ty::Slice(try_lower!(self.lower_type_tree_node(
                ctx,
                *inner,
                depth + 1
            ))),
            TypeTreeKind::Array { len_expr, elem } => {
                let element = try_lower!(self.lower_type_tree_node(ctx, *elem, depth + 1));
                let Some(expr_id) = *len_expr else {
                    return CheckOutcome::Unknown(UnknownReason::Unsupported);
                };
                let Some(length) = self.eval_const_array_length(ctx, expr_id) else {
                    return CheckOutcome::Unknown(UnknownReason::Unsupported);
                };
                let Some(int_bits) = self.integer_bits() else {
                    return CheckOutcome::Unknown(UnknownReason::MissingMetadata);
                };
                let maximum = (1_u64 << (int_bits - 1)) - 1;
                if length > maximum {
                    return CheckOutcome::Invalid(());
                }
                Ty::Array { length, element }
            }
            TypeTreeKind::Map { key, value } => {
                let key = try_lower!(self.lower_type_tree_node(ctx, *key, depth + 1));
                if !self.mode.is_symbolic() && self.comparable(key, depth + 1) == Some(false) {
                    return CheckOutcome::Invalid(());
                }
                let value = try_lower!(self.lower_type_tree_node(ctx, *value, depth + 1));
                Ty::Map { key, value }
            }
            TypeTreeKind::Chan { dir, elem } => {
                let direction = match dir {
                    ChanDir::Send => Direction::Send,
                    ChanDir::Recv => Direction::Receive,
                    ChanDir::Both => Direction::Both,
                };
                let element = try_lower!(self.lower_type_tree_node(ctx, *elem, depth + 1));
                Ty::Chan { direction, element }
            }
            TypeTreeKind::Func(sig_id) => {
                return self.lower_sig_node_checked(ctx, *sig_id, depth + 1);
            }
            TypeTreeKind::Struct { fields } => {
                return self.lower_struct_fields_checked(ctx, fields.clone(), depth + 1);
            }
            TypeTreeKind::Interface { members } => {
                let Some(origin_path) = self.workspace_origin(ctx.origin) else {
                    return CheckOutcome::Unknown(UnknownReason::MissingMetadata);
                };
                return self.lower_interface_members_checked(
                    origin_path,
                    ctx,
                    members.clone(),
                    depth + 1,
                );
            }
            TypeTreeKind::Name { .. } | TypeTreeKind::Qualified { .. } => {
                return self.lower_named_or_instantiated(ctx, node_id, &[], depth);
            }
            TypeTreeKind::Instantiation { base, args } => {
                let arg_ids = ctx.parsed.type_node_list(args.clone());
                if arg_ids.is_empty() {
                    return CheckOutcome::Unknown(UnknownReason::SyntaxError);
                }
                return self.lower_named_or_instantiated(ctx, *base, arg_ids, depth);
            }
            TypeTreeKind::Union { .. } | TypeTreeKind::Approx(_) => {
                return CheckOutcome::Unknown(UnknownReason::SyntaxError);
            }
        };
        match self.push(ty) {
            Some(id) => CheckOutcome::Ok(id),
            None => CheckOutcome::Unknown(UnknownReason::BudgetExceeded),
        }
    }

    fn lower_named_or_instantiated(
        &mut self,
        ctx: &mut TypeLowerCtx<'_, '_, 'a>,
        base_id: TypeNodeId,
        arg_ids: &[TypeNodeId],
        depth: usize,
    ) -> CheckOutcome<TypeId> {
        let Some(base_node) = ctx.parsed.tree_node(base_id) else {
            return CheckOutcome::Unknown(UnknownReason::SyntaxError);
        };
        let is_unqualified = match base_node.kind {
            TypeTreeKind::Name { .. } => true,
            TypeTreeKind::Qualified { .. } => false,
            _ => return CheckOutcome::Unknown(UnknownReason::SyntaxError),
        };
        let Some(name) = ctx.source.get(base_node.byte_range()) else {
            return CheckOutcome::Unknown(UnknownReason::SyntaxError);
        };
        if name == "_" {
            return CheckOutcome::Unknown(UnknownReason::SyntaxError);
        }
        let has_args = !arg_ids.is_empty();
        if is_unqualified
            && let Some((_, ty)) = ctx.environment.iter().find(|(param, _)| *param == name)
        {
            return if has_args {
                CheckOutcome::Invalid(())
            } else {
                CheckOutcome::Ok(*ty)
            };
        }
        let Some(declaration) = self.resolve_type_name(ctx.origin, name) else {
            return CheckOutcome::Unknown(UnknownReason::MissingMetadata);
        };
        if declaration.is_none() && matches!(name, "any" | "error") {
            if has_args {
                return CheckOutcome::Invalid(());
            }
            return match self.builtin_interface(ctx.origin, name == "error") {
                Some(ty) => CheckOutcome::Ok(ty),
                None => CheckOutcome::Unknown(UnknownReason::BudgetExceeded),
            };
        }
        if declaration.is_none()
            && let Some(kind) = BasicKind::named(name)
        {
            if has_args {
                return CheckOutcome::Invalid(());
            }
            return match self.push(Ty::Basic(kind)) {
                Some(id) => CheckOutcome::Ok(id),
                None => CheckOutcome::Unknown(UnknownReason::BudgetExceeded),
            };
        }
        let Some(DeclId { file, symbol }) = declaration else {
            return CheckOutcome::Unknown(UnknownReason::MissingMetadata);
        };
        if symbol.name == "Pointer" && self.workspace.import_path(file).as_deref() == Some("unsafe")
        {
            if has_args {
                return CheckOutcome::Invalid(());
            }
            return match self.basic(BasicKind::UnsafePointer) {
                Some(ty) => CheckOutcome::Ok(ty),
                None => CheckOutcome::Unknown(UnknownReason::BudgetExceeded),
            };
        }
        if !self.mode.is_symbolic()
            && matches!(symbol.name.as_str(), "ArbitraryType" | "IntegerType")
            && self.workspace.import_path(file).as_deref() == Some("unsafe")
        {
            return CheckOutcome::Unknown(UnknownReason::Unsupported);
        }
        let mut arguments = Vec::with_capacity(arg_ids.len());
        for &arg_id in arg_ids {
            if arguments.len() >= self.active_node_limit() {
                return CheckOutcome::Unknown(UnknownReason::BudgetExceeded);
            }
            arguments.push(try_lower!(self.lower_type_tree_node(
                ctx,
                arg_id,
                depth + 1
            )));
        }
        match self.push_named(DeclId { file, symbol }, &arguments, symbol.alias) {
            Some(ty) => CheckOutcome::Ok(ty),
            None => CheckOutcome::Unknown(UnknownReason::BudgetExceeded),
        }
    }

    fn eval_const_array_length(
        &mut self,
        ctx: &mut TypeLowerCtx<'_, '_, 'a>,
        expr_id: ExprId,
    ) -> Option<u64> {
        let expr = ctx.parsed.expression(expr_id)?;
        let expr_text = ctx.source.get(expr.span.clone())?.trim();
        if expr_text.is_empty() || expr_text.len() > 1024 {
            return None;
        }
        if matches!(expr.kind, ExprKind::Literal(TokenKind::Int))
            && let Some(length) = parse_symbolic_integer(expr_text)
        {
            return Some(length);
        }
        let int_bits = self.integer_bits()?;
        let op = (ctx.const_eval)(self, ctx.origin, ctx.source, ctx.parsed, expr_id)?;
        if op.mode != Mode::Constant {
            return None;
        }
        let kind = self.basic_kind(op.ty)?;
        if !kind.untyped() && !kind.integer() {
            return None;
        }
        super::constant::representable(op.value?, BasicKind::Int, int_bits).then_some(())?;
        let value = match op.value? {
            super::Constant::Int(value)
            | super::Constant::Float {
                integral: Some(value),
                ..
            } => value,
            _ => return None,
        };
        u64::try_from(value).ok()
    }
}

fn parse_symbolic_integer(text: &str) -> Option<u64> {
    if Lexer::new(text)
        .filter(|token| token.kind != TokenKind::Semicolon)
        .count()
        != 1
    {
        return None;
    }
    let digits = text.replace('_', "");
    let (radix, body) = if digits.starts_with("0x") || digits.starts_with("0X") {
        (16, &digits[2..])
    } else if digits.starts_with("0b") || digits.starts_with("0B") {
        (2, &digits[2..])
    } else if digits.starts_with("0o") || digits.starts_with("0O") {
        (8, &digits[2..])
    } else if digits.starts_with('0') && digits.len() > 1 {
        (8, &digits[1..])
    } else {
        (10, digits.as_str())
    };
    u64::from_str_radix(body, radix).ok()
}

pub(crate) fn declaration_body(declaration: &str) -> Option<&str> {
    let mut tokens = Lexer::new(declaration).peekable();
    if let Some(end) = crate::syntax::type_parameter_end(declaration) {
        while tokens.peek().is_some_and(|token| token.span.start < end) {
            tokens.next();
        }
    }
    if tokens.peek()?.kind == TokenKind::Assign {
        tokens.next();
    }
    let start = tokens.next()?.span.start;
    Some(&declaration[start..])
}

/// Return the body span of one outer parenthesized type, or `None` inside the
/// outer option when the type has no outer parentheses.
pub(crate) fn type_parentheses(source: &str) -> Option<Option<std::ops::Range<usize>>> {
    let first = Lexer::new(source).next()?;
    if first.kind != TokenKind::LParen {
        return Some(None);
    }
    let last = Lexer::new(source)
        .filter(|token| token.kind != TokenKind::Semicolon)
        .last()?;
    if last.kind != TokenKind::RParen {
        return None;
    }
    Some(Some(first.span.end..last.span.start))
}

/// Remove at most `MAX_DEPTH` outer pairs; a deeper remainder stays visible to
/// the caller instead of being silently accepted or rejected by this helper.
pub(crate) fn unparenthesized_type(mut source: &str) -> Option<&str> {
    for _ in 0..MAX_DEPTH {
        let Some(span) = type_parentheses(source)? else {
            return Some(source);
        };
        source = source.get(span)?;
    }
    Some(source)
}
