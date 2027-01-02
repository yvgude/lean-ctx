// SPDX-License-Identifier: Apache-2.0
//! `mode="both"`: the BM25 ranking and the dense ranking of one query, each
//! hit with its raw score, in one call, for clients that fuse the two
//! themselves.
//!
//! Each ranking is the one its own mode returns: BM25 over a fresh admitted
//! view (`mode="bm25"`), dense over the built vector index (`mode="dense"`),
//! each with the glossary expansion its mode applies. A failed dense stage
//! (index not built, model missing) is reported in its own section and keeps
//! the BM25 ranking; a refused BM25 scan fails the call, as `mode="bm25"` does.
//!
//! Output is one JSON object with keys in a fixed order and no timestamps or
//! counters (#498):
//! `{"mode":"both","query":…,"top_k":…,"bm25":{"indexed_chunks":…,"results":[hit…]},
//!   "dense":{"indexed_chunks":…,"embeddings_coverage":…,"results":[hit…]} | {"error":…}}`
//! (`dense` ends with `"note":…` when its index is incomplete)
//! with `hit = {"rank","score","file","symbol","kind","start_line","end_line","snippet"}`.

use std::cell::RefCell;
use std::path::Path;

use lean_ctx::core::bm25_index::ChunkKind;
use lean_ctx::core::hybrid_search::HybridResult;
use serde_json::{Map, Value, json};

#[allow(clippy::wildcard_imports)]
use super::*;

pub(super) fn both_rankings(
    tool: &str,
    query: &str,
    root: &Path,
    top_k: usize,
    filter: &SearchFilter,
) -> String {
    let bm25 = match bm25_ranking(tool, query, root, top_k, filter) {
        Ok(section) => section,
        Err(error) => return format!("ERR: {error}"),
    };
    let dense = dense_ranking(query, root, top_k, filter);
    let mut doc = Map::new();
    doc.insert("mode".into(), json!("both"));
    doc.insert("query".into(), json!(query));
    doc.insert("top_k".into(), json!(top_k));
    doc.insert("bm25".into(), bm25);
    doc.insert("dense".into(), dense);
    serde_json::to_string(&Value::Object(doc)).unwrap_or_else(|e| format!("ERR: {e}"))
}

fn bm25_ranking(
    tool: &str,
    query: &str,
    root: &Path,
    top_k: usize,
    filter: &SearchFilter,
) -> Result<Value, String> {
    let index = admitted::fresh_index(root, filter, tool)?;
    let results = if index.doc_count == 0 {
        Vec::new()
    } else {
        let expanded = lean_ctx::core::providers::vault_pages::glossary::expand_query_with_local(
            &index, root, query,
        );
        let searched = expanded.as_deref().unwrap_or(query);
        let mut results = index.search(searched, filtered_candidate_k(top_k, filter.is_active()));
        if filter.is_active() {
            results.retain(|x| filter.matches(&x.file_path));
        }
        results.truncate(top_k);
        results
    };
    let hits = results
        .iter()
        .enumerate()
        .map(|(i, r)| {
            hit(
                i,
                r.score,
                &r.file_path,
                &r.symbol_name,
                &r.kind,
                (r.start_line, r.end_line),
                &r.snippet,
            )
        })
        .collect();
    Ok(section(index.doc_count, None, hits))
}

fn dense_ranking(query: &str, root: &Path, top_k: usize, filter: &SearchFilter) -> Value {
    let index = {
        let _index_phase = lean_ctx::core::phase_timing::enter("semantic: BM25 index load");
        match load_or_refresh_bm25(root) {
            Bm25LoadResult::Ready(idx) => idx,
            Bm25LoadResult::Building => return error(BM25_BUILDING),
            Bm25LoadResult::Failed(reason) => {
                return error(bm25_failed(&reason).trim_start_matches("ERR: "));
            }
        }
    };
    let incomplete = index.incomplete_note();
    if index.doc_count == 0 {
        return noted(section(0, None, Vec::new()), incomplete);
    }
    let expanded = lean_ctx::core::providers::vault_pages::glossary::expand_query_with_local(
        &index, root, query,
    );
    let searched = expanded.as_deref().unwrap_or(query);
    let ranked: RefCell<Option<(Vec<HybridResult>, f64, usize)>> = RefCell::new(None);
    let answer = run_dense_mode(
        root,
        index,
        |idx| match dense_hits(searched, root, idx, top_k, false, filter) {
            Ok((results, coverage)) => {
                *ranked.borrow_mut() = Some((results, coverage, idx.doc_count));
                DenseRun::Aligned(String::new())
            }
            Err(answer) => answer,
        },
        || load_or_refresh_bm25(root),
    );
    let Some((results, coverage, indexed)) = ranked.into_inner() else {
        return error(answer.strip_prefix("ERR: ").unwrap_or(&answer));
    };
    let hits = results
        .iter()
        .enumerate()
        .map(|(i, r)| {
            hit(
                i,
                r.dense_score.map_or(r.rrf_score, f64::from),
                &r.file_path,
                &r.symbol_name,
                &r.kind,
                (r.start_line, r.end_line),
                &r.snippet,
            )
        })
        .collect();
    noted(section(indexed, Some(coverage), hits), incomplete)
}

/// The section with a `note` when its index is incomplete.
fn noted(mut section: Value, note: Option<&str>) -> Value {
    if let (Some(note), Some(fields)) = (note, section.as_object_mut()) {
        fields.insert("note".into(), json!(note));
    }
    section
}

fn section(indexed: usize, coverage: Option<f64>, hits: Vec<Value>) -> Value {
    let mut section = Map::new();
    section.insert("indexed_chunks".into(), json!(indexed));
    if let Some(coverage) = coverage {
        section.insert("embeddings_coverage".into(), json!(coverage));
    }
    section.insert("results".into(), Value::Array(hits));
    Value::Object(section)
}

fn error(message: &str) -> Value {
    json!({ "error": message })
}

/// One ranked hit. Local paths use the display form of the text modes;
/// symbol and snippet are masked as the text modes mask them.
fn hit(
    position: usize,
    score: f64,
    file_path: &str,
    symbol: &str,
    kind: &ChunkKind,
    (start_line, end_line): (usize, usize),
    snippet: &str,
) -> Value {
    let file = if file_path.contains("://") {
        file_path.to_owned()
    } else {
        lean_ctx::core::protocol::display_path(file_path)
    };
    let redact = lean_ctx::core::redaction::redact_text_if_enabled;
    let mut hit = Map::new();
    hit.insert("rank".into(), json!(position + 1));
    hit.insert("score".into(), json!(score));
    hit.insert("file".into(), json!(file));
    hit.insert("symbol".into(), json!(redact(symbol)));
    hit.insert("kind".into(), json!(format!("{kind:?}")));
    hit.insert("start_line".into(), json!(start_line));
    hit.insert("end_line".into(), json!(end_line));
    hit.insert("snippet".into(), json!(redact(snippet)));
    Value::Object(hit)
}
