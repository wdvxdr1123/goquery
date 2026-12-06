//! Request-local implementation search. Closed source/type trees are not cached.
use super::candidates::{Candidates, PackageReachability};
use super::{Context, SymbolTarget};
use crate::analysis::resolve::MemberDescription;
use crate::analysis::resolve::{MemberId, MemberIds};
use crate::analysis::sema::{DeclId, MethodOrigin, NamedObject, ObjectRef, Semantics};
use crate::fxhash::{FxHashMap, FxHashSet};
use crate::index::IndexedSymbol as Symbol;
use crate::syntax::{MemberKind, TypeConstructor, TypeInfo};
use crate::workspace::Workspace;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

struct MethodSet<'a> {
    file: &'a Path,
    owner: &'a Symbol,
    abstract_: bool,
    members: BTreeMap<MemberId<'a>, NamedObject<'a>>,
}

type Key<'a> = (&'a Path, usize, ObjectRef<'a>);
type ShapeKey<'a> = ObjectRef<'a>;

struct Search<'a> {
    workspace: &'a Workspace,
    matches: FxHashMap<(Key<'a>, Key<'a>), Option<bool>>,
    shapes: FxHashMap<ShapeKey<'a>, Option<MethodShape>>,
    member_ids: MemberIds<'a>,
}

impl<'a> MethodSet<'a> {
    fn new(
        sema: &mut Semantics<'a>,
        workspace: &'a Workspace,
        file: &'a Path,
        owner: &'a Symbol,
        required: Option<&[&str]>,
    ) -> Self {
        let (abstract_, members) = sema
            .relations()
            .implementation_members_matching(
                DeclId {
                    file,
                    symbol: owner,
                },
                required,
            )
            .unwrap_or_default();
        let members = members
            .into_iter()
            .filter(|member| required.is_none_or(|required| required.contains(&member.name)))
            .filter_map(|member| {
                let origin = member.file()?;
                Some((
                    crate::analysis::resolve::member_id(workspace, origin, member.name),
                    member,
                ))
            })
            .collect();
        Self {
            file,
            owner,
            abstract_,
            members,
        }
    }

    fn covers(&self, interface: &Self) -> bool {
        interface.abstract_
            && !interface.members.is_empty()
            && interface
                .members
                .keys()
                .all(|id| self.members.contains_key(id))
    }
}

impl<'a> Search<'a> {
    fn signatures_match(
        &mut self,
        sema: &mut Semantics<'_>,
        left: DeclId<'a>,
        left_member: NamedObject<'a>,
        right: DeclId<'a>,
        right_member: NamedObject<'a>,
    ) -> Option<bool> {
        let key = (
            (left.file, left.symbol.start, left_member.object),
            (right.file, right.symbol.start, right_member.object),
        );
        if let Some(result) = self.matches.get(&key) {
            return *result;
        }
        let result = sema.relations().implementation_signatures_match(
            left,
            left_member,
            right,
            right_member,
        );
        if self.matches.len() < 512 {
            self.matches.insert(key, result);
        }
        result
    }

    fn implements(
        &mut self,
        sema: &mut crate::analysis::sema::Semantics<'_>,
        concrete: &MethodSet<'a>,
        interface: &MethodSet<'a>,
    ) -> bool {
        // Exact IDs reject unrelated types without reading their sources. No
        // type-name or direct-import filter is valid for structural matching.
        if !concrete.covers(interface) {
            return false;
        }
        let (concrete_file, concrete_owner) = (concrete.file, concrete.owner);
        let (interface_file, interface_owner) = (interface.file, interface.owner);
        interface.members.iter().all(|(id, required)| {
            let concrete_member = concrete.members[id];
            // A cheap shape mismatch rejects before either side is rendered.
            if let (Some(left), Some(right)) = (self.shape(concrete_member), self.shape(*required))
                && left != right
            {
                return false;
            }
            self.signatures_match(
                sema,
                DeclId {
                    file: concrete_file,
                    symbol: concrete_owner,
                },
                concrete_member,
                DeclId {
                    file: interface_file,
                    symbol: interface_owner,
                },
                *required,
            ) == Some(true)
        })
    }

    /// Query-local method shape: only the parameter/result arity is needed to
    /// reject most candidates before signature identity is rendered.
    fn shape(&mut self, member: NamedObject<'a>) -> Option<MethodShape> {
        let key = member.object;
        if let Some(shape) = self.shapes.get(&key) {
            return *shape;
        }
        let shape = self.receiver_shape(member);
        if self.shapes.len() < 4096 {
            self.shapes.insert(key, shape);
        }
        shape
    }

    fn method_shape(&mut self, file: &Path, method: &Symbol) -> Option<MethodShape> {
        if let Some((parameters, results, variadic)) = method.signature_arity() {
            return Some(MethodShape {
                parameters,
                results,
                variadic,
            });
        }
        let declaration = method.declaration()?;
        let end = method.body().map_or(declaration.end, |body| body.start);
        let header = self.member_ids.source_slice(file, declaration.start..end)?;
        shape(&crate::syntax::parse_signature(&header))
    }

    fn receiver_shape(&mut self, member: NamedObject<'a>) -> Option<MethodShape> {
        if let Some((file, method)) = member.method_source(self.workspace) {
            self.method_shape(file.as_path(), method)
        } else {
            let declaration = member.member(self.workspace)?;
            let annotation = self.member_ids.member_annotation(declaration)?;
            // Interface method annotations are written without the `func` keyword.
            let header = if declaration.kind == MemberKind::Method {
                format!("func {annotation}")
            } else {
                annotation
            };
            shape(&crate::syntax::parse_literal_signature(&header))
        }
    }

    fn interface_member(
        &mut self,
        file: &'a PathBuf,
        owner: &'a Symbol,
        name: &'a str,
    ) -> Option<NamedObject<'a>> {
        let identity = self.member_ids.get(MemberDescription {
            file,
            owner,
            name,
            kind: MemberKind::Method,
            embedded: false,
        })?;
        Some(NamedObject {
            name,
            object: ObjectRef::Method(MethodOrigin::Interface(identity)),
        })
    }
}

/// Checks a plain interface (no embeddings, complete direct members) against the
/// target's method set without materializing the candidate method set.
#[allow(clippy::too_many_arguments)]
fn plain_interface_matches<'a>(
    sema: &mut Semantics<'_>,
    workspace: &'a Workspace,
    search: &mut Search<'a>,
    target: &MethodSet<'a>,
    target_file: &'a Path,
    candidate_file: &'a Path,
    candidate: &'a Symbol,
    members: &'a [crate::syntax::CompactStr],
) -> bool {
    let Some((file_key, _)) = workspace.files.get_key_value(candidate_file) else {
        return false;
    };
    for name in members {
        let id = crate::analysis::resolve::member_id(workspace, candidate_file, name);
        let Some(expected) = target.members.get(&id) else {
            return false;
        };
        let Some(member) = search.interface_member(file_key, candidate, name.as_str()) else {
            return false;
        };
        if search.signatures_match(
            sema,
            DeclId {
                file: candidate_file,
                symbol: candidate,
            },
            member,
            DeclId {
                file: target_file,
                symbol: target.owner,
            },
            *expected,
        ) != Some(true)
        {
            return false;
        }
    }
    true
}

/// Subtype direction for a plain interface candidate: every target method must
/// be declared directly with a matching signature. `None` means unknown, so the
/// caller falls back to the full method-set merge.
fn plain_interface_implements<'a>(
    sema: &mut Semantics<'_>,
    workspace: &'a Workspace,
    search: &mut Search<'a>,
    target: &MethodSet<'a>,
    candidate_file: &'a Path,
    candidate: &'a Symbol,
    members: &'a [crate::syntax::CompactStr],
) -> Option<bool> {
    let (file_key, _) = workspace.files.get_key_value(candidate_file)?;
    let mut unknown = false;
    for (target_id, target_member) in target.members.iter() {
        if !members.iter().any(|name| name == target_id.name) {
            return Some(false);
        }
        if crate::analysis::resolve::member_id(workspace, candidate_file, target_id.name)
            != *target_id
        {
            return Some(false);
        }
        let member = search.interface_member(file_key, candidate, target_id.name)?;
        match search.signatures_match(
            sema,
            DeclId {
                file: candidate_file,
                symbol: candidate,
            },
            member,
            DeclId {
                file: target.file,
                symbol: target.owner,
            },
            *target_member,
        ) {
            Some(false) => return Some(false),
            Some(true) => {}
            None => unknown = true,
        }
    }
    if unknown { None } else { Some(true) }
}

impl<'a, View> Context<'a, View> {
    pub(crate) fn type_relations(
        &mut self,
        file: &'a Path,
        target: &'a Symbol,
        supers: bool,
    ) -> Result<Vec<SymbolTarget<'a>>, (i32, String)> {
        self.relations(file, target, supers, None)
    }

    pub(in crate::analysis::query) fn method_relations(
        &mut self,
        file: &'a Path,
        target: &'a Symbol,
        supers: bool,
        name: &'a str,
    ) -> Result<Vec<SymbolTarget<'a>>, (i32, String)> {
        self.relations(file, target, supers, Some(name))
    }

    fn relations(
        &mut self,
        file: &'a Path,
        target: &'a Symbol,
        supers: bool,
        method: Option<&'a str>,
    ) -> Result<Vec<SymbolTarget<'a>>, (i32, String)> {
        let started = Instant::now();
        let target =
            self.with_sema(|sema| MethodSet::new(sema, self.workspace, file, target, None));
        if target.members.is_empty() || !supers && !target.abstract_ {
            return Ok(Vec::new());
        }
        let view = self.resolver();
        let method_packages = method
            .filter(|name| !crate::analysis::resolve::exported(name))
            .and_then(|name| {
                let id = crate::analysis::resolve::member_id(self.workspace, file, name);
                target.members.get(&id)?.file()
            })
            .or_else(|| {
                // Any unexported required method on a queried interface can only
                // be satisfied by types in its declaring package or transitive
                // importers of that package.
                (!supers).then(|| {
                    target
                        .members
                        .iter()
                        .find(|(id, _)| !crate::analysis::resolve::exported(id.name))
                        .and_then(|(_, member)| member.file())
                })?
            })
            .and_then(|origin| view.dependent_packages(origin));
        let mut search = Search {
            workspace: self.workspace,
            matches: FxHashMap::default(),
            shapes: FxHashMap::default(),
            member_ids: MemberIds::new(self.workspace),
        };
        let mut results = BTreeMap::new();
        let package = self.type_package(file);
        // Reject concrete declarations with neither own methods nor embeddings
        // from stubs alone. This is keyed by receiver identity, not by a type's
        // spelling in the query, and cannot reject structural implementations.
        let required: Vec<_> = target.members.keys().map(|id| id.name).collect();
        // 64-bit method-name bitmask works for any number of methods (including
        // > 64) as a sound necessary-condition filter.
        let required_bitmask = required
            .iter()
            .fold(0u64, |acc, name| acc | TypeInfo::method_name_bit(name));
        let target_method_mask = if supers { required_bitmask } else { 0 };
        // A candidate can only provide names declared somewhere in its package
        // (or promoted from a declared embedding). One bounded mask per receiver
        // owner gives a sound negative filter for plain declarations.
        let mask_enabled = !required.is_empty() && required.len() <= 64;
        let full_mask = if mask_enabled {
            u64::MAX >> (64 - required.len())
        } else {
            0
        };
        let mut indexed = true;
        // Packages that shadow a predeclared type name; only those need the
        // expensive universe-name resolution below.
        let mut shadowing: FxHashSet<(Option<&Path>, &str)> = FxHashSet::default();
        let mut shadowing_complete = true;
        let mut candidates = Candidates::new(self.resolver(), required_bitmask);
        let detached_target = self.workspace.is_detached(file);
        // Receiver-name inventories only drive the subtype direction's coverage
        // and method-set narrowing; supertype candidates still need the shadow
        // inventory but not these indexes.
        let inventory = !supers;
        let reachability = if inventory {
            PackageReachability::build(
                self.workspace,
                file,
                &required,
                required_bitmask,
                mask_enabled,
            )
        } else {
            None
        };
        for (path, stub) in &self.workspace.files {
            if self.workspace.is_detached(path) != detached_target
                || !self.workspace.hierarchy_scope(file, path)
            {
                continue;
            }
            if stub.has_universe_shadow {
                if shadowing.len() < 4_096 {
                    shadowing.insert((path.parent(), stub.package.as_str()));
                } else {
                    shadowing_complete = false;
                }
            }
            if !inventory {
                continue;
            }
            let has_required_method = (stub.declared_methods & required_bitmask) != 0;
            if !indexed && !has_required_method && !stub.has_type_alias {
                continue;
            }
            for symbol in &stub.symbols {
                if stub.has_type_alias && symbol.is_type() && symbol.alias {
                    candidates.record_local_alias(path, stub.package.as_str(), symbol);
                    continue;
                }
                if let Some(receiver) = &symbol.receiver {
                    let owner = (path.parent(), stub.package.as_str(), receiver.as_ref());
                    let matching_bit = if has_required_method {
                        required
                            .iter()
                            .position(|name| *name == symbol.name.as_str())
                    } else {
                        None
                    };
                    if mask_enabled && let Some(bit) = matching_bit {
                        candidates.insert_restricted(
                            path,
                            stub.package.as_str(),
                            symbol,
                            1u64 << bit,
                        );
                        if let Some(mask) = candidates.owner_masks.get_mut(&owner) {
                            *mask |= 1u64 << bit;
                        } else if candidates.owner_masks.len() < 16_384 {
                            candidates.owner_masks.insert(owner, 1u64 << bit);
                        } else {
                            candidates.masks_complete = false;
                        }
                    }
                    if indexed {
                        candidates.receivers.insert(owner);
                        if candidates.receivers.len() > 16_384 {
                            // The complete receiver-owner inventory exceeded its
                            // bound: discard the entire index and continue with
                            // ordinary method-set lookup for the remaining
                            // candidates. Positive name hints stay bounded.
                            indexed = false;
                            candidates.receivers.clear();
                        } else if matching_bit.is_some() {
                            candidates.matching.insert(owner);
                        }
                        continue;
                    }
                    if matching_bit.is_some() && candidates.matching.len() < 16_384 {
                        candidates.matching.insert(owner);
                    }
                }
            }
        }
        if inventory {
            candidates.propagate_local_aliases(indexed);
        }
        indexed &= inventory;
        let mut visited = 0usize;
        let mut target_shapes: FxHashMap<&'a str, Option<MethodShape>> = FxHashMap::default();
        if self.workspace.trace.queries {
            eprintln!(
                "type hierarchy: {} {} begins",
                target.owner.name,
                if supers { "supertypes" } else { "subtypes" }
            );
        }
        for (path, stub) in &self.workspace.files {
            self.check_cancelled()?;
            if self.workspace.is_detached(path) != detached_target
                || !self.workspace.hierarchy_scope(file, path)
                || method_packages.as_ref().is_some_and(|packages| {
                    view.file_visible(path) && !packages.contains(path, stub)
                })
            {
                continue;
            }
            if let Some(reachability) = &reachability
                && !reachability.package_may_implement(path, stub.package.as_str())
            {
                // Preserve the indexed candidate-type cap even when an entire
                // unreachable package is pruned before inspecting its types.
                if indexed {
                    charge_visited(
                        &mut visited,
                        stub.symbols.iter().filter(|s| s.is_type()).count(),
                    )?;
                }
                continue;
            }
            for candidate in stub.symbols.iter().filter(|symbol| symbol.is_type()) {
                self.check_cancelled()?;
                if indexed {
                    charge_visited(&mut visited, 1)?;
                }
                if path == file && candidate.start == target.owner.start {
                    continue;
                }
                let leaf = candidate.leaf || plain_declaration(candidate);
                if !supers
                    && indexed
                    && leaf
                    && !candidates.is_alias_unknown(path, stub.package.as_str())
                    && !candidates.receivers.contains(&(
                        path.parent(),
                        stub.package.as_str(),
                        candidate.name.as_str(),
                    ))
                {
                    continue;
                }
                if candidate.alias
                    || candidate
                        .type_info
                        .as_ref()
                        .and_then(|info| info.target.as_ref())
                        .is_some_and(|target| target.alias)
                {
                    continue;
                }
                if supers {
                    match candidate.constructor {
                        TypeConstructor::Interface => {}
                        TypeConstructor::Unknown | TypeConstructor::Named => {
                            if !candidates.possible_interface(
                                self.workspace,
                                path,
                                candidate,
                                &shadowing,
                                shadowing_complete,
                            ) {
                                continue;
                            }
                        }
                        _ => continue,
                    }
                    // O(1) 64-bit bitmask rejection on proven direct interface
                    // methods, sound even when embeddings are incomplete.
                    if let Some(info) = candidate.type_info.as_ref()
                        && (target_method_mask & info.direct_methods_mask)
                            != info.direct_methods_mask
                    {
                        continue;
                    }
                    // Transitive lower bound over embedded/defined interfaces.
                    if candidate.type_info.as_ref().is_some_and(|info| {
                        (info.is_interface() && !info.embedded.is_empty())
                            || (!info.is_interface() && info.target.is_some())
                    }) {
                        let required_lb = candidates.interface_required_mask(
                            self.workspace,
                            path,
                            candidate,
                            &shadowing,
                            shadowing_complete,
                        );
                        if (target_method_mask & required_lb) != required_lb {
                            continue;
                        }
                    }
                    // Every proved direct interface method is necessary.
                    if candidate.type_info.as_ref().is_some_and(|info| {
                        info.is_interface()
                            && info.embeddings_complete
                            && info.members.iter().any(|name| {
                                !target
                                    .members
                                    .contains_key(&crate::analysis::resolve::member_id(
                                        self.workspace,
                                        path,
                                        name,
                                    ))
                            })
                    }) {
                        continue;
                    }
                } else {
                    // O(1) 64-bit bitmask rejection for plain interfaces with no
                    // embeddings (works for any required method count, even > 64).
                    if let Some(info) = candidate.type_info.as_ref()
                        && info.is_interface()
                        && info.embeddings_complete
                        && info.embedded.is_empty()
                        && (info.direct_methods_mask & required_bitmask) != required_bitmask
                    {
                        continue;
                    }
                    let restricted = mask_enabled
                        .then(|| {
                            candidates.restricted_mask(
                                path,
                                stub.package.as_str(),
                                candidate.name.as_str(),
                            )
                        })
                        .flatten();
                    let needs_coverage = match restricted {
                        Some(mask) if mask & full_mask == full_mask => false,
                        Some(_)
                            if plain_declaration(candidate) || isolated_constructor(candidate) =>
                        {
                            continue;
                        }
                        _ => true,
                    };
                    if needs_coverage {
                        let required_coverage = mask_enabled
                            .then(|| {
                                candidates
                                    .coverage(
                                        self.workspace,
                                        path,
                                        candidate,
                                        &required,
                                        0,
                                        &shadowing,
                                        shadowing_complete,
                                    )
                                    .map(|coverage| coverage & full_mask == full_mask)
                            })
                            .flatten();
                        let possible = required_coverage.unwrap_or_else(|| {
                            if indexed {
                                candidates.may_match(self.workspace, path, candidate, &required)
                            } else {
                                candidates.may_match_ordinary(
                                    self.workspace,
                                    path,
                                    candidate,
                                    &required,
                                )
                            }
                        });
                        if !possible {
                            continue;
                        }
                    }
                }
                let mut fast_match = None;
                // A plain interface's method set is its complete direct member
                // list; compare required methods directly for the subtype
                // direction instead of merging a method set per candidate.
                if !supers
                    && !indexed
                    && let Some(info) = candidate.type_info.as_ref()
                    && info.is_interface()
                    && info.embeddings_complete
                    && info.embedded.is_empty()
                    && !info.members.is_empty()
                {
                    match self.with_sema(|sema| {
                        plain_interface_implements(
                            sema,
                            self.workspace,
                            &mut search,
                            &target,
                            path,
                            candidate,
                            &info.members,
                        )
                    }) {
                        Some(true) => fast_match = Some(true),
                        Some(false) => continue,
                        None => {}
                    }
                }
                if fast_match.is_none() && !supers && !indexed {
                    let restricted = candidates.restricted_methods(
                        path,
                        stub.package.as_str(),
                        candidate.name.as_str(),
                    );
                    let owned;
                    let inventory: Option<&[(&PathBuf, &Symbol)]> = match restricted {
                        Some(methods) => Some(methods),
                        None => {
                            owned = candidates.package_methods(
                                self.workspace,
                                path,
                                candidate.name.as_str(),
                                &required,
                            );
                            owned.as_deref()
                        }
                    };
                    if let Some(methods) = inventory {
                        let mut rejected = false;
                        let mut unknown = false;
                        let mut exact = true;
                        for ((target_id, target_member), &name) in
                            target.members.iter().zip(required.iter())
                        {
                            let Some((method_file, method)) = methods
                                .iter()
                                .find(|(_, symbol)| symbol.name == name)
                                .copied()
                            else {
                                if plain_declaration(candidate) || isolated_constructor(candidate) {
                                    rejected = true;
                                } else {
                                    unknown = true;
                                }
                                break;
                            };
                            if crate::analysis::resolve::member_id(
                                self.workspace,
                                method_file,
                                name,
                            ) != *target_id
                            {
                                rejected = true;
                                break;
                            }
                            let target_shape = *target_shapes
                                .entry(name)
                                .or_insert_with(|| search.receiver_shape(*target_member));
                            match (search.method_shape(method_file, method), target_shape) {
                                (Some(candidate_shape), Some(target_shape)) => {
                                    if candidate_shape != target_shape {
                                        rejected = true;
                                        break;
                                    }
                                }
                                _ => {
                                    unknown = true;
                                    break;
                                }
                            }
                            let matched = self.with_sema(|sema| {
                                search.signatures_match(
                                    sema,
                                    DeclId {
                                        file: path,
                                        symbol: candidate,
                                    },
                                    NamedObject {
                                        name: &method.name,
                                        object: ObjectRef::Method(MethodOrigin::Concrete(DeclId {
                                            file: method_file,
                                            symbol: method,
                                        })),
                                    },
                                    DeclId {
                                        file: target.file,
                                        symbol: target.owner,
                                    },
                                    *target_member,
                                )
                            });
                            if matched != Some(true) {
                                exact = false;
                                break;
                            }
                        }
                        if rejected && !unknown {
                            continue;
                        }
                        if exact && !unknown && !rejected {
                            fast_match = Some(true);
                        }
                    }
                }
                if !indexed {
                    charge_visited(&mut visited, 1)?;
                }
                let plain_interface = supers
                    && candidate.type_info.as_ref().is_some_and(|info| {
                        info.is_interface()
                            && info.embeddings_complete
                            && info.embedded.is_empty()
                            && !info.members.is_empty()
                    });
                let candidate_set = (!plain_interface && fast_match.is_none()).then(|| {
                    self.with_sema(|sema| {
                        MethodSet::new(
                            sema,
                            self.workspace,
                            path,
                            candidate,
                            (!supers).then_some(required.as_slice()),
                        )
                    })
                });
                if candidate_set
                    .as_ref()
                    .is_some_and(|set| set.members.is_empty())
                {
                    continue;
                }
                let matches = match fast_match {
                    Some(matched) => matched,
                    None => match (&candidate_set, supers) {
                        (Some(set), true) if method_packages.is_some() => target.covers(set),
                        (Some(set), false) if method_packages.is_some() => set.covers(&target),
                        (Some(set), true) => {
                            self.with_sema(|sema| search.implements(sema, &target, set))
                        }
                        (Some(set), false) => {
                            self.with_sema(|sema| search.implements(sema, set, &target))
                        }
                        (None, _) => {
                            let members = candidate
                                .type_info
                                .as_ref()
                                .map(|info| &*info.members)
                                .unwrap_or_default();
                            self.with_sema(|sema| {
                                plain_interface_matches(
                                    sema,
                                    self.workspace,
                                    &mut search,
                                    &target,
                                    file,
                                    path,
                                    candidate,
                                    members,
                                )
                            })
                        }
                    },
                };
                let matches = matches
                    && self.with_sema(|sema| {
                        let target = DeclId {
                            file: target.file,
                            symbol: target.owner,
                        };
                        let candidate = DeclId {
                            file: path,
                            symbol: candidate,
                        };
                        let (concrete, interface) = if supers {
                            (target, candidate)
                        } else {
                            (candidate, target)
                        };
                        sema.relations().implementation_matches(concrete, interface) == Some(true)
                    });
                if matches {
                    let detail = self.type_package(path);
                    results.insert(
                        (
                            detail != package,
                            detail,
                            &candidate.name,
                            path.as_path(),
                            candidate.start,
                        ),
                        SymbolTarget {
                            file: path,
                            symbol: candidate,
                        },
                    );
                    if results.len() > 1024 {
                        return Err((
                            crate::error::REQUEST_FAILED,
                            "type hierarchy exceeds 1024 results".into(),
                        ));
                    }
                }
            }
        }
        if self.workspace.trace.queries {
            eprintln!(
                "type hierarchy: {visited} candidate types in {:?}; {} cached method relations",
                started.elapsed(),
                search.matches.len()
            );
        }
        Ok(results.into_values().collect())
    }
}

fn charge_visited(visited: &mut usize, count: usize) -> Result<(), (i32, String)> {
    *visited += count;
    if *visited > 16_384 {
        return Err((
            crate::error::REQUEST_FAILED,
            "type hierarchy exceeds 16384 candidate types".into(),
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct MethodShape {
    parameters: usize,
    results: usize,
    variadic: bool,
}

/// A declaration with complete embeddings, no underlying named type and no
/// embedded members exposes only the receiver methods declared on it.
fn plain_declaration(symbol: &Symbol) -> bool {
    symbol.type_info.as_ref().is_some_and(|info| {
        info.embeddings_complete
            && info.target.is_none()
            && info.embedded.is_empty()
            && !info.is_interface()
    })
}

/// Non-aggregate underlying constructors cannot embed fields, so they have no
/// promotion path; only their own receiver methods exist.
fn isolated_constructor(symbol: &Symbol) -> bool {
    symbol.type_info.is_none()
        && matches!(
            symbol.constructor,
            TypeConstructor::Slice
                | TypeConstructor::Array
                | TypeConstructor::Map
                | TypeConstructor::Chan
                | TypeConstructor::Func
                | TypeConstructor::Pointer
        )
}

fn shape(parsed: &crate::syntax::Signature) -> Option<MethodShape> {
    if !parsed.diagnostics.is_empty() {
        return None;
    }
    Some(MethodShape {
        parameters: parsed.parameters.len(),
        results: parsed.results.len(),
        variadic: parsed
            .parameters
            .last()
            .is_some_and(|parameter| parameter.variadic),
    })
}
