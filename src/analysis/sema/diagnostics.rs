//! File diagnostics validate syntax and check one streaming region at a time.
use super::Semantics;
use super::region_cache::{RegionItem, collect_file_region_items};
use crate::analysis::engine::budget::MAX_BODY_BYTES;
use crate::analysis::engine::check::diagnostics::{self, Diagnostic, MAX_DIAGNOSTICS};
use crate::analysis::engine::check::region::RecordMask;
use crate::syntax::{self, BlockTree};
use std::ops::Range;
use std::path::Path;

impl Semantics<'_> {
    pub(crate) fn file_declaration_diagnostics(
        &self,
        file: &Path,
        source: &str,
        rows: &mut Vec<Diagnostic>,
    ) {
        let Some(file) = self.intern_file(file) else {
            return;
        };
        let Some(stub) = self.workspace.files.get(file) else {
            return;
        };
        diagnostics::file_diagnostics(file, stub, source, rows);
    }

    /// Validate `source` and collect region compiler diagnostics in a single
    /// streaming pass, parsing each valid function body at most once and keeping
    /// at most one `BlockTree` live at any time.
    ///
    /// Returns `Ok(Err(syntax_error))` when the file is malformed, suppressing
    /// all compiler diagnostics collected from earlier regions.
    pub(crate) fn file_diagnostics_streaming(
        &mut self,
        file: &Path,
        source: &str,
        visit_import: impl FnMut(
            Option<Range<usize>>,
            Range<usize>,
            usize,
            Option<usize>,
            Option<usize>,
        ),
    ) -> Result<Result<Vec<Diagnostic>, syntax::Diagnostic>, (i32, String)> {
        self.check_cancelled()?;
        self.cached = None;
        let Some(file) = self.intern_file(file) else {
            return Ok(Ok(Vec::new()));
        };
        let Some(stub) = self.workspace.files.get(file) else {
            return Ok(Ok(Vec::new()));
        };

        let mut include = |_| true;
        let items = collect_file_region_items(stub, &mut include);
        let mut cursor = 0usize;
        let mut rows = Vec::new();

        let validation = BlockTree::validate_file_streaming(
            source,
            MAX_BODY_BYTES,
            visit_import,
            |limit, body| {
                self.check_cancelled()?;
                if let Some((body_span, tree)) = body {
                    if let Some((_, RegionItem::Function(sym))) = items.get(cursor).copied()
                        && sym.body().is_some_and(|span| span == body_span)
                    {
                        cursor += 1;
                        if rows.len() < MAX_DIAGNOSTICS
                            && let Some(region) = self.check_function_region_with_body(
                                file,
                                source,
                                sym,
                                body_span.start,
                                &tree,
                                RecordMask::DIAGNOSTICS,
                            )
                        {
                            let remaining = MAX_DIAGNOSTICS.saturating_sub(rows.len());
                            rows.extend(region.diagnostics.iter().take(remaining).cloned());
                        }
                    }
                    drop(tree);
                } else {
                    while cursor < items.len() && (items[cursor].0[1] as usize) <= limit {
                        let (_, item) = items[cursor];
                        cursor += 1;
                        self.check_cancelled()?;
                        if rows.len() < MAX_DIAGNOSTICS {
                            self.append_region_item_diagnostics(
                                file, source, stub, item, &mut rows,
                            );
                        }
                    }
                }
                Ok(())
            },
        );

        match validation {
            Err(cancelled) => {
                self.parsed_body = None;
                self.prepare_for_new_region();
                return Err(cancelled);
            }
            Ok(Err(syntax_error)) => {
                self.parsed_body = None;
                self.prepare_for_new_region();
                return Ok(Err(syntax_error));
            }
            Ok(Ok(())) => {}
        }

        while cursor < items.len() {
            let (_, item) = items[cursor];
            cursor += 1;
            if let Err(err) = self.check_cancelled() {
                self.parsed_body = None;
                self.prepare_for_new_region();
                return Err(err);
            }
            if rows.len() < MAX_DIAGNOSTICS {
                self.append_region_item_diagnostics(file, source, stub, item, &mut rows);
            }
        }
        self.prepare_for_new_region();
        self.check_cancelled()?;
        Ok(Ok(rows))
    }
}
