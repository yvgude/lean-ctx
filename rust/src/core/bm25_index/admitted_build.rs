// SPDX-License-Identifier: Apache-2.0
//! The ephemeral, admitted retrieval view: every source is admitted on the
//! request's thread, then chunked in parallel per batch and folded in path
//! order under the view's budgets. Split out of `bm25_index/mod.rs`.

use std::path::Path;
use std::sync::Arc;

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

/// One file's own chunk byte allowance in a fresh view: five times its
/// text, at least 64 KiB and at most 64 MiB.
fn file_allowance(content: &str) -> usize {
    (64 * 1024 * 1024usize).min(content.len().saturating_mul(5).max(64 * 1024))
}

/// How one batch of admitted sources is chunked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchPlan {
    /// The batch's estimated peak fits the headroom: chunk it in parallel.
    Parallel,
    /// It does not, but the process is below the hard level: chunk one file
    /// after the other, so the view adds no parallel working set.
    Sequential,
    /// The process is at the hard level after freed pages were returned.
    Withhold,
}

/// Plan a batch whose admitted text is `batch_bytes`. The admission estimate
/// charges that text once (`admit` applies the BM25 expansion factor). A
/// refusal is a reason to return freed pages and measure again, then to
/// degrade to sequential chunking — not to fail the search: only the hard
/// level, measured after that reclaim, withholds it.
fn plan_batch(
    batch_bytes: u64,
    admit: impl Fn(u64) -> bool,
    reclaim: impl FnOnce(),
    abort_requested: impl Fn() -> bool,
) -> BatchPlan {
    if admit(batch_bytes) {
        return BatchPlan::Parallel;
    }
    reclaim();
    if abort_requested() {
        BatchPlan::Withhold
    } else if admit(batch_bytes) {
        BatchPlan::Parallel
    } else {
        BatchPlan::Sequential
    }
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
                let full_allowance = file_allowance(content);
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
    ) -> Result<Arc<Self>, String> {
        let rules = CorpusRules::load();
        Self::build_scoped_from_admitted_sources(root, &rules, subdir, in_scope, admit)
    }

    fn build_scoped_from_admitted_sources(
        root: &Path,
        rules: &CorpusRules,
        subdir: Option<&str>,
        in_scope: &dyn Fn(&str) -> bool,
        mut admit: impl FnMut(&str) -> Result<Option<String>, String>,
    ) -> Result<Arc<Self>, String> {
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
        // source after the other, on every call. Only the chunking of what was
        // admitted — a pure function of path and text — runs in parallel, per
        // batch; the fold applies the budgets in path order exactly as a
        // sequential build would, so the view is the same either way.
        //
        // The view is a pure function of the ordered admitted (path, text)
        // pairs, so a view built from exactly those pairs before is reused
        // (`view_cache`): its key is their digest, taken after this call's
        // admission. A corpus too large to hold is folded batch by batch.
        let mut key = Some(super::view_cache::ViewKey::new(root));
        let mut pending: Vec<(&str, String)> = Vec::new();
        for path in &paths {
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
            if let Some(view_key) = key.as_mut()
                && !view_key.add(path, &content)
            {
                key = None;
            }
            pending.push((path.as_str(), content));
            if key.is_none() && pending.len() >= ADMITTED_BATCH {
                for batch in pending.chunks(ADMITTED_BATCH) {
                    index.fold_admitted_batch(batch, &mut chunk_bytes, &mut chunk_count)?;
                }
                pending.clear();
            }
        }
        let key = key.map(super::view_cache::ViewKey::finish);
        if let Some(view) = key.as_ref().and_then(super::view_cache::get) {
            return Ok(view);
        }
        for batch in pending.chunks(ADMITTED_BATCH) {
            index.fold_admitted_batch(batch, &mut chunk_bytes, &mut chunk_count)?;
        }
        index.finalize();
        let index = Arc::new(index);
        if let Some(key) = key {
            super::view_cache::put(key, &index);
        }
        Ok(index)
    }

    /// Chunk one batch of admitted sources and add the chunks in path order
    /// under the view's remaining budgets.
    fn fold_admitted_batch(
        &mut self,
        admitted: &[(&str, String)],
        chunk_bytes: &mut usize,
        chunk_count: &mut usize,
    ) -> Result<(), String> {
        let batch_bytes = admitted
            .iter()
            .map(|(_, content)| content.len() as u64)
            .sum();
        let plan = plan_batch(
            batch_bytes,
            |bytes| {
                crate::core::index_admission::admit(
                    crate::core::index_admission::BuildKind::Bm25,
                    bytes,
                )
                .parallel_ok
            },
            || {
                crate::core::memory_guard::reclaim_now();
            },
            crate::core::memory_guard::abort_requested,
        );
        let chunked = match plan {
            BatchPlan::Withhold => {
                return Err("source search withheld under memory pressure".into());
            }
            BatchPlan::Parallel => parallel_admitted_chunks(admitted),
            BatchPlan::Sequential => admitted
                .iter()
                .map(|(_, content)| (file_allowance(content), None))
                .collect(),
        };
        for ((path, content), (full_allowance, unbounded)) in admitted.iter().zip(chunked) {
            if crate::core::memory_guard::abort_requested() {
                return Err("source search withheld under memory pressure".into());
            }
            let allowance = (*chunk_bytes).min(full_allowance);
            let count_allowance = (*chunk_count).min(FILE_CHUNK_COUNT);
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
            *chunk_bytes -= used_bytes;
            *chunk_count -= used_count;
            for chunk in chunks {
                if crate::core::memory_guard::abort_requested() {
                    return Err("source search withheld under memory pressure".into());
                }
                // This ephemeral view already charges the full admitted chunk
                // against its byte budget; retain it for query-centred previews.
                self.add_chunk_with_content_limit(chunk, None);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_batch_within_the_headroom_is_chunked_in_parallel_without_reclaim() {
        let reclaimed = Cell::new(false);
        let plan = plan_batch(1024, |_| true, || reclaimed.set(true), || false);
        assert_eq!(plan, BatchPlan::Parallel);
        assert!(!reclaimed.get());
    }

    #[test]
    fn a_refused_estimate_reclaims_then_degrades_instead_of_failing() {
        // The process sits near the hard line (e.g. a resident embedding
        // runtime): the estimate is refused before and after the reclaim, but
        // the guard is not at the hard level, so the search still runs.
        let reclaimed = Cell::new(0);
        let plan = plan_batch(
            1024,
            |_| false,
            || reclaimed.set(reclaimed.get() + 1),
            || false,
        );
        assert_eq!(plan, BatchPlan::Sequential);
        assert_eq!(reclaimed.get(), 1);
    }

    #[test]
    fn freed_pages_returned_by_the_reclaim_restore_the_parallel_path() {
        let reclaimed = Cell::new(false);
        let plan = plan_batch(1024, |_| reclaimed.get(), || reclaimed.set(true), || false);
        assert_eq!(plan, BatchPlan::Parallel);
    }

    #[test]
    fn the_hard_level_after_the_reclaim_still_withholds_the_search() {
        let plan = plan_batch(1024, |_| false, || {}, || true);
        assert_eq!(plan, BatchPlan::Withhold);
    }

    #[test]
    fn the_estimate_charges_the_batch_text_once() {
        // Before the fix each file was charged as 5 × its text (at least
        // 64 KiB), which `admit` multiplied by 5 again; the plan now passes
        // the admitted text itself.
        let seen = Cell::new(0u64);
        let _ = plan_batch(
            3 * 700,
            |bytes| {
                seen.set(bytes);
                true
            },
            || {},
            || false,
        );
        assert_eq!(seen.get(), 2100);
    }

    /// A project beyond the former 8 MiB limit was chunked again on every
    /// search. Its view is shared while the admitted texts are the same, and
    /// never once a source changed or is refused.
    #[test]
    fn a_large_corpus_is_chunked_once_while_its_admitted_texts_are_the_same() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let line = "plain words that fill one line of a large documentation page\n";
        for page in 0..6 {
            let text = format!("# Page {page}\n\n{}", line.repeat(1_600_000 / line.len()));
            std::fs::write(root.join(format!("page-{page}.md")), text).unwrap();
        }
        let build = |refused: &str| {
            BM25Index::build_from_admitted_sources(&root, None, &|_| true, |path| {
                Ok((path != refused).then(|| std::fs::read_to_string(root.join(path)).unwrap()))
            })
            .unwrap()
        };
        let first = build("");
        assert!(first.doc_count > 0);
        assert!(Arc::ptr_eq(&first, &build("")), "chunked again");
        let narrowed = build("page-3.md");
        assert!(narrowed.chunks.iter().all(|c| c.file_path != "page-3.md"));
        std::fs::write(root.join("page-1.md"), "# Page 1\n\nqqedited\n").unwrap();
        assert!(
            build("")
                .chunks
                .iter()
                .any(|c| c.content.contains("qqedited"))
        );
    }
}
