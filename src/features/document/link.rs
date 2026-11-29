//! Document links for import paths, comment and string URLs.
use crate::analysis::query::Context;
use serde_json::{Value, json};

pub(crate) fn execute(context: &Context<'_>) -> Result<Value, (i32, String)> {
    let links = context.document_links()?;
    if links.is_empty() {
        return Ok(Value::Null);
    }
    let map = context.source_map();
    Ok(Value::Array(
        links
            .into_iter()
            .map(|link| {
                json!({
                    "range": map.range(link.span.start, link.span.end),
                    "target": link.target,
                })
            })
            .collect(),
    ))
}
