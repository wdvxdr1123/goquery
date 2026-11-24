//! Incoming edges follow symbol references, including callback values and closures.
use super::{CallGroup, Groups, finish, record_call};
use crate::analysis::query::{Context, SourceRange};
use crate::index::IndexedSymbol as Symbol;
use std::path::Path;

impl<'a, View> Context<'a, View> {
    pub(crate) fn incoming_calls(
        &mut self,
        file: &'a Path,
        target: &'a Symbol,
    ) -> Result<Vec<CallGroup<'a>>, (i32, String)> {
        let mut groups = Groups::new();
        let mut count = 0;
        self.search_symbol_occurrences(
            file,
            file,
            target,
            false,
            Some("incomingCalls"),
            |candidate, stub, _source, map, span| {
                let Some(caller) = stub
                    .symbols
                    .iter()
                    .find(|symbol| symbol.body().is_some_and(|body| body.contains(&span.start)))
                    .or_else(|| {
                        stub.symbols.iter().find(|symbol| {
                            symbol.is_value()
                                && map
                                    .offset(symbol.range.start)
                                    .zip(map.offset(symbol.range.end))
                                    .is_some_and(|(start, end)| (start..end).contains(&span.start))
                        })
                    })
                else {
                    return Ok(());
                };
                record_call(
                    &mut groups,
                    candidate,
                    caller,
                    SourceRange::new(map, span),
                    &mut count,
                )
            },
        )?;
        Ok(finish(groups))
    }
}
