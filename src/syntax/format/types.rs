//! Type and aggregate (`struct` / `interface`) formatting over [`TypeSyntax`].
use super::{AggregateLayout, TagFormat, Writer};
use crate::syntax::ast::expression::ExprKind;
use crate::syntax::ast::types::{
    ChanDir, FieldNode, InterfaceMemberNode, ParamNode, SigNode, SigNodeId, TypeNodeId, TypeSyntax,
    TypeTreeKind,
};
use crate::syntax::lexer::Lexer;
use crate::syntax::literal::{decode_string_literal, quote_bytes};
use crate::syntax::token::TokenKind;
use std::ops::Range;

impl Writer<'_> {
    pub(super) fn write_type_node(
        &mut self,
        syntax: &TypeSyntax,
        id: TypeNodeId,
        depth: usize,
        indent: usize,
    ) -> Option<()> {
        self.step(depth)?;
        let node = syntax.tree_node(id)?;
        match &node.kind {
            TypeTreeKind::Missing => return None,
            TypeTreeKind::Parenthesized(inner) => {
                self.push_char('(')?;
                self.write_type_node(syntax, *inner, depth + 1, indent)?;
                self.push_char(')')?;
            }
            TypeTreeKind::Pointer(elem) => {
                self.push_char('*')?;
                self.write_type_node(syntax, *elem, depth + 1, indent)?;
            }
            TypeTreeKind::Slice(elem) => {
                self.push("[]")?;
                self.write_type_node(syntax, *elem, depth + 1, indent)?;
            }
            TypeTreeKind::Array { len_expr, elem } => {
                self.push_char('[')?;
                match *len_expr {
                    None => self.push("...")?,
                    Some(expr_id) => {
                        let canonical = if self.options.canonical_array_lengths {
                            syntax.expression(expr_id).and_then(|expr| {
                                matches!(expr.kind, ExprKind::Literal(TokenKind::Int))
                                    .then(|| self.slice(expr.span.clone()))
                                    .flatten()
                                    .and_then(canonical_int_literal)
                            })
                        } else {
                            None
                        };
                        if let Some(value) = canonical {
                            self.push(&value.to_string())?;
                        } else {
                            self.write_expr(syntax.expressions(), expr_id, 1, depth + 1, indent)?;
                        }
                    }
                }
                self.push_char(']')?;
                self.write_type_node(syntax, *elem, depth + 1, indent)?;
            }
            TypeTreeKind::Map { key, value } => {
                self.push("map[")?;
                self.write_type_node(syntax, *key, depth + 1, indent)?;
                self.push_char(']')?;
                self.write_type_node(syntax, *value, depth + 1, indent)?;
            }
            TypeTreeKind::Chan { dir, elem } => {
                let prefix = match dir {
                    ChanDir::Both => "chan ",
                    ChanDir::Send => "chan<- ",
                    ChanDir::Recv => "<-chan ",
                };
                self.push(prefix)?;
                self.write_type_node(syntax, *elem, depth + 1, indent)?;
            }
            TypeTreeKind::Func(sig_id) => {
                self.push("func")?;
                self.write_sig_node(syntax, *sig_id, depth + 1, indent)?;
            }
            TypeTreeKind::Struct { fields } => {
                self.write_struct(syntax, node.byte_range(), fields.clone(), depth, indent)?;
            }
            TypeTreeKind::Interface { members } => {
                self.write_interface(syntax, node.byte_range(), members.clone(), depth, indent)?;
            }
            TypeTreeKind::Union { terms } => {
                let list = syntax.type_node_list(terms.clone());
                if list.is_empty() {
                    return None;
                }
                for (index, term) in list.iter().enumerate() {
                    if index > 0 {
                        self.push(" | ")?;
                    }
                    self.write_type_node(syntax, *term, depth + 1, indent)?;
                }
            }
            TypeTreeKind::Approx(inner) => {
                self.push_char('~')?;
                self.write_type_node(syntax, *inner, depth + 1, indent)?;
            }
            TypeTreeKind::Name { span } => {
                self.push(self.slice32(span.clone())?)?;
            }
            TypeTreeKind::Qualified { qual, name } => {
                self.push(self.slice32(qual.clone())?)?;
                self.push_char('.')?;
                self.push(self.slice32(name.clone())?)?;
            }
            TypeTreeKind::Instantiation { base, args } => {
                self.write_type_node(syntax, *base, depth + 1, indent)?;
                self.push_char('[')?;
                let list = syntax.type_node_list(args.clone());
                for (index, arg) in list.iter().enumerate() {
                    if index > 0 {
                        self.push(", ")?;
                    }
                    self.write_type_node(syntax, *arg, depth + 1, indent)?;
                }
                self.push_char(']')?;
            }
        }
        Some(())
    }

    fn write_struct(
        &mut self,
        syntax: &TypeSyntax,
        span: Range<usize>,
        fields_range: Range<u32>,
        depth: usize,
        indent: usize,
    ) -> Option<()> {
        let fields = syntax.struct_fields(fields_range);
        match self.options.aggregate_layout {
            AggregateLayout::SingleLine => {
                self.push("struct{")?;
                self.write_struct_fields_single_line(syntax, fields, depth, indent)?;
                self.push_char('}')
            }
            AggregateLayout::GoPrinter => {
                self.write_struct_go_printer(syntax, span, fields, depth, indent)
            }
        }
    }

    fn write_struct_fields_single_line(
        &mut self,
        syntax: &TypeSyntax,
        fields: &[FieldNode],
        depth: usize,
        indent: usize,
    ) -> Option<()> {
        let mut index = 0;
        let mut first_entry = true;
        while index < fields.len() {
            let field = &fields[index];
            let end = if self.options.expand_grouped_fields || field.embedded {
                index + 1
            } else {
                grouped_field_end(fields, index)
            };
            if !first_entry {
                self.push("; ")?;
            }
            first_entry = false;
            if !field.embedded {
                for (slot, entry) in fields[index..end].iter().enumerate() {
                    if slot > 0 {
                        self.push(", ")?;
                    }
                    self.push(self.slice32(entry.name.clone()?)?)?;
                }
                self.push_char(' ')?;
            }
            self.write_type_node(syntax, field.ty, depth + 1, indent)?;
            if let Some(tag) = field.tag.clone() {
                self.write_tag(tag)?;
            }
            index = end;
        }
        Some(())
    }

    fn write_struct_go_printer(
        &mut self,
        syntax: &TypeSyntax,
        span: Range<usize>,
        fields: &[FieldNode],
        depth: usize,
        indent: usize,
    ) -> Option<()> {
        let mut groups = Vec::new();
        let mut index = 0;
        while index < fields.len() {
            let end = if fields[index].embedded {
                index + 1
            } else {
                grouped_field_end(fields, index)
            };
            groups.push(&fields[index..end]);
            index = end;
        }
        let align = groups.len() > 1;
        let mut rows = Vec::with_capacity(groups.len());
        let mut type_size = 0usize;
        let mut has_tag = false;
        for group in groups {
            let first = &group[0];
            let names = if first.embedded {
                String::new()
            } else {
                let mut joined = String::new();
                for (slot, entry) in group.iter().enumerate() {
                    if slot > 0 {
                        joined.push_str(", ");
                    }
                    joined.push_str(self.slice32(entry.name.clone()?)?);
                }
                joined
            };
            let ty = self.format_nested_type(syntax, first.ty, depth + 1, indent + 1)?;
            type_size = if ty.contains('\n') {
                usize::MAX
            } else {
                ty.len() + usize::from(!first.embedded)
            };
            let tag = match first.tag.clone() {
                Some(span) => match self.options.tags {
                    TagFormat::Omit => None,
                    TagFormat::Raw => Some(self.slice32(span)?.to_owned()),
                    TagFormat::Canonical => Some(format_tag_canonical(self.slice32(span)?)),
                },
                None => None,
            };
            if align {
                if ty.contains('\n') || tag.as_ref().is_some_and(|t| t.contains('\n')) {
                    return None;
                }
                let named = !names.is_empty();
                let mut cells = if named { vec![names, ty] } else { vec![ty] };
                if let Some(tag) = tag {
                    has_tag = true;
                    if named {
                        cells.push(String::new());
                    }
                    cells.push(tag);
                }
                rows.push(cells);
            } else {
                let mut row = names;
                if !row.is_empty() {
                    row.push(' ');
                }
                row.push_str(&ty);
                if let Some(tag) = tag {
                    has_tag = true;
                    row.push(' ');
                    row.push_str(&tag);
                }
                rows.push(vec![row]);
            }
        }
        let rows = align_fields(rows, self.remaining_bytes())?;
        let inline = !self.slice(span)?.contains('\n')
            && !has_tag
            && (rows.is_empty() || rows.len() == 1 && type_size <= 30);
        self.write_aggregate_rows("struct", &rows, inline, indent)
    }

    fn write_interface(
        &mut self,
        syntax: &TypeSyntax,
        span: Range<usize>,
        members_range: Range<u32>,
        depth: usize,
        indent: usize,
    ) -> Option<()> {
        let members = syntax.interface_members(members_range);
        match self.options.aggregate_layout {
            AggregateLayout::SingleLine => {
                self.push("interface{")?;
                for (index, member) in members.iter().enumerate() {
                    if index > 0 {
                        self.push("; ")?;
                    }
                    match member {
                        InterfaceMemberNode::Method { name, sig } => {
                            self.push(self.slice32(name.clone())?)?;
                            self.write_sig_node(syntax, *sig, depth + 1, indent)?;
                        }
                        InterfaceMemberNode::Embedded(ty) => {
                            self.write_type_node(syntax, *ty, depth + 1, indent)?;
                        }
                    }
                }
                self.push_char('}')
            }
            AggregateLayout::GoPrinter => {
                let mut rows = Vec::with_capacity(members.len());
                let mut type_size = 0usize;
                for member in members {
                    match member {
                        InterfaceMemberNode::Method { name, sig } => {
                            let name_text = self.slice32(name.clone())?;
                            let sig_text =
                                self.format_nested_sig(syntax, *sig, depth + 1, indent + 1)?;
                            type_size = if sig_text.contains('\n') {
                                usize::MAX
                            } else {
                                sig_text.len() + 1 + 4
                            };
                            let mut row = String::with_capacity(name_text.len() + sig_text.len());
                            row.push_str(name_text);
                            row.push_str(&sig_text);
                            rows.push(row);
                        }
                        InterfaceMemberNode::Embedded(ty) => {
                            let ty_text =
                                self.format_nested_type(syntax, *ty, depth + 1, indent + 1)?;
                            type_size = if ty_text.contains('\n') {
                                usize::MAX
                            } else {
                                ty_text.len()
                            };
                            rows.push(ty_text);
                        }
                    }
                }
                let inline = !self.slice(span)?.contains('\n')
                    && (rows.is_empty() || rows.len() == 1 && type_size <= 30);
                self.write_aggregate_rows("interface", &rows, inline, indent)
            }
        }
    }

    fn write_aggregate_rows(
        &mut self,
        keyword: &str,
        rows: &[String],
        inline: bool,
        indent: usize,
    ) -> Option<()> {
        if inline {
            self.push(keyword)?;
            if rows.is_empty() {
                return self.push("{}");
            }
            self.push("{ ")?;
            self.push(&rows[0])?;
            return self.push(" }");
        }
        self.push(keyword)?;
        self.push(" {")?;
        for row in rows {
            self.push_char('\n')?;
            for _ in 0..=indent {
                self.push_char('\t')?;
            }
            self.push(row)?;
        }
        self.push_char('\n')?;
        for _ in 0..indent {
            self.push_char('\t')?;
        }
        self.push_char('}')
    }

    fn format_nested_type(
        &mut self,
        syntax: &TypeSyntax,
        id: TypeNodeId,
        depth: usize,
        indent: usize,
    ) -> Option<String> {
        let mut nested = self.sub(self.source, self.remaining_bytes());
        nested.write_type_node(syntax, id, depth, indent)?;
        self.steps = nested.steps;
        Some(nested.out)
    }

    fn format_nested_sig(
        &mut self,
        syntax: &TypeSyntax,
        id: SigNodeId,
        depth: usize,
        indent: usize,
    ) -> Option<String> {
        let mut nested = self.sub(self.source, self.remaining_bytes());
        nested.write_sig_node(syntax, id, depth, indent)?;
        self.steps = nested.steps;
        Some(nested.out)
    }

    fn write_tag(&mut self, tag: Range<u32>) -> Option<()> {
        match self.options.tags {
            TagFormat::Omit => Some(()),
            TagFormat::Raw => {
                self.push_char(' ')?;
                self.push(self.slice32(tag)?)
            }
            TagFormat::Canonical => {
                let raw = self.slice32(tag)?;
                self.push_char(' ')?;
                self.push(&format_tag_canonical(raw))
            }
        }
    }

    pub(super) fn write_sig_node(
        &mut self,
        syntax: &TypeSyntax,
        id: SigNodeId,
        depth: usize,
        indent: usize,
    ) -> Option<()> {
        self.step(depth)?;
        let sig = syntax.sig_node(id)?;
        self.push_char('(')?;
        self.write_param_nodes(syntax, syntax.sig_params(sig.params.clone()), depth, indent)?;
        self.push_char(')')?;
        let results = syntax.sig_params(sig.results.clone());
        match results {
            [] => {}
            [single] if single.name.is_none() => {
                let parenthesized = self.options.preserve_single_result_parens
                    && sig_had_result_parens(self.source, syntax, sig, single.ty);
                if parenthesized {
                    self.push(" (")?;
                    self.write_type_node(syntax, single.ty, depth + 1, indent)?;
                    self.push_char(')')?;
                } else {
                    self.push_char(' ')?;
                    self.write_type_node(syntax, single.ty, depth + 1, indent)?;
                }
            }
            results => {
                self.push(" (")?;
                self.write_param_nodes(syntax, results, depth, indent)?;
                self.push_char(')')?;
            }
        }
        Some(())
    }

    fn write_param_nodes(
        &mut self,
        syntax: &TypeSyntax,
        params: &[ParamNode],
        depth: usize,
        indent: usize,
    ) -> Option<()> {
        let mut index = 0;
        while index < params.len() {
            let first = &params[index];
            let end = if self.options.expand_grouped_params || first.name.is_none() {
                index + 1
            } else {
                grouped_param_node_end(params, index)
            };
            if index > 0 {
                self.push(", ")?;
            }
            if first.name.is_some() {
                for (slot, entry) in params[index..end].iter().enumerate() {
                    if slot > 0 {
                        self.push(", ")?;
                    }
                    self.push(self.slice32(entry.name.clone()?)?)?;
                }
                self.push_char(' ')?;
            }
            if first.variadic {
                self.push("...")?;
            }
            self.write_type_node(syntax, first.ty, depth + 1, indent)?;
            index = end;
        }
        Some(())
    }
}

fn grouped_param_node_end(params: &[ParamNode], start: usize) -> usize {
    let first = &params[start];
    let mut end = start + 1;
    while end < params.len()
        && params[end].name.is_some()
        && params[end].ty == first.ty
        && params[end].variadic == first.variadic
    {
        end += 1;
    }
    end
}

fn sig_had_result_parens(
    source: &str,
    syntax: &TypeSyntax,
    sig: &SigNode,
    result_ty: TypeNodeId,
) -> bool {
    let Some(ty_node) = syntax.tree_node(result_ty) else {
        return false;
    };
    let ty_end = ty_node.span.end as usize;
    let sig_end = sig.span.end as usize;
    if ty_end >= sig_end {
        return false;
    }
    source
        .get(ty_end..sig_end)
        .is_some_and(|tail| Lexer::new(tail).any(|tok| tok.kind == TokenKind::RParen))
}

fn grouped_field_end(fields: &[FieldNode], start: usize) -> usize {
    let first = &fields[start];
    let mut end = start + 1;
    while end < fields.len()
        && !fields[end].embedded
        && fields[end].ty == first.ty
        && fields[end].tag == first.tag
    {
        end += 1;
    }
    end
}

fn format_tag_canonical(raw: &str) -> String {
    match decode_string_literal(raw) {
        Some(decoded) => quote_bytes(&decoded),
        None => raw.to_owned(),
    }
}

fn canonical_int_literal(text: &str) -> Option<i64> {
    let text = text.trim();
    if text.is_empty()
        || !text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return None;
    }
    let (digits, radix) =
        if let Some(rest) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
            (rest, 16)
        } else if let Some(rest) = text.strip_prefix("0b").or_else(|| text.strip_prefix("0B")) {
            (rest, 2)
        } else if let Some(rest) = text.strip_prefix("0o").or_else(|| text.strip_prefix("0O")) {
            (rest, 8)
        } else if text.len() > 1 && text.starts_with('0') {
            (&text[1..], 8)
        } else if text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'_')
        {
            (text, 10)
        } else {
            return None;
        };
    i64::from_str_radix(&digits.replace('_', ""), radix).ok()
}

/// Elastic field columns using Unicode scalar widths, matching `go/printer`'s
/// tabwriter. Field tags remain atomic strings.
fn align_fields(rows: Vec<Vec<String>>, byte_limit: usize) -> Option<Vec<String>> {
    fn widths(rows: &[Vec<String>], padding: &mut [[usize; 3]], column: usize) {
        if column >= 3 {
            return;
        }
        let mut start = 0;
        while start < rows.len() {
            if rows[start].len() <= column + 1 {
                start += 1;
                continue;
            }
            let end = start
                + rows[start..]
                    .iter()
                    .take_while(|row| row.len() > column + 1)
                    .count();
            let max = rows[start..end]
                .iter()
                .map(|row| row[column].chars().count())
                .max()
                .unwrap_or(0);
            let width = if max == 0 { 0 } else { max + 1 };
            for (row, pad) in rows[start..end].iter().zip(&mut padding[start..end]) {
                pad[column] = width.saturating_sub(row[column].chars().count());
            }
            widths(&rows[start..end], &mut padding[start..end], column + 1);
            start = end;
        }
    }
    let mut padding = vec![[0; 3]; rows.len()];
    widths(&rows, &mut padding, 0);
    let mut bytes = 0usize;
    rows.into_iter()
        .zip(padding)
        .map(|(row, padding)| {
            let width = row.iter().map(String::len).sum::<usize>()
                + padding
                    .iter()
                    .take(row.len().saturating_sub(1))
                    .sum::<usize>();
            bytes = bytes.checked_add(width)?;
            if bytes > byte_limit {
                return None;
            }
            let mut out = String::with_capacity(width);
            let count = row.len();
            for (index, cell) in row.into_iter().enumerate() {
                out.push_str(&cell);
                if index + 1 < count {
                    out.extend(std::iter::repeat_n(' ', padding[index]));
                }
            }
            Some(out)
        })
        .collect()
}
