//! Function and closure signature population into `CheckEnv` and `RegionInfo`.

use std::ops::Range;

use crate::analysis::engine::check::{RegionChecker, collect_visible_type_env};
use crate::analysis::engine::obj::{LocalId, ObjectRef, VarKind};
use crate::analysis::engine::types::{LocalFormal, Mode, Operand, TypeId};
use crate::syntax::{self, Signature};

impl<'a, 'b> RegionChecker<'a, 'b> {
    fn record_sig_type_param(
        &mut self,
        idx: usize,
        name: &str,
        span: [u32; 2],
        tp_ty: Option<TypeId>,
        dedup_env: bool,
    ) {
        if let Some(local_id) = self.region.scopes.definition_at(span[0]) {
            self.mark_active(local_id);
            self.record_def(
                span,
                ObjectRef::TypeParam {
                    owner: self.env.type_param_owner,
                    index: idx as u16,
                    span,
                },
            );
            if let Some(ty) = tp_ty {
                self.region.set_local_type(
                    local_id,
                    Operand {
                        mode: Mode::TypeExpr,
                        ty,
                        value: None,
                    },
                );
            }
        }
        if let Some(ty) = tp_ty
            && (!dedup_env
                || !self
                    .env
                    .type_param_env
                    .iter()
                    .any(|(existing, _)| existing == name))
        {
            self.env.type_param_env.push((name.to_string(), ty));
        }
    }

    fn record_sig_var(
        &mut self,
        sig_slice: &str,
        sig_base: usize,
        name_range: Option<&Range<usize>>,
        kind: VarKind,
        ty: Option<TypeId>,
        pending_active: &mut Vec<LocalId>,
    ) {
        let Some(name_range) = name_range else {
            return;
        };
        let name = sig_slice.get(name_range.clone()).unwrap_or("");
        let span = [
            (sig_base + name_range.start) as u32,
            (sig_base + name_range.end) as u32,
        ];
        if name != "_"
            && let Some(local_id) = self.region.scopes.definition_at(span[0])
        {
            self.record_local_var_entry(local_id, span, kind, ty);
            pending_active.push(local_id);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_sig_param_type(
        &mut self,
        sig_slice: &str,
        sig_base: usize,
        annotation: &Range<usize>,
        variadic: bool,
        formals: &[LocalFormal<'_>],
        recv_ann: Option<&str>,
    ) -> Option<TypeId> {
        let ann = sig_slice.get(annotation.clone()).unwrap_or("");
        if ann.is_empty() {
            return None;
        }
        let (parsed, const_exprs) =
            self.parse_and_check_sig_type(sig_slice, sig_base, annotation)?;
        let ty = if formals.is_empty() {
            self.lower_parsed_type_in_env(
                ann,
                sig_base + annotation.start,
                &parsed,
                &[],
                &const_exprs,
            )
        } else {
            let (text, offset) = if variadic {
                let elem = ann.trim_start_matches("...").trim();
                (elem, sig_base + annotation.end - elem.len())
            } else {
                (ann, sig_base + annotation.start)
            };
            self.arena
                .parse_parameterized(
                    self.file,
                    text,
                    Some(self.file_offset(offset)),
                    formals,
                    recv_ann,
                )
                .filter(|&ty| self.arena.validate_type(ty).is_some())
        };
        if variadic {
            ty.and_then(|elem| self.arena.slice_type(elem))
        } else {
            ty
        }
    }

    pub(crate) fn populate_signature(&mut self, sig_slice: &str, sig_base: usize, sig: &Signature) {
        let sig_text = |r: &Range<usize>| sig_slice.get(r.start..r.end).unwrap_or("");
        let abs_span = |r: &Range<usize>| [(sig_base + r.start) as u32, (sig_base + r.end) as u32];

        let recv_ann = sig
            .receiver
            .first()
            .map(|p| sig_text(&p.annotation))
            .filter(|s| !s.is_empty());
        self.env.recv_annotation = recv_ann.map(ToString::to_string);

        let mut formals_owned: Vec<(String, usize, Option<String>)> =
            Vec::with_capacity(sig.type_parameters.len());
        let mut implicit_recv_tps: Vec<(usize, Range<usize>)> = Vec::new();
        for tp in &sig.type_parameters {
            let Some(name_range) = &tp.name else {
                continue;
            };
            let name = sig_text(name_range);
            if name.is_empty() || name == "_" {
                continue;
            }
            let bound = (!tp.annotation.is_empty()).then(|| sig_text(&tp.annotation).to_string());
            formals_owned.push((name.to_string(), sig_base + name_range.start, bound));
        }
        if sig.type_parameters.is_empty()
            && let Some(recv) = sig.receiver.first()
        {
            for (idx, r) in
                crate::analysis::engine::scope::receiver_parameters(sig_slice, &recv.annotation)
                    .into_iter()
                    .enumerate()
            {
                let name = sig_text(&r);
                if name.is_empty()
                    || name == "_"
                    || formals_owned
                        .iter()
                        .any(|(existing, _, _)| existing == name)
                {
                    continue;
                }
                formals_owned.push((name.to_string(), sig_base + r.start, None));
                implicit_recv_tps.push((idx, r));
            }
        }
        self.env.type_formals = formals_owned.clone();

        let formals: Vec<LocalFormal<'_>> = formals_owned
            .iter()
            .map(|(name, selection, bound)| LocalFormal {
                name: name.as_str(),
                selection: *selection,
                bound: bound.as_deref(),
            })
            .collect();

        let mut all_constraints_valid = sig.diagnostics.is_empty();
        for tp in &sig.type_parameters {
            if tp
                .name
                .as_ref()
                .is_none_or(|nr| matches!(sig_text(nr), "" | "_"))
            {
                continue;
            }
            if tp.annotation.is_empty()
                || !self.sig_constraint_refs_valid(sig_slice, sig_base, &tp.annotation)
            {
                all_constraints_valid = false;
            }
        }

        for (idx, tp) in sig.type_parameters.iter().enumerate() {
            let Some(name_range) = &tp.name else {
                continue;
            };
            let name = sig_text(name_range);
            if name == "_" || name.is_empty() {
                continue;
            }
            let tp_ty = all_constraints_valid
                .then(|| {
                    self.arena
                        .parse_parameterized(self.file, name, None, &formals, None)
                })
                .flatten();
            self.record_sig_type_param(idx, name, abs_span(name_range), tp_ty, false);
        }

        let recv_refs_valid = recv_ann.is_some()
            && sig.receiver.first().is_some_and(|recv| {
                self.sig_type_refs_valid(sig_slice, sig_base, &recv.annotation)
            });

        for (idx, r) in implicit_recv_tps {
            let name = sig_text(&r);
            let tp_ty = (sig.diagnostics.is_empty() && recv_refs_valid)
                .then(|| {
                    self.arena
                        .parse_parameterized(self.file, name, None, &formals, recv_ann)
                })
                .flatten();
            self.record_sig_type_param(idx, name, abs_span(&r), tp_ty, true);
        }

        for tr in &sig.type_references {
            if tr.qualifier.is_some() {
                continue;
            }
            let Some(name) = sig_slice.get(tr.name.clone()) else {
                continue;
            };
            let span = abs_span(&tr.name);
            let tp_obj = self
                .region
                .scopes
                .resolve_at(self.source, span[0], name)
                .and_then(|local_id| {
                    let binding = self.region.scopes.bindings.get(local_id.0 as usize)?;
                    (binding.kind
                        == crate::analysis::engine::scope::tree::LocalBindingKind::TypeParam)
                        .then_some(binding.name_span)
                        .and_then(|def_span| {
                            self.region.defs.iter().rev().find_map(|&(dspan, obj)| {
                                (dspan == def_span && matches!(obj, ObjectRef::TypeParam { .. }))
                                    .then_some(obj)
                            })
                        })
                })
                .or_else(|| {
                    self.region.defs.iter().rev().find_map(|&(dspan, obj)| {
                        (matches!(obj, ObjectRef::TypeParam { .. })
                            && self.source.get(dspan[0] as usize..dspan[1] as usize) == Some(name))
                        .then_some(obj)
                    })
                });
            if let Some(obj @ ObjectRef::TypeParam { span: def_span, .. }) = tp_obj
                && def_span != span
            {
                self.record_use(span, obj);
            }
        }

        let mut pending_active: Vec<LocalId> = Vec::new();
        for recv in &sig.receiver {
            let recv_ty = recv_ann.filter(|_| recv_refs_valid).and_then(|rt| {
                self.arena
                    .parse_parameterized(
                        self.file,
                        rt,
                        Some(self.file_offset(sig_base + recv.annotation.start)),
                        &formals,
                        Some(rt),
                    )
                    .filter(|&ty| self.arena.validate_type(ty).is_some())
            });
            if recv_ty.is_some()
                && let Some(rt) = recv_ann
            {
                self.collect_recv_type_params(rt, &formals);
            }
            self.record_sig_var(
                sig_slice,
                sig_base,
                recv.name.as_ref(),
                VarKind::Receiver,
                recv_ty,
                &mut pending_active,
            );
        }

        for param in &sig.parameters {
            let p_ty = self.lower_sig_param_type(
                sig_slice,
                sig_base,
                &param.annotation,
                param.variadic,
                &formals,
                recv_ann,
            );
            self.record_sig_var(
                sig_slice,
                sig_base,
                param.name.as_ref(),
                VarKind::Param,
                p_ty,
                &mut pending_active,
            );
        }

        self.env.result_types.clear();
        self.env.named_results = sig
            .results
            .first()
            .is_some_and(|result| result.name.is_some());
        for res in &sig.results {
            let r_ty = self.lower_sig_param_type(
                sig_slice,
                sig_base,
                &res.annotation,
                false,
                &formals,
                recv_ann,
            );
            self.env.result_types.push(r_ty);
            self.record_sig_var(
                sig_slice,
                sig_base,
                res.name.as_ref(),
                VarKind::ResultVar,
                r_ty,
                &mut pending_active,
            );
        }

        for id in pending_active {
            self.mark_active(id);
        }
    }

    pub(crate) fn populate_closure_signature(
        &mut self,
        sig_slice: &str,
        sig_base: usize,
        sig: &Signature,
    ) {
        let mut parse_list = |params: &[syntax::Parameter]| -> Vec<_> {
            params
                .iter()
                .map(|p| {
                    (!sig_slice.get(p.annotation.clone()).unwrap_or("").is_empty())
                        .then(|| self.parse_and_check_sig_type(sig_slice, sig_base, &p.annotation))
                        .flatten()
                })
                .collect()
        };
        let param_parsed = parse_list(&sig.parameters);
        let result_parsed = parse_list(&sig.results);

        let env_owned: Vec<(String, TypeId)> =
            collect_visible_type_env(self.region, &self.env, self.source, sig_base)
                .into_iter()
                .map(|(n, ty)| (n.to_string(), ty))
                .collect();
        let env_refs: Vec<(&str, TypeId)> =
            env_owned.iter().map(|(n, ty)| (n.as_str(), *ty)).collect();

        let mut pending_active: Vec<LocalId> = Vec::new();
        for (param, parsed) in sig.parameters.iter().zip(param_parsed) {
            let ann = sig_slice.get(param.annotation.clone()).unwrap_or("");
            let p_ty = parsed.and_then(|(parsed, const_exprs)| {
                let ty = self.lower_parsed_type_in_env(
                    ann,
                    sig_base + param.annotation.start,
                    &parsed,
                    &env_refs,
                    &const_exprs,
                );
                if param.variadic {
                    ty.and_then(|elem| self.arena.slice_type(elem))
                } else {
                    ty
                }
            });
            self.record_sig_var(
                sig_slice,
                sig_base,
                param.name.as_ref(),
                VarKind::Param,
                p_ty,
                &mut pending_active,
            );
        }

        self.env.result_types.clear();
        self.env.named_results = sig
            .results
            .first()
            .is_some_and(|result| result.name.is_some());
        for (res, parsed) in sig.results.iter().zip(result_parsed) {
            let ann = sig_slice.get(res.annotation.clone()).unwrap_or("");
            let r_ty = parsed.and_then(|(parsed, const_exprs)| {
                self.lower_parsed_type_in_env(
                    ann,
                    sig_base + res.annotation.start,
                    &parsed,
                    &env_refs,
                    &const_exprs,
                )
            });
            self.env.result_types.push(r_ty);
            self.record_sig_var(
                sig_slice,
                sig_base,
                res.name.as_ref(),
                VarKind::ResultVar,
                r_ty,
                &mut pending_active,
            );
        }

        for id in pending_active {
            self.mark_active(id);
        }
    }

    fn collect_recv_type_params(&mut self, recv_text: &str, formals: &[LocalFormal<'_>]) {
        let parsed_recv = syntax::parse_type(recv_text);
        for tr in &parsed_recv.references {
            if tr.qualifier.is_some() {
                continue;
            }
            let Some(name) = recv_text.get(tr.name.clone()) else {
                continue;
            };
            if let Some(tp_ty) =
                self.arena
                    .parse_parameterized(self.file, name, None, formals, Some(recv_text))
                && self.arena.format_parameter(tp_ty).is_some()
                && !self
                    .env
                    .type_param_env
                    .iter()
                    .any(|(existing, _)| existing == name)
            {
                self.env.type_param_env.push((name.to_string(), tp_ty));
            }
        }
    }
}
