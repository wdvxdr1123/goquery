//! File diagnostics consume one streaming region at a time.
use super::Semantics;
use crate::analysis::engine::check::diagnostics::{self, Diagnostic, MAX_DIAGNOSTICS};
use crate::analysis::engine::check::region::RecordMask;
use std::path::Path;

impl Semantics<'_> {
    pub(crate) fn file_diagnostics(
        &mut self,
        file: &Path,
        source: &str,
        rows: &mut Vec<Diagnostic>,
    ) -> Result<(), (i32, String)> {
        self.check_cancelled()?;
        let Some(file) = self.intern_file(file) else {
            return Ok(());
        };
        let Some(stub) = self.workspace.files.get(file) else {
            return Ok(());
        };
        diagnostics::file_diagnostics(file, stub, source, rows);
        if rows.len() >= MAX_DIAGNOSTICS {
            return Ok(());
        }
        let mut include = |_| true;
        self.stream_matching_file_regions_with_mask(
            file,
            source,
            RecordMask::DIAGNOSTICS,
            &mut include,
            |region, _, _, _, _| {
                let remaining = MAX_DIAGNOSTICS.saturating_sub(rows.len());
                rows.extend(region.diagnostics.iter().take(remaining).cloned());
            },
        )
    }
}
