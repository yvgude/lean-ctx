// SPDX-License-Identifier: Apache-2.0
//! The ephemeral, admitted retrieval view: every source is admitted on the
//! request's thread, then chunked in parallel per batch and folded in path
//! order under the view's budgets. Split out of `bm25_index/mod.rs`.

use std::path::Path;

use super::chunking::{extract_admitted_chunks, looks_minified};
use super::walk::admitted_scoped_source_paths;
use super::{BM25Index, CodeChunk, CorpusRules, is_safe_bm25_root};

/// Sources admitted, then chunked in parallel, per batch of a fresh view.
const ADMITTED_BATCH: usize = 256;
/// Chunks one file may add to a fresh view.
pub(super) const FILE_CHUNK_COUNT: usize = 4096;

type ChunkedFile = (Vec<CodeChunk>, usize, usize);

/// The chunks of one admitted file in line order, charged against the given
/// budgets, as a fresh view adds them.
fn extract_sorted_chunks(
    path: &str,
    content: &str,
    chunk_bytes: &mut usize,
    chunk_count: &mut usize,
) -> Result<Vec<CodeChunk>, String> {
    let mut chunks = extract_admitted_chunks(path, content, chunk_bytes, chunk_count)?;
    chunks.sort_by(|a, b| {
        (a.start_line, a.end_line, &a.symbol_name).cmp(&(b.start_line, b.end_line, &b.symbol_name))
    });
    Ok(chunks)
}

/// Each admitted file's own byte allowance and its chunks under that
/// allowance and the per-file chunk count, computed in parallel: chunking is
/// a pure function of path and text. `None` for a file the memory guard
/// stopped before it was chunked; the fold then chunks it itself.
fn parallel_admitted_chunks(
    admitted: &[(&str, String)],
) -> Vec<(usize, Option<Result<ChunkedFile, String>>)> {
    use rayon::prelude::*;
    // The workers chunk on the call's behalf (pz21 §1.5 4a), as in build.rs.
    let carried = crate::core::context_admission::capture::carry();
    admitted
        .par_iter()
        .map(|(path, content)| {
            carried.enter(|| {
                let full_allowance =
                    (64 * 1024 * 1024usize).min(content.len().saturating_mul(5).max(64 * 1024));
                if crate::core::memory_guard::abort_requested() {
                    return (full_allowance, None);
                }
                let mut bytes = full_allowance;
                let mut count = FILE_CHUNK_COUNT;
                let result = extract_sorted_chunks(path, content, &mut bytes, &mut count)
                    .map(|chunks| (chunks, full_allowance - bytes, FILE_CHUNK_COUNT - count));
                (full_allowance, Some(result))
            })
        })
        .collect()
}

impl BM25Index {
    /// Ephemeral retrieval view: admit each complete original source before
    /// tokenization. Never consult metadata-only caches or persist this view.
    ///
    /// `subdir` / `in_scope` narrow the walk itself (see
    /// `walk::list_scoped_code_files`), so the file budget counts only sources the
    /// caller asked about.
    pub fn build_from_admitted_sources(
        root: &Path,
        subdir: Option<&str>,
        in_scope: &dyn Fn(&str) -> bool,
        admit: impl FnMut(&str) -> Result<Option<String>, String>,
    ) -> Result<Self, String> {
        let rules = CorpusRules::load();
        Self::build_scoped_from_admitted_sources(root, &rules, subdir, in_scope, admit)
    }

    fn build_scoped_from_admitted_sources(
        root: &Path,
        rules: &CorpusRules,
        subdir: Option<&str>,
        in_scope: &dyn Fn(&str) -> bool,
        mut admit: impl FnMut(&str) -> Result<Option<String>, String>,
    ) -> Result<Self, String> {
        if !is_safe_bm25_root(root) {
            return Err("source root is not safe to scan".into());
        }
        let mut index = Self::new();
        let mut chunk_bytes = 64 * 1024 * 1024;
        let mut chunk_count = 100_000;
        // Memory a finished search dropped is not pressure: return it first.
        if crate::core::memory_guard::is_under_pressure() {
            crate::core::memory_guard::reclaim_now();
        }
        let paths = admitted_scoped_source_paths(root, rules, subdir, in_scope)?;
        // Admission runs here, on the request's thread and in its scopes, one
        // source after the other. Only the chunking of what was admitted — a
        // pure function of path and text — runs in parallel, per batch; the
        // fold below applies the budgets in path order exactly as a
        // sequential build would, so the view is the same either way.
        for batch in paths.chunks(ADMITTED_BATCH) {
            let mut admitted = Vec::with_capacity(batch.len());
            for path in batch {
                // The working set of one search is freed when it ends: it is
                // refused at the hard level, not at the soft target the
                // guardian keeps idle memory under (the build reclaimed above).
                if crate::core::memory_guard::abort_requested() {
                    return Err("source search withheld under memory pressure".into());
                }
                let Some(content) = admit(path)? else {
                    continue;
                };
                if looks_minified(&content) {
                    continue;
                }
                admitted.push((path.as_str(), content));
            }
            let chunked = parallel_admitted_chunks(&admitted);
            for ((path, content), (full_allowance, unbounded)) in admitted.iter().zip(chunked) {
                let allowance = chunk_bytes.min(full_allowance);
                if !crate::core::index_admission::admit(
                    crate::core::index_admission::BuildKind::Bm25,
                    allowance as u64,
                )
                .parallel_ok
                {
                    return Err("source search exceeds available memory headroom".into());
                }
                let count_allowance = chunk_count.min(FILE_CHUNK_COUNT);
                // The parallel result holds only where this file's budgets
                // were not capped by what earlier files used; otherwise it is
                // recomputed here under the capped budgets.
                let (chunks, used_bytes, used_count) = match unbounded {
                    Some(Ok(result))
                        if allowance == full_allowance && count_allowance == FILE_CHUNK_COUNT =>
                    {
                        result
                    }
                    Some(Err(error))
                        if allowance == full_allowance && count_allowance == FILE_CHUNK_COUNT =>
                    {
                        return Err(error);
                    }
                    _ => {
                        let mut file_chunk_bytes = allowance;
                        let mut file_chunk_count = count_allowance;
                        let chunks = extract_sorted_chunks(
                            path,
                            content,
                            &mut file_chunk_bytes,
                            &mut file_chunk_count,
                        )?;
                        (
                            chunks,
                            allowance - file_chunk_bytes,
                            count_allowance - file_chunk_count,
                        )
                    }
                };
                chunk_bytes -= used_bytes;
                chunk_count -= used_count;
                for chunk in chunks {
                    if crate::core::memory_guard::abort_requested() {
                        return Err("source search withheld under memory pressure".into());
                    }
                    // This ephemeral view already charges the full admitted chunk
                    // against its byte budget; retain it for query-centred previews.
                    index.add_chunk_with_content_limit(chunk, None);
                }
            }
        }
        index.finalize();
        Ok(index)
    }
}
