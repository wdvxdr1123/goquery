//! Shared cross-file semantic occurrence search; keeps only bounded location rows.
use super::locations;
use super::{Context, SourceLocation, SourceRange};
use crate::analysis::resolve::{self, NameProbe};
use crate::analysis::sema::{
    MemberDeclId, MethodOrigin, SemanticObject, SymbolOrigin, lexical_name_spans,
    lexical_qualified_name_spans,
};
use crate::bloom::Fingerprint;
use crate::index::{IndexedFile, IndexedSymbol as Symbol};
use crate::text::SourceMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
enum ExcludeSpan<'b> {
    None,
    AtStart(&'b Path, usize),
    Exact(&'b Path, usize, usize),
}

impl ExcludeSpan<'_> {
    fn matches(self, candidate: &Path, span: &Range<usize>) -> bool {
        match self {
            Self::None => false,
            Self::AtStart(file, start) => candidate == file && span.start == start,
            Self::Exact(file, start, end) => {
                candidate == file && span.start == start && span.end == end
            }
        }
    }
}

/// Configuration for a unified cross-file semantic occurrence search.
#[derive(Clone, Copy)]
pub(super) struct OccurrenceSearch<'b> {
    name: &'b str,
    qualified_target: Option<&'b Path>,
    exclude: ExcludeSpan<'b>,
    trace_query: Option<&'static str>,
    missing_source_error: Option<&'static str>,
}

impl<'b> OccurrenceSearch<'b> {
    pub(super) fn new(name: &'b str) -> Self {
        Self {
            name,
            qualified_target: None,
            exclude: ExcludeSpan::None,
            trace_query: None,
            missing_source_error: None,
        }
    }

    fn qualified_for(mut self, target_file: Option<&'b Path>) -> Self {
        self.qualified_target = target_file;
        self
    }

    fn exclude_start(mut self, exclude: bool, file: &'b Path, start: usize) -> Self {
        if exclude {
            self.exclude = ExcludeSpan::AtStart(file, start);
        }
        self
    }

    fn exclude_exact(mut self, exclude: bool, file: &'b Path, start: usize, end: usize) -> Self {
        if exclude {
            self.exclude = ExcludeSpan::Exact(file, start, end);
        }
        self
    }

    fn trace(mut self, query: Option<&'static str>) -> Self {
        self.trace_query = query;
        self
    }

    fn missing_source_error(mut self, message: &'static str) -> Self {
        self.missing_source_error = Some(message);
        self
    }
}

/// Per-phase timing and pruning counts collected during `search_occurrences`.
#[derive(Default)]
pub(super) struct SearchProfile {
    pub(super) candidate_count: usize,
    pub(super) lexical_candidates: usize,
    pub(super) candidate_time: Duration,
    pub(super) source_time: Duration,
    pub(super) syntax_time: Duration,
    pub(super) resolve_time: Duration,
}

fn add_elapsed(target: &mut Duration, phase: Option<Instant>) {
    if let Some(phase) = phase {
        *target += phase.elapsed();
    }
}

pub(super) fn is_same_package(
    candidate: &Path,
    stub: &IndexedFile,
    target_file: &Path,
    target_package: &str,
) -> bool {
    candidate.parent() == target_file.parent() && stub.package == target_package
}

fn matches_package_symbol(
    obj: &SemanticObject<'_>,
    target_file: &Path,
    target: &Symbol,
    package_global_only: bool,
) -> bool {
    let decl = match obj {
        SemanticObject::Const(SymbolOrigin::Package(decl))
        | SemanticObject::TypeName {
            origin: SymbolOrigin::Package(decl),
            ..
        }
        | SemanticObject::Var {
            origin: SymbolOrigin::Package(decl),
            ..
        }
        | SemanticObject::Func(decl) => Some(*decl),
        SemanticObject::Method(MethodOrigin::Concrete(decl)) if !package_global_only => Some(*decl),
        _ => None,
    };
    decl.is_some_and(|decl| decl.file == target_file && decl.symbol.start == target.start)
}

impl<'a, View> Context<'a, View> {
    pub(super) fn same_package_files(
        &self,
        target_file: &Path,
    ) -> Vec<(&'a PathBuf, &'a IndexedFile)> {
        let Some(target_stub) = self.workspace.files.get(target_file) else {
            return Vec::new();
        };
        let target_package = target_stub.package.as_str();
        self.workspace
            .files
            .iter()
            .filter(|(file, stub)| is_same_package(file, stub, target_file, target_package))
            .map(|(file, stub)| (file, stub.as_ref()))
            .collect()
    }

    pub(super) fn scoped_symbol_candidates(
        &self,
        target_file: &Path,
        symbol: &Symbol,
        origin: &Path,
    ) -> Vec<(&'a PathBuf, &'a IndexedFile)> {
        let mut candidates = self.resolver().reference_candidates(target_file, symbol);
        let scope = self.workspace.reference_scope(origin);
        candidates.retain(|(candidate, _)| scope.contains(candidate, target_file));
        candidates
    }

    fn scoped_visibility_candidates(
        &self,
        target_file: &Path,
        name: &str,
        origin: &Path,
    ) -> Vec<(&'a PathBuf, &'a IndexedFile)> {
        if !self.workspace.files.contains_key(target_file) {
            return Vec::new();
        }
        let mut candidates = if resolve::exported(name) {
            self.resolver().dependent_candidates(target_file)
        } else {
            self.same_package_files(target_file)
        };
        let scope = self.workspace.reference_scope(origin);
        candidates.retain(|(file, _)| scope.contains(file, target_file));
        candidates
    }

    /// Unified cross-file occurrence search shared by references, incoming calls,
    /// and rename. Candidate sources are loaded transiently and never retained.
    pub(super) fn search_occurrences<F>(
        &mut self,
        candidates: Vec<(&'a PathBuf, &'a IndexedFile)>,
        search: OccurrenceSearch<'_>,
        mut visit: F,
    ) -> Result<SearchProfile, (i32, String)>
    where
        F: FnMut(
            &'a Path,
            &'a IndexedFile,
            &str,
            &SourceMap<'_>,
            Range<usize>,
            SemanticObject<'a>,
        ) -> Result<(), (i32, String)>,
    {
        if search.name == "_" {
            return Ok(SearchProfile::default());
        }
        if let Some(query) = search.trace_query {
            crate::analysis::resolve::trace_candidates(self.workspace, query, candidates.len());
        }
        let profile_enabled = self.workspace.trace.queries;
        let mut profile = SearchProfile {
            candidate_count: candidates.len(),
            ..SearchProfile::default()
        };
        let target_import = search
            .qualified_target
            .and_then(|file| self.workspace.import_path(file));
        let target_package = search.qualified_target.and_then(|file| {
            self.workspace
                .files
                .get(file)
                .map(|stub| stub.package.as_str())
        });
        let fingerprint = Fingerprint::new(search.name.as_bytes());
        for (candidate, stub) in candidates {
            self.check_cancelled()?;
            if !stub.identifiers.may_contain_fingerprint(fingerprint) {
                continue;
            }
            profile.lexical_candidates += 1;
            let phase = profile_enabled.then(Instant::now);
            let source = match self.workspace.source(candidate) {
                Some(source) => source,
                None => {
                    if let Some(message) = search.missing_source_error {
                        return Err((crate::error::REQUEST_FAILED, message.to_owned()));
                    }
                    continue;
                }
            };
            if !source.contains(search.name) {
                add_elapsed(&mut profile.source_time, phase);
                continue;
            }
            add_elapsed(&mut profile.source_time, phase);
            let phase = profile_enabled.then(Instant::now);
            let spans = match search.qualified_target {
                Some(target_file)
                    if !target_package
                        .is_some_and(|pkg| is_same_package(candidate, stub, target_file, pkg)) =>
                {
                    let qualifiers: Vec<_> = stub
                        .imports
                        .iter()
                        .filter(|import| Some(import.path.as_str()) == target_import.as_deref())
                        .filter_map(|import| self.resolver().import_name(candidate, import))
                        .collect();
                    if qualifiers.contains(&".") {
                        lexical_name_spans(&source, stub, search.name)
                    } else {
                        lexical_qualified_name_spans(&source, stub, search.name, &qualifiers)
                    }
                }
                _ => lexical_name_spans(&source, stub, search.name),
            };
            if spans.is_empty() {
                add_elapsed(&mut profile.syntax_time, phase);
                continue;
            }
            let map = SourceMap::new(&source);
            add_elapsed(&mut profile.syntax_time, phase);
            let phase = profile_enabled.then(Instant::now);
            for span in spans {
                self.check_cancelled()?;
                if search.exclude.matches(candidate, &span) {
                    continue;
                }
                let key = [span.start as u32, span.end as u32];
                let Some(obj) = self.with_sema(|sema| sema.resolve_offset(candidate, &source, key))
                else {
                    continue;
                };
                visit(candidate.as_path(), stub, &source, &map, span, obj)?;
            }
            add_elapsed(&mut profile.resolve_time, phase);
        }
        Ok(profile)
    }

    /// Cross-file occurrence search specialized for a package-level symbol or concrete method.
    pub(super) fn search_symbol_occurrences<F>(
        &mut self,
        origin: &Path,
        target_file: &Path,
        target: &Symbol,
        include_declaration: bool,
        trace_query: Option<&'static str>,
        mut visit: F,
    ) -> Result<SearchProfile, (i32, String)>
    where
        F: FnMut(
            &'a Path,
            &'a IndexedFile,
            &str,
            &SourceMap<'_>,
            Range<usize>,
        ) -> Result<(), (i32, String)>,
    {
        if target.name == "_" {
            return Ok(SearchProfile::default());
        }
        let candidate_phase = self.workspace.trace.queries.then(Instant::now);
        let candidates = self.scoped_symbol_candidates(target_file, target, origin);
        let candidate_time = candidate_phase.map_or(Duration::ZERO, |phase| phase.elapsed());
        let package_global_only = target.receiver.is_none();
        let search = OccurrenceSearch::new(target.name.as_str())
            .qualified_for(package_global_only.then_some(target_file))
            .exclude_start(!include_declaration, target_file, target.start)
            .trace(trace_query);
        let mut profile = self.search_occurrences(
            candidates,
            search,
            |candidate, stub, source, map, span, obj| {
                if matches_package_symbol(&obj, target_file, target, package_global_only) {
                    visit(candidate, stub, source, map, span)?;
                }
                Ok(())
            },
        )?;
        profile.candidate_time = candidate_time;
        Ok(profile)
    }

    /// Anonymous fields keep declaration-site identity across copies and files.
    pub(crate) fn inline_field_references(
        &mut self,
        target_file: &Path,
        selection: &Range<usize>,
        name: &str,
        origin: &Path,
        include_declaration: bool,
    ) -> Result<Vec<SourceLocation<'a>>, (i32, String)> {
        if name == "_" || !self.workspace.files.contains_key(target_file) {
            return Ok(Vec::new());
        }
        let target_sel = [
            u32::try_from(selection.start).unwrap_or(u32::MAX),
            u32::try_from(selection.end).unwrap_or(u32::MAX),
        ];
        let candidates = self.scoped_visibility_candidates(target_file, name, origin);
        let search = OccurrenceSearch::new(name)
            .exclude_exact(
                !include_declaration,
                target_file,
                selection.start,
                selection.end,
            )
            .missing_source_error("unable to read anonymous-field reference candidate");
        let mut locations = Vec::new();
        self.search_occurrences(
            candidates,
            search,
            |file, _stub, _source, map, span, obj| {
                if let SemanticObject::Field(member) = obj
                    && !member.builtin
                    && member.file == target_file
                    && member.selection == target_sel
                {
                    locations::push(&mut locations, file, map, span)?;
                }
                Ok(())
            },
        )?;
        Ok(locations)
    }

    pub(crate) fn global_references(
        &mut self,
        file: &Path,
        _index: &NameProbe,
        target_file: &Path,
        target: &Symbol,
        include_declaration: bool,
        query_started: Instant,
    ) -> Result<Vec<SourceLocation<'a>>, (i32, String)> {
        if target.name == "_" {
            return Ok(Vec::new());
        }
        let initial_time = query_started.elapsed();
        let mut locations = Vec::new();
        let profile = self.search_symbol_occurrences(
            file,
            target_file,
            target,
            include_declaration,
            Some("references"),
            |candidate, _stub, _source, map, span| {
                locations::push(&mut locations, candidate, map, span)
            },
        )?;
        if self.workspace.trace.queries {
            eprintln!(
                "references identifiers: {}/{} candidates",
                profile.lexical_candidates, profile.candidate_count
            );
            eprintln!(
                "references profile: initial={initial_time:?} candidates={:?} source={:?} syntax={:?} scope={:?} resolve={:?} total={:?}",
                profile.candidate_time,
                profile.source_time,
                profile.syntax_time,
                Duration::ZERO,
                profile.resolve_time,
                query_started.elapsed()
            );
        }
        Ok(locations)
    }

    pub(crate) fn member_references(
        &mut self,
        target: MemberDeclId<'_>,
        _index: &NameProbe,
        include_declaration: bool,
        origin: &Path,
    ) -> Result<Vec<SourceLocation<'a>>, (i32, String)> {
        let identity = target;
        let workspace = self.workspace;
        let Some(target) = target.describe(workspace) else {
            return Ok(Vec::new());
        };
        if target.name == "_" {
            return Ok(Vec::new());
        }
        let Some((decl_file, _)) = workspace.files.get_key_value(target.file) else {
            return Ok(Vec::new());
        };
        let mut locations = Vec::new();
        if include_declaration
            && target.embedded
            && let Some(data) = target.data(workspace)
        {
            locations.push(SourceLocation {
                file: decl_file.as_path(),
                range: SourceRange::indexed_selection(&data.selection),
            });
        }
        let candidates = self.scoped_visibility_candidates(target.file, target.name, origin);
        let search = OccurrenceSearch::new(target.name)
            .exclude_exact(
                !include_declaration,
                decl_file.as_path(),
                identity.selection[0] as usize,
                identity.selection[1] as usize,
            )
            .trace(Some("references"));
        self.search_occurrences(
            candidates,
            search,
            |file, _stub, _source, map, span, obj| {
                if matches!(
                    obj,
                    SemanticObject::Field(member)
                        | SemanticObject::Method(MethodOrigin::Interface(member))
                        if member.indexed(workspace) == Some(identity)
                ) {
                    locations::push(&mut locations, file, map, span)?;
                }
                Ok(())
            },
        )?;
        Ok(locations)
    }
}
