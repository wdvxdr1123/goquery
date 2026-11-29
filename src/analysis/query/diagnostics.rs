//! Compiler-grade file diagnostics computed from one admitted source snapshot.
//!
//! The gopls baseline is the go/types and go/parser diagnostic set with source
//! `compiler` or `syntax`. Every check here is conservative: a name is only
//! reported when its failure is provable from the request-local source and
//! workspace metadata, so valid files never produce false positives. Unsupported
//! constructs stay unreported; the remaining gaps are listed in the design doc.
use super::Context;
use crate::analysis::sema::MAX_DIAGNOSTICS;
pub(crate) use crate::analysis::sema::{Code, Diagnostic, Kind};
use crate::fxhash::FxHashSet;
use crate::syntax::{self, view};
use crate::workspace::Workspace;
use std::ops::Range;

/// One provably unused import, with the deletion gopls applies for
/// `source.organizeImports` when exactly one import must be removed.
pub(crate) struct UnusedImport {
    pub(crate) span: Range<usize>,
    pub(crate) message: String,
    pub(crate) removal: Option<Range<usize>>,
}

struct ImportSpec {
    /// Decoded import path.
    path: String,
    /// Explicit alias token, including `_` and `.`.
    alias: Option<Range<usize>>,
    /// Span of the quoted import path literal.
    span: Range<usize>,
    declaration_start: usize,
    /// Byte offset just after the group's opening parenthesis.
    group_start: Option<usize>,
    /// End of the previous spec's path literal in the same declaration.
    previous_end: Option<usize>,
}

impl ImportSpec {
    fn alias<'a>(&self, source: &'a str) -> Option<&'a str> {
        self.alias.as_ref().map(|span| &source[span.clone()])
    }

    fn diagnostic_span(&self) -> Range<usize> {
        self.alias.as_ref().unwrap_or(&self.span).clone()
    }
}

/// All diagnostics for the admitted file, or an empty list when the workspace
/// has no metadata for it.
pub(crate) fn diagnostics(context: &mut Context<'_>) -> Result<Vec<Diagnostic>, (i32, String)> {
    context.check_cancelled()?;
    if !context.workspace().files.contains_key(context.file()) {
        return Ok(Vec::new());
    }
    let (doc, sema) = context.split();
    let source = doc.source();
    let mut specs = Vec::new();
    let mut complete = true;
    let region_rows = match sema.file_diagnostics_streaming(
        doc.file(),
        source,
        |alias, path, declaration_start, group_start, previous_end| {
            record_import_spec(
                source,
                &mut specs,
                &mut complete,
                alias,
                path,
                declaration_start,
                group_start,
                previous_end,
            );
        },
    )? {
        Ok(rows) => rows,
        Err(error) => return Ok(vec![syntax_diagnostic(source, error)]),
    };
    let mut rows: Vec<Diagnostic> = if complete {
        unused_imports_of(doc.workspace(), source, &specs)
            .into_iter()
            .map(|import| Diagnostic {
                span: import.span,
                kind: Kind::Compiler(Code::UnusedImport),
                message: import.message,
                unnecessary: true,
                related: Vec::new(),
            })
            .collect()
    } else {
        Vec::new()
    };
    if rows.len() < MAX_DIAGNOSTICS {
        sema.file_declaration_diagnostics(doc.file(), source, &mut rows);
    }
    let remaining = MAX_DIAGNOSTICS.saturating_sub(rows.len());
    rows.extend(region_rows.into_iter().take(remaining));
    rows.truncate(MAX_DIAGNOSTICS);
    Ok(rows)
}

/// Provably unused imports of the admitted file, for organize-import actions.
pub(crate) fn unused_imports(context: &Context<'_>) -> Vec<UnusedImport> {
    if !context.workspace().files.contains_key(context.file()) {
        return Vec::new();
    }
    let source = context.source();
    let Ok(specs) = validate_imports(source) else {
        return Vec::new();
    };
    unused_imports_of(context.workspace(), source, &specs)
}

fn validate_imports(source: &str) -> Result<Vec<ImportSpec>, Diagnostic> {
    let mut specs = Vec::new();
    let mut complete = true;
    let errors = syntax::validate_file_with_imports(
        source,
        |spec, declaration_start, group_start, previous_end| {
            record_import_spec(
                source,
                &mut specs,
                &mut complete,
                spec.alias,
                spec.path,
                declaration_start,
                group_start,
                previous_end,
            );
        },
    );
    // gopls publishes the first position-sorted parser error in each file.
    if let Some(error) = errors.into_iter().min_by_key(|error| error.span.start) {
        return Err(syntax_diagnostic(source, error));
    }
    Ok(if complete { specs } else { Vec::new() })
}

#[allow(clippy::too_many_arguments)]
fn record_import_spec(
    source: &str,
    specs: &mut Vec<ImportSpec>,
    complete: &mut bool,
    alias: Option<Range<usize>>,
    path_span: Range<usize>,
    declaration_start: usize,
    group_start: Option<usize>,
    previous_end: Option<usize>,
) {
    const MAX_IMPORT_SPECS: usize = 4096;
    if !*complete || specs.len() == MAX_IMPORT_SPECS {
        *complete = false;
        return;
    }
    let Some(path) = syntax::decode_import_path(&source[path_span.clone()]) else {
        *complete = false;
        return;
    };
    specs.push(ImportSpec {
        path,
        alias,
        span: path_span,
        declaration_start,
        group_start,
        previous_end,
    });
}

fn syntax_diagnostic(source: &str, error: syntax::Diagnostic) -> Diagnostic {
    Diagnostic {
        span: error.span.start..error.span.start,
        kind: Kind::Syntax,
        message: error.display_message(source),
        unnecessary: false,
        related: Vec::new(),
    }
}

fn unused_imports_of(
    workspace: &Workspace,
    source: &str,
    specs: &[ImportSpec],
) -> Vec<UnusedImport> {
    if specs.is_empty() {
        return Vec::new();
    }
    // A `C` import turns the file into cgo input whose names are resolved by the
    // cgo tool, and a dot import contributes names we cannot enumerate. In both
    // cases a "not used" claim is not provable from this source alone.
    if specs
        .iter()
        .any(|spec| spec.path == "C" || spec.alias(source) == Some("."))
    {
        return Vec::new();
    }
    let named_specs: Vec<_> = specs
        .iter()
        .filter_map(|spec| {
            let name = match spec.alias(source) {
                Some("_") => return None,
                Some(alias) => alias,
                None => workspace.declared_package_name(&spec.path)?,
            };
            Some((name, spec))
        })
        .collect();
    let mut unreferenced: FxHashSet<_> = named_specs.iter().map(|(name, _)| *name).collect();
    if !unreferenced.is_empty() {
        for name in syntax::qualified_prefixes(source) {
            unreferenced.remove(name);
            if unreferenced.is_empty() {
                return Vec::new();
            }
        }
    }

    let mut candidates = Vec::new();
    for (name, spec) in named_specs {
        if !unreferenced.contains(name) {
            continue;
        }
        let path = syntax::quote_string(&spec.path);
        let message = if spec.path.rsplit('/').next() == Some(name) {
            format!("{path} imported and not used")
        } else {
            format!("{path} imported as {name} and not used")
        };
        candidates.push(UnusedImport {
            span: spec.diagnostic_span(),
            message,
            removal: None,
        });
    }
    if candidates.len() == 1 {
        let spec = specs
            .iter()
            .find(|spec| candidates[0].span == spec.diagnostic_span())
            .expect("candidate came from specs");
        candidates[0].removal = removal_span(source, spec);
    }
    // Several removals need gopls' minimized multi-edit; diagnostics stay, but
    // this module declines to guess the edit shape.
    candidates
}

/// Deletes the import spec the way gopls' formatted diff does when it is the
/// only removal: a later group member loses the newline before it, a first
/// group member loses the newline after the opening parenthesis, and a lone
/// import declaration loses its whole line plus one preceding blank line.
fn removal_span(source: &str, spec: &ImportSpec) -> Option<Range<usize>> {
    match (spec.group_start, spec.previous_end) {
        (Some(_), Some(previous_end)) if previous_end < spec.span.start => {
            Some(previous_end..spec.span.end)
        }
        (Some(group_start), None) => Some(group_start..spec.span.end),
        (Some(_), _) => None,
        (None, _) => {
            let start_of_line = line_start(source, spec.declaration_start);
            let end_of_line = next_line_start(source, spec.span.end)?;
            let start = if start_of_line == 0 {
                0
            } else {
                let previous_line = line_start(source, start_of_line - 1);
                if source
                    .get(previous_line..start_of_line - 1)
                    .is_some_and(|line| line.trim().is_empty())
                {
                    previous_line
                } else {
                    start_of_line
                }
            };
            Some(start..end_of_line)
        }
    }
}

pub(crate) fn variable_removal(context: &Context<'_>, span: &Range<usize>) -> Option<Range<usize>> {
    view::variable_removal(context.source(), span)
}

fn line_start(source: &str, offset: usize) -> usize {
    source
        .get(..offset)
        .and_then(|prefix| prefix.rfind('\n').map(|newline| newline + 1))
        .unwrap_or(0)
}

fn next_line_start(source: &str, offset: usize) -> Option<usize> {
    source
        .get(offset..)
        .and_then(|rest| rest.find('\n').map(|newline| offset + newline + 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{self, Workspace};
    use serde_json::json;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempMod {
        root: PathBuf,
    }

    impl TempMod {
        fn new(name: &str, files: &[(&str, &str)]) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "goquery_diag_singlepass_{name}_{}_{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&root).unwrap();
            for (rel, content) in files {
                let path = root.join(rel);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).unwrap();
                }
                std::fs::write(&path, content).unwrap();
            }
            Self { root }
        }

        fn workspace(&self) -> Workspace {
            let mut ws = Workspace::default();
            ws.initialize(&json!({
                "rootUri": workspace::uri(&self.root),
                "initializationOptions": {
                    "goroot": "",
                    "fileWatch": false,
                }
            }))
            .unwrap();
            ws
        }
    }

    impl Drop for TempMod {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn later_syntax_error_suppresses_all_earlier_compiler_diagnostics() {
        let dir = TempMod::new(
            "suppress",
            &[
                ("go.mod", "module example.com/m\n\ngo 1.24\n"),
                ("dep/dep.go", "package dep\n\nfunc Helper() {}\n"),
                (
                    "main.go",
                    "package main\n\nimport \"example.com/m/dep\"\n\nfunc f1() {\n\tunused1 := 1\n}\n\nfunc f2() {\n\tunused2 := 2\n}\n\nfunc broken() {\n\t_ = func() { x := }\n}\n",
                ),
            ],
        );
        let mut ws = dir.workspace();
        let main_path = ws
            .files
            .keys()
            .find(|p| p.ends_with("main.go"))
            .unwrap()
            .clone();
        let mut ctx = Context::new(&mut ws, &main_path).unwrap();
        let rows = diagnostics(&mut ctx).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows[0].kind, Kind::Syntax));
    }

    #[test]
    fn single_pass_reports_imports_decls_and_regions_in_order() {
        let dir = TempMod::new(
            "order",
            &[
                ("go.mod", "module example.com/m\n\ngo 1.24\n"),
                ("dep/dep.go", "package dep\n\nfunc Helper() {}\n"),
                (
                    "main.go",
                    "package main\n\nimport \"example.com/m/dep\"\n\nconst (\n\ta = 1\n)\n\nfunc f1() {\n\tunused1 := 1\n\t_ = func() {\n\t\tunusedClosure := 2\n\t}\n}\n\nfunc proto()\n\nfunc f2() {\n\tunused2 := 3\n}\n\nvar trailing = missingName\n",
                ),
            ],
        );
        let mut ws = dir.workspace();
        let main_path = ws
            .files
            .keys()
            .find(|p| p.ends_with("main.go"))
            .unwrap()
            .clone();
        let mut ctx = Context::new(&mut ws, &main_path).unwrap();
        let rows = diagnostics(&mut ctx).unwrap();
        let codes: Vec<_> = rows
            .iter()
            .map(|d| match d.kind {
                Kind::Compiler(code) => Some(code),
                Kind::Syntax => None,
            })
            .collect();
        assert_eq!(
            codes,
            vec![
                Some(Code::UnusedImport),
                Some(Code::UnusedVar),
                Some(Code::UnusedVar),
                Some(Code::UnusedVar),
                Some(Code::UndeclaredName),
            ]
        );
    }
}
