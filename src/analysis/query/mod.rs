//! A request-local immutable metadata/source view, with a lazy native type arena.
mod builtin;
mod calls;
pub(crate) mod completion;
pub(crate) mod diagnostics;
mod documentation;
pub(crate) mod folding;
pub(crate) mod hierarchy;
pub(crate) mod highlight;
pub(crate) mod hover;
pub(crate) mod implementation;
pub(crate) mod links;
mod locations;
mod navigation;
mod references;
pub(crate) mod rename;
pub(crate) mod semantic_tokens;
mod semantics;
mod signatures;
pub(crate) mod symbols;
pub(crate) use locations::{Location, SourceLocation, SourceRange};
pub(crate) use navigation::ReferenceTarget;
pub(crate) use signatures::SignatureTrigger;
pub(crate) use signatures::label::CallableSignature;
mod source;
use crate::analysis::sema::SemanticSession;
use crate::workspace::Workspace;
use source::SourceView;
use std::borrow::Cow;
use std::cell::OnceCell;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use tower_lsp::lsp_types::{Position, Range as LspRange};

/// Request-local borrowed view over the active document's lazily computed line table.
#[derive(Clone, Copy)]
#[allow(dead_code)]
pub(crate) struct DocumentMap<'a> {
    source: &'a str,
    lines: &'a [usize],
}

#[allow(dead_code)]
impl<'a> DocumentMap<'a> {
    pub(crate) fn position(&self, offset: usize) -> Position {
        let line = self.lines.partition_point(|start| *start <= offset) - 1;
        let character = self.source[self.lines[line]..offset].encode_utf16().count();
        Position {
            line: line as u32,
            character: character as u32,
        }
    }

    pub(crate) fn range(&self, start: usize, end: usize) -> LspRange {
        LspRange {
            start: self.position(start),
            end: self.position(end),
        }
    }

    pub(crate) fn source_range(&self, span: Range<usize>) -> SourceRange {
        let start = self.position(span.start);
        let end = self.position(span.end);
        SourceRange::coordinates((start.line, start.character), (end.line, end.character))
    }

    pub(crate) fn offset(&self, position: Position) -> Option<usize> {
        let start = *self.lines.get(position.line as usize)?;
        utf16_offset(self.source, start, u64::from(position.character))
    }

    pub(crate) fn lines(&self) -> &'a [usize] {
        self.lines
    }
}

fn compute_line_starts(source: &str) -> Vec<usize> {
    let mut lines = vec![0];
    lines.extend(source.match_indices('\n').map(|(offset, _)| offset + 1));
    lines
}

fn utf16_offset(source: &str, start: usize, column: u64) -> Option<usize> {
    let mut utf16 = 0;
    for (byte, ch) in source.get(start..)?.char_indices() {
        if utf16 == column {
            return Some(start + byte);
        }
        if ch == '\n' {
            return None;
        }
        utf16 += ch.len_utf16() as u64;
        if utf16 > column {
            return None;
        }
    }
    (utf16 == column).then_some(source.len())
}

pub(crate) struct Document<'a> {
    file: &'a Path,
    source: SourceView<'a>,
    lines: OnceCell<Vec<usize>>,
}

/// Read-only copyable snapshot of workspace + admitted document source, split cleanly from [`SemanticSession`].
#[derive(Clone, Copy)]
pub(in crate::analysis::query) struct DocumentView<'b, 'a> {
    pub(in crate::analysis::query) workspace: &'a Workspace,
    pub(in crate::analysis::query) file: &'a Path,
    pub(in crate::analysis::query) source: &'b str,
    lines: &'b OnceCell<Vec<usize>>,
    build_view: Option<crate::workspace::BuildView<'a>>,
    cancellation: Option<&'a AtomicBool>,
}

impl<'b, 'a> DocumentView<'b, 'a> {
    pub(in crate::analysis::query) fn workspace(&self) -> &'a Workspace {
        self.workspace
    }

    pub(in crate::analysis::query) fn file(&self) -> &'a Path {
        self.file
    }

    pub(in crate::analysis::query) fn source(&self) -> &'b str {
        self.source
    }

    #[allow(dead_code)]
    pub(in crate::analysis::query) fn source_map(&self) -> DocumentMap<'b> {
        let lines = self.lines.get_or_init(|| compute_line_starts(self.source));
        DocumentMap {
            source: self.source,
            lines,
        }
    }

    pub(in crate::analysis::query) fn check_cancelled(&self) -> Result<(), (i32, String)> {
        crate::error::check_cancelled(self.cancellation)
    }

    pub(in crate::analysis::query) fn cancellation(&self) -> Option<&'a AtomicBool> {
        self.cancellation
    }

    pub(in crate::analysis::query) fn resolver(&self) -> crate::analysis::resolve::View<'a> {
        crate::analysis::resolve::View::new(
            self.workspace,
            self.build_view
                .unwrap_or_else(|| self.workspace.build_view(None)),
        )
    }
}

pub(crate) struct Context<'a, View = Document<'a>> {
    workspace: &'a Workspace,
    view: View,
    build_view: Option<crate::workspace::BuildView<'a>>,
    sema: Option<SemanticSession<'a>>,
    cancellation: Option<&'a AtomicBool>,
}

impl<'a, View> Context<'a, View> {
    pub(crate) fn with_cancellation(mut self, cancellation: Option<&'a AtomicBool>) -> Self {
        self.cancellation = cancellation;
        if let Some(sema) = self.sema.take() {
            self.sema = Some(sema.with_cancellation(cancellation));
        }
        self
    }

    pub(in crate::analysis::query) fn check_cancelled(&self) -> Result<(), (i32, String)> {
        crate::error::check_cancelled(self.cancellation)
    }

    fn ensure_sema(&mut self) -> &mut SemanticSession<'a> {
        let workspace = self.workspace;
        let build_view = self.build_view;
        let cancellation = self.cancellation;
        self.sema.get_or_insert_with(|| {
            SemanticSession::new(
                workspace,
                build_view.unwrap_or_else(|| workspace.build_view(None)),
            )
            .with_cancellation(cancellation)
        })
    }

    pub(in crate::analysis::query) fn with_sema<R>(
        &mut self,
        f: impl FnOnce(&mut SemanticSession<'a>) -> R,
    ) -> R {
        let sema = self.ensure_sema();
        f(sema)
    }

    pub(in crate::analysis::query) fn select_query_file(
        &mut self,
        file: &Path,
    ) -> Result<(), (i32, String)> {
        if self.build_view.is_some() {
            return Ok(());
        }
        if self.sema.is_some() {
            return Err((
                crate::error::REQUEST_FAILED,
                "semantic context has no selected build view".into(),
            ));
        }
        self.build_view = Some(self.workspace.build_view(Some(file)));
        Ok(())
    }

    pub(in crate::analysis::query) fn resolver(&self) -> crate::analysis::resolve::View<'a> {
        crate::analysis::resolve::View::new(
            self.workspace,
            self.build_view
                .unwrap_or_else(|| self.workspace.build_view(None)),
        )
    }

    pub(crate) fn hierarchy_view_origin(&self, file: &Path) -> Option<&'a Path> {
        self.build_view
            .and_then(|view| view.origin_for(self.workspace, file))
    }

    pub(in crate::analysis) fn workspace(&self) -> &'a Workspace {
        self.workspace
    }

    pub(crate) fn sdk_root_path(&self) -> Option<&'a Path> {
        self.workspace.sdk_root_path()
    }

    pub(crate) fn document_version_of(&self, file: &Path) -> Option<i32> {
        self.workspace.document_version(file)
    }

    pub(crate) fn import_path(&self, file: &Path) -> Option<String> {
        self.workspace.import_path(file)
    }

    pub(crate) fn file_symbols(&self, file: &Path) -> Option<&'a [crate::index::IndexedSymbol]> {
        self.workspace.files.get(file).map(|file| &*file.symbols)
    }

    pub(crate) fn trace_candidates(&self, query: &str, count: usize) {
        crate::analysis::resolve::trace_candidates(self.workspace, query, count);
    }
}
impl<'a> Context<'a, ()> {
    pub(crate) fn metadata(workspace: &'a Workspace) -> Self {
        Self {
            workspace,
            view: (),
            build_view: None,
            sema: None,
            cancellation: None,
        }
    }
}
impl<'a> Context<'a> {
    pub(crate) fn new(workspace: &'a mut Workspace, file: &Path) -> Result<Self, (i32, String)> {
        let closed = workspace.prepare_document(file)?;
        let workspace: &'a Workspace = workspace;
        // An open buffer can be admitted for source-only answering without ever
        // entering the package index (for example a cgo file in a cgo-disabled
        // build context). Semantic fields stay unavailable for it.
        let Some(file) = workspace
            .files
            .get_key_value(file)
            .map(|(path, _)| path.as_path())
        else {
            return Err((
                crate::error::INVALID_PARAMS,
                "no package metadata for file".into(),
            ));
        };
        Ok(Self {
            workspace,
            view: Document {
                file,
                source: SourceView::admitted(workspace, file, closed),
                lines: OnceCell::new(),
            },
            build_view: Some(workspace.build_view(Some(file))),
            sema: None,
            cancellation: None,
        })
    }

    /// Source-only view for syntactic features on open documents that the build
    /// or discovery scope excludes. Semantic fields stay unavailable: callers
    /// must not touch package metadata through this view.
    pub(crate) fn source_only(
        workspace: &'a Workspace,
        file: &'a Path,
    ) -> Result<Self, (i32, String)> {
        let view = match workspace.open_source(file) {
            Some(source) => Document {
                file,
                source: SourceView::borrowed(source),
                lines: OnceCell::new(),
            },
            None => {
                let source = workspace.source(file).ok_or((
                    crate::error::INVALID_PARAMS,
                    "file unavailable for source-only queries".into(),
                ))?;
                Document {
                    file,
                    source: SourceView::admitted(workspace, file, Some(source)),
                    lines: OnceCell::new(),
                }
            }
        };
        Ok(Self {
            workspace,
            view,
            build_view: Some(workspace.build_view(Some(file))),
            sema: None,
            cancellation: None,
        })
    }

    pub(in crate::analysis::query) fn split(
        &mut self,
    ) -> (DocumentView<'_, 'a>, &mut SemanticSession<'a>) {
        let workspace = self.workspace;
        let build_view = self.build_view;
        let cancellation = self.cancellation;
        let sema = self.sema.get_or_insert_with(|| {
            SemanticSession::new(
                workspace,
                build_view.unwrap_or_else(|| workspace.build_view(None)),
            )
            .with_cancellation(cancellation)
        });
        let doc = DocumentView {
            workspace,
            file: self.view.file,
            source: self.view.source.text(),
            lines: &self.view.lines,
            build_view,
            cancellation,
        };
        (doc, sema)
    }

    pub(crate) fn file(&self) -> &'a Path {
        self.view.file
    }
    pub(crate) fn source(&self) -> &str {
        self.view.source.text()
    }
    #[allow(dead_code)]
    pub(crate) fn source_map(&self) -> DocumentMap<'_> {
        let source = self.view.source.text();
        let lines = self.view.lines.get_or_init(|| compute_line_starts(source));
        DocumentMap { source, lines }
    }
    pub(crate) fn is_detached(&self) -> bool {
        self.workspace.is_detached(self.view.file)
    }

    pub(crate) fn document_version(&self) -> Option<i32> {
        self.workspace.document_version(self.view.file)
    }

    pub(crate) fn into_source_and_metadata(self) -> (Cow<'a, str>, Context<'a, ()>) {
        (
            self.view.source.into_text(),
            Context {
                workspace: self.workspace,
                view: (),
                build_view: self.build_view,
                sema: self.sema,
                cancellation: self.cancellation,
            },
        )
    }
}

pub(crate) fn cursor_function(
    workspace: &Workspace,
    file: &Path,
    source: &str,
    offset: usize,
) -> Option<(usize, Range<usize>)> {
    workspace
        .files
        .get(file)?
        .symbols
        .iter()
        .find_map(|symbol| {
            let body = symbol.body()?;
            (body.contains(&offset) || offset == source.len() && body.end == offset)
                .then(|| symbol.declaration().map(|span| (span.start, body.clone())))
                .flatten()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::SourceMap;
    use crate::workspace;
    use serde_json::json;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn lazy_source_map_matches_text_source_map_and_reuses_cache() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "goquery_lazy_sourcemap_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let content = "package main\r\n// 😀 café 日本語\nfunc main() {}\n";
        std::fs::write(root.join("go.mod"), "module example.com/m\n\ngo 1.24\n").unwrap();
        let main_file = root.join("main.go");
        std::fs::write(&main_file, content).unwrap();

        let mut ws = Workspace::default();
        ws.initialize(&json!({
            "rootUri": workspace::uri(&root),
            "initializationOptions": {
                "goroot": "",
                "fileWatch": false,
            }
        }))
        .unwrap();
        let canonical: PathBuf = ws
            .files
            .keys()
            .find(|p| p.ends_with("main.go"))
            .unwrap()
            .clone();

        let mut ctx = Context::new(&mut ws, &canonical).unwrap();
        let expected = SourceMap::new(content);
        let first_lines_ptr = ctx.source_map().lines().as_ptr();
        let second_lines_ptr = ctx.source_map().lines().as_ptr();
        assert_eq!(first_lines_ptr, second_lines_ptr);

        for (offset, _) in ctx.source().char_indices() {
            let pos = ctx.source_map().position(offset);
            assert_eq!(pos, expected.position(offset));
            assert_eq!(ctx.source_map().offset(pos), expected.offset(pos));
        }
        let eof = ctx.source().len();
        assert_eq!(ctx.source_map().position(eof), expected.position(eof));
        assert_eq!(ctx.source_map().range(0, eof), expected.range(0, eof));

        let (doc, _sema) = ctx.split();
        let doc_copy = doc;
        assert_eq!(doc_copy.source_map().lines().as_ptr(), first_lines_ptr);
        assert!(doc_copy.source_map().source_range(0..eof) == SourceRange::new(&expected, 0..eof));

        let _ = std::fs::remove_dir_all(&root);
    }
}
