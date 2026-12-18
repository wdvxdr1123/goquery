//! Request-scoped per-file environment cache unifying imports, package lookups, and type names.

use super::{UnqualifiedLookup, View};
use crate::analysis::engine::budget::MAX_DECL_CACHE;
use crate::analysis::engine::obj::DeclId;
use crate::analysis::engine::scope as locals;
use crate::fxhash::{FxHashMap, FxHashSet};
use crate::workspace::{BuildView, Workspace};
use std::ops::{Bound, Range};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAX_ENV_CACHE_BYTES: usize = 64 * 1024;
const MAX_IMPORT_HEADER_BYTES: usize = 16 * 1024;
const MAX_PKG_METHOD_INDICES: usize = 64;
const MAX_PKG_METHODS: usize = 4096;
const MAX_METHOD_HEADERS: usize = 64;
const MAX_METHOD_HEADER_BYTES: usize = 32 * 1024;
const MAX_SCRATCH_FILES: usize = 8;
const MAX_SCRATCH_BYTES: usize = 256 * 1024;
const MAX_SCRATCH_FILE_BYTES: usize = 64 * 1024;
const MAX_SLICE_BYTES: usize = 16 * 1024;

struct ScratchEntry<'a> {
    file: &'a Path,
    text: Box<str>,
}

/// Request-scoped bounded LRU cache of closed-file sources.
/// Dropped automatically at request end so closed files are never retained.
#[derive(Default)]
pub(super) struct SourceScratch<'a> {
    entries: Vec<ScratchEntry<'a>>,
    bytes: usize,
}

impl<'a> SourceScratch<'a> {
    pub(super) fn slice(
        &mut self,
        ws: &'a Workspace,
        file: &Path,
        span: Range<usize>,
    ) -> Option<String> {
        let length = span.end.checked_sub(span.start)?;
        if length > MAX_SLICE_BYTES {
            return None;
        }
        if let Some(open) = ws.open_source(file) {
            return open.get(span).map(str::to_owned);
        }
        let Some((path, _)) = ws.files.get_key_value(file) else {
            return ws.source_slice(file, span);
        };
        let path = path.as_path();
        if let Some(pos) = self.entries.iter().position(|entry| entry.file == path) {
            self.entries[..=pos].rotate_right(1);
            return self.entries[0].text.get(span).map(str::to_owned);
        }
        let mut handle = std::fs::File::open(path).ok()?;
        let size = handle.metadata().ok()?.len();
        if size > crate::index::MAX_FILE_BYTES || span.end as u64 > size {
            return None;
        }
        if size as usize <= MAX_SCRATCH_FILE_BYTES {
            use std::io::Read;
            let mut source = String::with_capacity(size as usize);
            if handle
                .by_ref()
                .take(MAX_SCRATCH_FILE_BYTES as u64 + 1)
                .read_to_string(&mut source)
                .is_ok()
                && source.len() <= MAX_SCRATCH_FILE_BYTES
            {
                let slice = source.get(span).map(str::to_owned);
                self.insert(path, source.into_boxed_str());
                return slice;
            }
            return Self::read_slice_from_handle(&mut handle, span, length);
        }
        Self::read_slice_from_handle(&mut handle, span, length)
    }

    pub(super) fn prefix(
        &mut self,
        ws: &'a Workspace,
        file: &Path,
        limit: usize,
    ) -> Option<String> {
        let limit = limit.min(crate::index::MAX_FILE_BYTES as usize);
        if let Some(open) = ws.open_source(file) {
            return Some(Self::trim_prefix(open, limit).to_owned());
        }
        let Some((path, _)) = ws.files.get_key_value(file) else {
            return ws.source_prefix(file, limit);
        };
        let path = path.as_path();
        if let Some(pos) = self.entries.iter().position(|entry| entry.file == path) {
            self.entries[..=pos].rotate_right(1);
            return Some(Self::trim_prefix(&self.entries[0].text, limit).to_owned());
        }
        let mut handle = std::fs::File::open(path).ok()?;
        let size = handle.metadata().ok()?.len();
        if size > crate::index::MAX_FILE_BYTES {
            return None;
        }
        if size as usize <= MAX_SCRATCH_FILE_BYTES {
            use std::io::{Read, Seek, SeekFrom};
            let mut source = String::with_capacity(size as usize);
            if handle
                .by_ref()
                .take(MAX_SCRATCH_FILE_BYTES as u64 + 1)
                .read_to_string(&mut source)
                .is_ok()
                && source.len() <= MAX_SCRATCH_FILE_BYTES
            {
                let prefix = Self::trim_prefix(&source, limit).to_owned();
                self.insert(path, source.into_boxed_str());
                return Some(prefix);
            }
            handle.seek(SeekFrom::Start(0)).ok()?;
        }
        Self::read_prefix_from_handle(handle, size, limit)
    }

    fn insert(&mut self, file: &'a Path, text: Box<str>) {
        let len = text.len();
        if len > MAX_SCRATCH_FILE_BYTES || len > MAX_SCRATCH_BYTES {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|entry| entry.file == file) {
            let old = self.entries.remove(pos);
            self.bytes = self.bytes.saturating_sub(old.text.len());
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= MAX_SCRATCH_FILES
                || self.bytes.saturating_add(len) > MAX_SCRATCH_BYTES)
        {
            if let Some(evicted) = self.entries.pop() {
                self.bytes = self.bytes.saturating_sub(evicted.text.len());
            }
        }
        self.bytes = self.bytes.saturating_add(len);
        self.entries.insert(0, ScratchEntry { file, text });
    }

    fn read_slice_from_handle(
        handle: &mut std::fs::File,
        span: Range<usize>,
        length: usize,
    ) -> Option<String> {
        use std::io::{Read, Seek, SeekFrom};
        handle.seek(SeekFrom::Start(span.start as u64)).ok()?;
        let mut bytes = vec![0u8; length];
        handle.read_exact(&mut bytes).ok()?;
        String::from_utf8(bytes).ok()
    }

    fn read_prefix_from_handle(handle: std::fs::File, length: u64, limit: usize) -> Option<String> {
        use std::io::Read;
        let mut bytes = Vec::with_capacity((length as usize).min(limit));
        handle.take(limit as u64).read_to_end(&mut bytes).ok()?;
        if let Err(error) = std::str::from_utf8(&bytes) {
            if error.error_len().is_some() {
                return None;
            }
            bytes.truncate(error.valid_up_to());
        }
        String::from_utf8(bytes).ok()
    }

    fn trim_prefix(source: &str, limit: usize) -> &str {
        let mut end = source.len().min(limit);
        while !source.is_char_boundary(end) {
            end -= 1;
        }
        &source[..end]
    }
}

pub(crate) struct PkgMethodIndex<'a> {
    pub(crate) by_recv_and_name: FxHashMap<(&'a str, &'a str), Vec<DeclId<'a>>>,
    pub(crate) alias_methods_by_name: FxHashMap<&'a str, Vec<DeclId<'a>>>,
    pub(crate) by_recv: FxHashMap<&'a str, Vec<DeclId<'a>>>,
    pub(crate) alias_methods: Vec<DeclId<'a>>,
}

impl<'a> PkgMethodIndex<'a> {
    fn build(workspace: &'a Workspace, decl_file: &'a Path, view: BuildView<'a>) -> Option<Self> {
        let mut alias_names: FxHashSet<&'a str> = FxHashSet::default();
        let mut files: Vec<(&'a PathBuf, &'a crate::index::IndexedFile)> = Vec::new();
        for (file, stub) in workspace.package_files_in_view(decl_file, view) {
            for sym in &stub.symbols {
                if sym.is_type() && sym.alias {
                    alias_names.insert(sym.name.as_str());
                    if alias_names.len() > MAX_PKG_METHODS {
                        return None;
                    }
                }
            }
            files.push((file, stub));
        }

        let mut by_recv_and_name: FxHashMap<(&'a str, &'a str), Vec<DeclId<'a>>> =
            FxHashMap::default();
        let mut alias_methods_by_name: FxHashMap<&'a str, Vec<DeclId<'a>>> = FxHashMap::default();
        let mut by_recv: FxHashMap<&'a str, Vec<DeclId<'a>>> = FxHashMap::default();
        let mut alias_methods: Vec<DeclId<'a>> = Vec::new();
        let mut count = 0usize;
        for (file, stub) in files {
            let has_dot = stub.imports.iter().any(|import| import.is_dot());
            for method in &stub.symbols {
                if !method.is_method() {
                    continue;
                }
                count += 1;
                if count > MAX_PKG_METHODS {
                    return None;
                }
                let decl = DeclId {
                    file: file.as_path(),
                    symbol: method,
                };
                let non_blank = method.name != "_";
                match method.receiver.as_deref() {
                    Some(recv) => {
                        by_recv_and_name
                            .entry((recv, method.name.as_str()))
                            .or_default()
                            .push(decl);
                        if non_blank {
                            by_recv.entry(recv).or_default().push(decl);
                        }
                        if has_dot || alias_names.contains(recv) {
                            alias_methods_by_name
                                .entry(method.name.as_str())
                                .or_default()
                                .push(decl);
                            if non_blank {
                                alias_methods.push(decl);
                            }
                        }
                    }
                    None => {
                        alias_methods_by_name
                            .entry(method.name.as_str())
                            .or_default()
                            .push(decl);
                        if non_blank {
                            alias_methods.push(decl);
                        }
                    }
                }
            }
        }
        Some(Self {
            by_recv_and_name,
            alias_methods_by_name,
            by_recv,
            alias_methods,
        })
    }
}

pub(crate) struct MethodHeader {
    pub(crate) start: usize,
    pub(crate) text: String,
    pub(crate) parsed: crate::syntax::Signature,
    pub(crate) receiver_names: Vec<Range<usize>>,
}

#[derive(Default)]
struct MethodHeaders<'a> {
    entries: FxHashMap<DeclId<'a>, Arc<MethodHeader>>,
    bytes: usize,
}

/// Outer `Option`: `None` means shadowed by an import or non-type declaration
/// (universe lookup disallowed). Inner `Option`: `Some(decl)` for a resolved
/// type declaration, `None` for universe fallback.
pub(crate) type TypeNameLookup<'a> = Option<Option<DeclId<'a>>>;

#[derive(Default)]
struct FileEnvEntry<'a> {
    imports: FxHashMap<Box<str>, Option<([u32; 2], &'a Path)>>,
    import_spans: Option<Vec<[u32; 2]>>,
    imported_decls: FxHashMap<Box<str>, FxHashMap<Box<str>, Option<DeclId<'a>>>>,
    unqualified: FxHashMap<Box<str>, UnqualifiedLookup<'a>>,
    type_names: FxHashMap<Box<str>, TypeNameLookup<'a>>,
}

/// Bounded per-file lookup cache shared across [`DeclTable`] and type resolution.
pub(crate) struct FileEnvCache<'a> {
    view: BuildView<'a>,
    files: FxHashMap<&'a Path, FileEnvEntry<'a>>,
    entries: usize,
    bytes: usize,
    pkg_methods: FxHashMap<(&'a Path, &'a str, bool), Option<PkgMethodIndex<'a>>>,
    method_headers: MethodHeaders<'a>,
    source_scratch: SourceScratch<'a>,
}

impl<'a> FileEnvCache<'a> {
    pub(crate) fn new(view: BuildView<'a>) -> Self {
        Self {
            view,
            files: FxHashMap::default(),
            entries: 0,
            bytes: 0,
            pkg_methods: FxHashMap::default(),
            method_headers: MethodHeaders::default(),
            source_scratch: SourceScratch::default(),
        }
    }

    pub(crate) fn source_slice(
        &mut self,
        ws: &'a Workspace,
        file: &Path,
        span: Range<usize>,
    ) -> Option<String> {
        self.source_scratch.slice(ws, file, span)
    }

    pub(crate) fn pkg_method_index(
        &mut self,
        ws: &'a Workspace,
        decl_file: &'a Path,
    ) -> Option<&PkgMethodIndex<'a>> {
        let dir = decl_file.parent()?;
        let stub = ws.files.get(decl_file)?;
        let key = (dir, stub.package.as_str(), ws.is_detached(decl_file));
        if !self.pkg_methods.contains_key(&key) && self.pkg_methods.len() < MAX_PKG_METHOD_INDICES {
            let built = PkgMethodIndex::build(ws, decl_file, self.view);
            self.pkg_methods.insert(key, built);
        }
        self.pkg_methods.get(&key).and_then(Option::as_ref)
    }

    pub(crate) fn method_header(
        &mut self,
        ws: &'a Workspace,
        declaration: DeclId<'a>,
    ) -> Option<Arc<MethodHeader>> {
        if let Some(header) = self.method_headers.entries.get(&declaration) {
            return Some(Arc::clone(header));
        }
        let method = declaration.symbol;
        let span = method.declaration()?;
        let end = method.body().map_or(span.end, |body| body.start);
        let text = self
            .source_scratch
            .slice(ws, declaration.file, span.start..end)?;
        let parsed = crate::syntax::parse_signature(&text);
        if !parsed.diagnostics.is_empty() || !parsed.type_parameters.is_empty() {
            return None;
        }
        let receiver_names =
            locals::receiver_parameters(&text, &parsed.receiver.first()?.annotation);
        let header = Arc::new(MethodHeader {
            start: span.start,
            text,
            parsed,
            receiver_names,
        });
        if self.method_headers.entries.len() < MAX_METHOD_HEADERS
            && self.method_headers.bytes + header.text.len() <= MAX_METHOD_HEADER_BYTES
        {
            self.method_headers.bytes += header.text.len();
            self.method_headers
                .entries
                .insert(declaration, Arc::clone(&header));
        }
        Some(header)
    }

    fn can_insert(&self, extra_bytes: usize) -> bool {
        self.entries < MAX_DECL_CACHE
            && self.bytes.saturating_add(extra_bytes) <= MAX_ENV_CACHE_BYTES
    }

    fn record_insert(&mut self, extra_bytes: usize) {
        self.entries += 1;
        self.bytes = self.bytes.saturating_add(extra_bytes);
    }

    pub(crate) fn find_import(
        &mut self,
        ws: &'a Workspace,
        file: &'a Path,
        alias: &str,
    ) -> Option<([u32; 2], &'a Path)> {
        let file = ws.files.get_key_value(file)?.0.as_path();
        if let Some(&cached) = self.files.get(file).and_then(|e| e.imports.get(alias)) {
            return cached;
        }
        let resolved = Self::compute_import_dir(ws, self.view, file, alias).map(
            |(import_index, target_dir)| {
                let import_path_span = self.import_path_span(ws, file, import_index);
                (import_path_span, target_dir)
            },
        );
        let limit_ok = if resolved.is_some() {
            self.can_insert(alias.len())
        } else {
            self.entries < MAX_DECL_CACHE / 2
                && self.bytes.saturating_add(alias.len()) <= MAX_ENV_CACHE_BYTES
        };
        if limit_ok {
            self.files
                .entry(file)
                .or_default()
                .imports
                .insert(alias.into(), resolved);
            self.record_insert(alias.len());
        }
        resolved
    }

    fn import_path_span(&mut self, ws: &'a Workspace, file: &'a Path, index: usize) -> [u32; 2] {
        if let Some(spans) = self
            .files
            .get(file)
            .and_then(|entry| entry.import_spans.as_ref())
        {
            return spans.get(index).copied().unwrap_or([0, 0]);
        }
        let Some(stub) = ws.files.get(file) else {
            return [0, 0];
        };
        let spans = self.collect_import_spans(ws, file, stub);
        let span = spans.get(index).copied().unwrap_or([0, 0]);
        let extra_bytes = spans.len().saturating_mul(std::mem::size_of::<[u32; 2]>());
        if self.bytes.saturating_add(extra_bytes) <= MAX_ENV_CACHE_BYTES {
            self.bytes = self.bytes.saturating_add(extra_bytes);
            self.files.entry(file).or_default().import_spans = Some(spans);
        }
        span
    }

    fn collect_import_spans(
        &mut self,
        ws: &'a Workspace,
        file: &'a Path,
        stub: &'a crate::index::IndexedFile,
    ) -> Vec<[u32; 2]> {
        let expected = stub.imports.len();
        if expected == 0 {
            return Vec::new();
        }
        let first_decl = stub
            .symbols
            .iter()
            .filter_map(|sym| sym.declaration().map(|decl| decl.start))
            .chain(stub.constant_groups.iter().map(|group| group[0] as usize))
            .min();
        if let Some(open) = ws.open_source(file) {
            if let Some(limit) =
                first_decl.filter(|&end| end <= open.len() && open.is_char_boundary(end))
            {
                let spans = Self::scan_import_spans(&open[..limit], expected);
                if spans.len() == expected {
                    return spans;
                }
            }
            return Self::scan_import_spans(open, expected);
        }
        let limit = first_decl
            .filter(|&end| end <= MAX_IMPORT_HEADER_BYTES)
            .unwrap_or(MAX_IMPORT_HEADER_BYTES);
        let Some(prefix) = self.source_scratch.prefix(ws, file, limit) else {
            return Vec::new();
        };
        Self::scan_import_spans(&prefix, expected)
    }

    fn scan_import_spans(header: &str, max_imports: usize) -> Vec<[u32; 2]> {
        let mut spans = Vec::with_capacity(max_imports.min(64));
        crate::syntax::visit_import_spans(header, |spec| {
            if spans.len() >= max_imports {
                return;
            }
            if header
                .get(spec.path.clone())
                .and_then(crate::syntax::decode_import_path)
                .is_none()
            {
                return;
            }
            let span = match (u32::try_from(spec.path.start), u32::try_from(spec.path.end)) {
                (Ok(start), Ok(end)) => [start, end],
                _ => [0, 0],
            };
            spans.push(span);
        });
        spans
    }

    fn compute_import_dir(
        ws: &'a Workspace,
        view: BuildView<'a>,
        file: &'a Path,
        alias: &str,
    ) -> Option<(usize, &'a Path)> {
        let resolver = View::new(ws, view);
        let (imp_idx, imp) = ws
            .files
            .get(file)?
            .imports
            .iter()
            .enumerate()
            .find(|(_, imp)| {
                !imp.is_dot() && !imp.is_blank() && resolver.import_name(file, imp) == Some(alias)
            })?;
        if let Some((p, _)) = resolver.imported_symbol_iter(file, alias).next() {
            return p.parent().map(|dir| (imp_idx, dir));
        }
        let import_path = imp.path.as_str();
        for (mod_root, mod_path) in &ws.modules {
            let suffix = if mod_path == "std" {
                import_path
            } else if import_path == mod_path {
                ""
            } else if let Some(suffix) = import_path
                .strip_prefix(mod_path.as_str())
                .and_then(|suffix| suffix.strip_prefix('/'))
            {
                suffix
            } else {
                continue;
            };
            let candidate = mod_root.join(suffix);
            if ws.directory_import_path(&candidate).as_deref() != Some(import_path) {
                continue;
            }
            if let Some((file_path, _)) = ws
                .files
                .range::<Path, _>((Bound::Included(candidate.as_path()), Bound::Unbounded))
                .take_while(|(path, _)| path.starts_with(&candidate))
                .find(|(path, _)| {
                    path.parent() == Some(candidate.as_path()) && view.visible(ws, path)
                })
            {
                return file_path.parent().map(|dir| (imp_idx, dir));
            }
        }
        None
    }

    pub(crate) fn resolve_unqualified(
        &mut self,
        ws: &'a Workspace,
        file: &'a Path,
        name: &str,
    ) -> UnqualifiedLookup<'a> {
        let Some(file) = ws.files.get_key_value(file).map(|(p, _)| p.as_path()) else {
            return UnqualifiedLookup::NotFound;
        };
        if let Some(&cached) = self.files.get(file).and_then(|e| e.unqualified.get(name)) {
            return cached;
        }
        let result = View::new(ws, self.view).unqualified_lookup(file, name);
        if self.can_insert(name.len()) {
            self.files
                .entry(file)
                .or_default()
                .unqualified
                .insert(name.into(), result);
            self.record_insert(name.len());
        }
        result
    }

    pub(crate) fn resolve_imported(
        &mut self,
        ws: &'a Workspace,
        file: &'a Path,
        alias: &str,
        name: &str,
    ) -> Option<DeclId<'a>> {
        let file = ws.files.get_key_value(file)?.0.as_path();
        if let Some(&cached) = self
            .files
            .get(file)
            .and_then(|e| e.imported_decls.get(alias))
            .and_then(|m| m.get(name))
        {
            return cached;
        }
        let resolved = Self::resolve_imported_uncached(ws, self.view, file, alias, name);
        let extra_bytes = alias.len().saturating_add(name.len());
        if self.can_insert(extra_bytes) {
            let entry = self.files.entry(file).or_default();
            let members = entry.imported_decls.entry(alias.into()).or_default();
            if !members.contains_key(name) {
                members.insert(name.into(), resolved);
                self.record_insert(extra_bytes);
            }
        }
        resolved
    }

    fn resolve_imported_uncached(
        ws: &'a Workspace,
        view: BuildView<'a>,
        file: &'a Path,
        alias: &str,
        name: &str,
    ) -> Option<DeclId<'a>> {
        let probe = crate::bloom::Fingerprint::new(name.as_bytes());
        let mut candidates = View::new(ws, view)
            .imported_symbol_candidates(file, alias, Some(probe))
            .filter(|(_, symbol)| symbol.name == name);
        let (file, symbol) = candidates.next()?;
        candidates
            .next()
            .is_none()
            .then_some(DeclId { file, symbol })
    }

    pub(crate) fn resolve_type_name(
        &mut self,
        ws: &'a Workspace,
        origin: &Path,
        name: &str,
    ) -> TypeNameLookup<'a> {
        if let Some(&found) = self
            .files
            .get(origin)
            .and_then(|entry| entry.type_names.get(name))
        {
            return found;
        }
        let file = ws.files.get_key_value(origin)?.0.as_path();
        let resolver = View::new(ws, self.view);
        let found = if name.contains('.') {
            resolver
                .resolve_type_declaration(file, name)
                .map(|(f, s)| (f.as_path(), s))
        } else if resolver.imported_name(file, name) {
            if self.can_insert(name.len()) {
                self.files
                    .entry(file)
                    .or_default()
                    .type_names
                    .insert(name.into(), None);
                self.record_insert(name.len());
            }
            return None;
        } else {
            match self.resolve_unqualified(ws, file, name) {
                UnqualifiedLookup::Found(f, symbol) => Some((f.as_path(), symbol)),
                UnqualifiedLookup::Ambiguous | UnqualifiedLookup::NotFound => None,
            }
        };
        let found = match found {
            Some((f, symbol)) if symbol.is_type() => Some(Some(DeclId { file: f, symbol })),
            Some(_) => None,
            None => Some(None),
        };
        if self.can_insert(name.len()) {
            self.files
                .entry(file)
                .or_default()
                .type_names
                .insert(name.into(), found);
            self.record_insert(name.len());
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_SCRATCH_BYTES, MAX_SCRATCH_FILE_BYTES, MAX_SCRATCH_FILES, SourceScratch};
    use crate::index::index_source;
    use crate::workspace::Workspace;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "goquery_scratch_{label}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn source_scratch_caches_closed_files_respects_open_and_evicts_lru() {
        let dir = unique_temp_dir("lru");
        let mut ws = Workspace::default();
        let mut paths = Vec::new();
        for i in 0..(MAX_SCRATCH_FILES + 2) {
            let path = dir.join(format!("f{i}.go"));
            let content = format!("package p\n// file {i}\nfunc F{i}() int {{ return {i} }}\n");
            fs::write(&path, &content).unwrap();
            ws.files
                .insert(path.clone(), std::sync::Arc::new(index_source(&content)));
            paths.push((path, content));
        }
        // Oversized closed file (> 64 KiB) must NOT be cached in SourceScratch.
        let big_path = dir.join("big.go");
        let big_padding = "a".repeat(MAX_SCRATCH_FILE_BYTES + 1024);
        let big_content = format!("package p\n// {big_padding}\nfunc Big() {{}}\n");
        fs::write(&big_path, &big_content).unwrap();
        ws.files.insert(
            big_path.clone(),
            std::sync::Arc::new(index_source(&big_content)),
        );

        // Open file must slice directly from open buffer without entering scratch.
        let open_path = dir.join("open.go");
        let disk_text = "package p\nfunc Disk() {}\n";
        let open_text = "package p\nfunc Open() {}\n";
        fs::write(&open_path, disk_text).unwrap();
        ws.apply(crate::workspace::WorkspaceEvent::SetBuffer {
            file: open_path.clone(),
            source: open_text.to_owned(),
            dirty: true,
        })
        .unwrap();

        let mut scratch = SourceScratch::default();

        // 1. Open buffer takes priority and is not cached in SourceScratch.
        assert_eq!(
            scratch.slice(&ws, &open_path, 10..21).as_deref(),
            Some("func Open()")
        );
        assert_eq!(scratch.entries.len(), 0);

        // 2. Closed file <= 64 KiB is cached; subsequent slices hit memory even after file removal.
        let (ref p0, ref c0) = paths[0];
        let fn_start = c0.find("func F0").unwrap();
        assert_eq!(
            scratch.slice(&ws, p0, fn_start..fn_start + 7).as_deref(),
            Some("func F0")
        );
        assert_eq!(scratch.entries.len(), 1);
        assert_eq!(scratch.bytes, c0.len());
        fs::remove_file(p0).unwrap();
        assert_eq!(scratch.slice(&ws, p0, 0..9).as_deref(), Some("package p"));
        assert_eq!(scratch.prefix(&ws, p0, 9).as_deref(), Some("package p"));

        // 3. Oversized file (> 64 KiB) still slices accurately via fallback without entering cache.
        let big_fn = big_content.find("func Big").unwrap();
        assert_eq!(
            scratch.slice(&ws, &big_path, big_fn..big_fn + 8).as_deref(),
            Some("func Big")
        );
        assert_eq!(scratch.entries.len(), 1);

        // 4. Fill to MAX_SCRATCH_FILES and verify LRU promotion preserves p0 while evicting p1.
        for (p, _) in &paths[1..MAX_SCRATCH_FILES] {
            assert_eq!(scratch.slice(&ws, p, 0..9).as_deref(), Some("package p"));
        }
        assert_eq!(scratch.entries.len(), MAX_SCRATCH_FILES);
        // Touch p0 so p1 becomes the LRU entry.
        assert_eq!(scratch.slice(&ws, p0, 0..9).as_deref(), Some("package p"));
        assert_eq!(
            scratch
                .slice(&ws, &paths[MAX_SCRATCH_FILES].0, 0..9)
                .as_deref(),
            Some("package p")
        );
        assert_eq!(scratch.entries.len(), MAX_SCRATCH_FILES);
        assert!(scratch.entries.iter().any(|e| e.file == p0.as_path()));
        assert!(
            !scratch
                .entries
                .iter()
                .any(|e| e.file == paths[1].0.as_path())
        );
        assert!(scratch.bytes <= MAX_SCRATCH_BYTES);

        // 5. Byte budget eviction: 5 files of 60 KiB each cannot all coexist under 256 KiB.
        let mut byte_scratch = SourceScratch::default();
        let mut big_ok_paths = Vec::new();
        let pad60 = "x".repeat(60 * 1024);
        for i in 0..5 {
            let path = dir.join(format!("s60_{i}.go"));
            let content = format!("package p\n// {pad60}\n");
            fs::write(&path, &content).unwrap();
            ws.files
                .insert(path.clone(), std::sync::Arc::new(index_source(&content)));
            big_ok_paths.push(path);
        }
        for path in &big_ok_paths {
            assert_eq!(
                byte_scratch.slice(&ws, path, 0..9).as_deref(),
                Some("package p")
            );
            assert!(byte_scratch.bytes <= MAX_SCRATCH_BYTES);
            assert!(byte_scratch.entries.len() <= 4);
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
