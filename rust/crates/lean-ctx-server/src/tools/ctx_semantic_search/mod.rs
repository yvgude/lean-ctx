// SPDX-License-Identifier: Apache-2.0
use std::path::Path;

use crate::tools::CrpMode;
use lean_ctx::core::bm25_index::{BM25Index, SaveOutcome, format_search_results};
#[cfg(feature = "embeddings")]
use lean_ctx::core::embedding_index::EmbeddingIndex;
#[cfg(feature = "embeddings")]
use lean_ctx::core::embeddings::EmbeddingEngine;
use lean_ctx::core::hybrid_search::HybridResult;
use lean_ctx::core::protocol::display_path;

/// Performs semantic code search using BM25, dense embeddings, or hybrid ranking.
#[allow(clippy::too_many_arguments)]
pub fn handle(
    query: &str,
    path: &str,
    top_k: usize,
    crp_mode: CrpMode,
    languages: Option<&[String]>,
    path_glob: Option<&str>,
    mode: Option<&str>,
    workspace: Option<bool>,
    artifacts: Option<bool>,
) -> String {
    handle_for_tool(
        "ctx_search",
        query,
        path,
        top_k,
        crp_mode,
        languages,
        path_glob,
        mode,
        workspace,
        artifacts,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_for_tool(
    tool: &str,
    query: &str,
    path: &str,
    top_k: usize,
    crp_mode: CrpMode,
    languages: Option<&[String]>,
    path_glob: Option<&str>,
    mode: Option<&str>,
    workspace: Option<bool>,
    artifacts: Option<bool>,
) -> String {
    let (root, _) = match resolve_search_root(path) {
        Ok(value) => value,
        Err(error) => return format!("ERR: {error}"),
    };
    lean_ctx::core::policy::runtime::with_project_source_view(&root.to_string_lossy(), || {
        handle_inner(
            tool, query, path, top_k, crp_mode, languages, path_glob, mode, workspace, artifacts,
        )
    })
    .unwrap_or_else(|error| format!("ERR: {error}"))
}

#[allow(clippy::too_many_arguments)]
fn handle_inner(
    tool: &str,
    query: &str,
    path: &str,
    top_k: usize,
    crp_mode: CrpMode,
    languages: Option<&[String]>,
    path_glob: Option<&str>,
    mode: Option<&str>,
    workspace: Option<bool>,
    artifacts: Option<bool>,
) -> String {
    let (root_buf, subdir) = match resolve_search_root(path) {
        Ok(v) => v,
        Err(e) => return format!("ERR: {e}"),
    };
    let root = root_buf.as_path();

    // The linked vault's pages are indexed as passages in the background
    // (detached, local replica only); a later search finds what changed.
    if !lean_ctx::core::policy::runtime::is_active() {
        lean_ctx::core::providers::vault_pages::index::refresh_index_if_due(
            &root.to_string_lossy(),
        );
    }

    // Query-conditioned IB (#542): remember the latest search query as a
    // fallback relevance signal for subsequent compressed reads — in the
    // caller's own session only, never the project's latest saved one, which
    // may be another agent's (I07/S03). No caller (CLI): nothing is written.
    if !lean_ctx::core::policy::runtime::is_active() && !query.trim().is_empty() {
        lean_ctx::core::session::caller::with_mut(|session| {
            if session.last_semantic_query.as_deref() != Some(query) {
                session.last_semantic_query = Some(query.to_string());
                session.increment();
            }
        });
    }

    let filter = match SearchFilter::new(languages, path_glob) {
        Ok(f) => f.with_subdir(subdir),
        Err(e) => return format!("ERR: invalid filter: {e}"),
    };

    let compact = crp_mode.is_tdd();
    // #1259: separate "caller asked for BM25" from "BM25 is what the default
    // resolves to" — only the latter is a silent degradation worth labelling.
    let mode_defaulted = mode.is_none();
    let mode = mode.unwrap_or("bm25").to_lowercase();
    let workspace = workspace.unwrap_or(false);
    let artifacts = artifacts.unwrap_or(false);

    if lean_ctx::core::policy::runtime::is_active() && (mode != "bm25" || workspace || artifacts) {
        return admitted::UNSUPPORTED.into();
    }

    if artifacts {
        return artifacts_search(query, root, top_k, compact, &filter, workspace);
    }
    if workspace {
        return workspace_search(query, root, top_k, compact, &filter, &mode);
    }

    // With a built dense index, the default mode is hybrid: what
    // `build-semantic` embedded (code and the stored vault passages) is then
    // used. Every candidate passes the serve-time gate there as well (#2063).
    // An index still building, or a hybrid run that fails, answers in BM25.
    if mode_defaulted
        && !lean_ctx::core::policy::runtime::is_active()
        && dense_index_ready(root)
        && let Some(answer) = default_hybrid(query, root, top_k, compact, &filter)
    {
        return answer;
    }

    // Both rankings, each as its own mode ranks, in one call (`rankings`).
    if mode == "both" {
        return rankings::both_rankings(tool, query, root, top_k, &filter);
    }

    // #2063: the two branches are different work. `bm25` (also the default
    // mode) reads and admits every source now; the other modes load the
    // persisted index. One shared label sent a stalled source scan to the
    // already built index.
    let index = if mode == "bm25" {
        // The scan names its own phases (walk, source admission).
        match admitted::fresh_index(root, &filter, tool) {
            Ok(index) => index,
            Err(error) => return format!("ERR: {error}"),
        }
    } else {
        let _index_phase = lean_ctx::core::phase_timing::enter("semantic: BM25 index load");
        match load_or_refresh_bm25(root) {
            Bm25LoadResult::Ready(idx) => idx,
            Bm25LoadResult::Building => return BM25_BUILDING.to_string(),
            Bm25LoadResult::Failed(reason) => return bm25_failed(&reason),
        }
    };
    let incomplete = index.incomplete_note();
    if index.doc_count == 0 {
        return with_note(
            "No admitted text chunks available for local search.".to_string(),
            incomplete,
        );
    }
    // Synonyms of a vault glossary and of the project's local glossary file
    // join the query (admitted text only); the output shows the query as asked.
    let expanded = lean_ctx::core::providers::vault_pages::glossary::expand_query_with_local(
        &index, root, query,
    );
    let searched = expanded.as_deref().unwrap_or(query);

    let answer = match mode.as_str() {
        "bm25" => {
            let mut results =
                index.search(searched, filtered_candidate_k(top_k, filter.is_active()));
            if filter.is_active() {
                results.retain(|x| filter.matches(&x.file_path));
            }
            results.truncate(top_k);

            // #1259: never call a lexical fallback "semantic". When no mode was
            // requested and the dense index was never built, name the
            // degradation and the one command that fixes it.
            let degraded = mode_defaulted
                && !lean_ctx::core::policy::runtime::is_active()
                && dense_index_missing(root);
            let header = if compact {
                format!(
                    "semantic_search({},{top_k}) → {} results, {} chunks indexed\n",
                    if degraded {
                        "bm25,dense-not-built"
                    } else {
                        "bm25"
                    },
                    results.len(),
                    index.doc_count
                )
            } else {
                format!(
                    "{}: \"{}\" ({} results from {} indexed chunks in {})\n",
                    if degraded {
                        "Lexical search (BM25 — dense index not built, \
                         run: lean-ctx index build-semantic)"
                    } else {
                        "Semantic search (BM25)"
                    },
                    truncate_query(query, 60),
                    results.len(),
                    index.doc_count,
                    lean_ctx::core::pathutil::strip_verbatim(root.to_path_buf()).display(),
                )
            };
            format!("{header}{}", format_search_results(&results, compact))
        }
        "dense" => show_asked(
            run_dense_mode(
                root,
                index,
                |idx| dense_search_mode(searched, root, idx, top_k, compact, &filter),
                || load_or_refresh_bm25(root),
            ),
            searched,
            query,
        ),
        _ => show_asked(
            run_dense_mode(
                root,
                index,
                |idx| hybrid_search_mode(searched, root, idx, top_k, compact, &filter),
                || load_or_refresh_bm25(root),
            ),
            searched,
            query,
        ),
    };
    with_note(answer, incomplete)
}

/// `out` with the note that the searched index is incomplete, after a blank
/// line so it is not read as part of the last hit. An error keeps its text.
pub(super) fn with_note(mut out: String, note: Option<&str>) -> String {
    if let Some(note) = note
        && !out.starts_with("ERR:")
        && out != BM25_BUILDING
    {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
        out.push_str(note);
        out.push('\n');
    }
    out
}

/// The default-mode hybrid run over the persisted index, or `None` to answer
/// in BM25 instead (index still building, empty, or the run failed).
fn default_hybrid(
    query: &str,
    root: &Path,
    top_k: usize,
    compact: bool,
    filter: &SearchFilter,
) -> Option<String> {
    let index = {
        let _index_phase = lean_ctx::core::phase_timing::enter("semantic: BM25 index load");
        match load_or_refresh_bm25(root) {
            Bm25LoadResult::Ready(idx) => idx,
            Bm25LoadResult::Building | Bm25LoadResult::Failed(_) => return None,
        }
    };
    if index.doc_count == 0 {
        return None;
    }
    let incomplete = index.incomplete_note();
    let expanded = lean_ctx::core::providers::vault_pages::glossary::expand_query_with_local(
        &index, root, query,
    );
    let searched = expanded.as_deref().unwrap_or(query);
    let out = run_dense_mode(
        root,
        index,
        |idx| hybrid_search_mode(searched, root, idx, top_k, compact, filter),
        || load_or_refresh_bm25(root),
    );
    (!out.starts_with("ERR:") && out != BM25_BUILDING)
        .then(|| with_note(show_asked(out, searched, query), incomplete))
}

/// `out` with its header echoing the query as asked instead of the
/// glossary-expanded one that was searched: the added terms are page text
/// and only ever steer the ranking.
fn show_asked(out: String, searched: &str, asked: &str) -> String {
    if searched == asked {
        return out;
    }
    let echoed = format!("\"{}\"", truncate_query(searched, 60));
    let (head, rest) = out.split_once('\n').unwrap_or((out.as_str(), ""));
    if !head.contains(&echoed) {
        return out;
    }
    let head = head.replacen(&echoed, &format!("\"{}\"", truncate_query(asked, 60)), 1);
    if out.contains('\n') {
        format!("{head}\n{rest}")
    } else {
        head
    }
}

const BM25_BUILDING: &str = "BM25 index is being built in the background. \
    Run ctx_search(action=\"semantic\") again in ~30s, or ctx_index(action=\"build\") to wait for completion.";

/// The answer of a mode that needs the stored index when its build failed. An
/// error, so nobody waits for a build that is not running.
fn bm25_failed(reason: &str) -> String {
    let reason = reason.trim_end_matches('.');
    format!(
        "ERR: BM25 index build failed: {reason}. Fix the cause, then run \
         ctx_index(action=\"build\"). mode=\"bm25\" searches without the stored index."
    )
}

/// Runs one dense or hybrid search and settles the resident cache afterwards.
///
/// Only a run whose vectors were aligned with `index` shrinks the resident
/// bodies to snippets. A resident index that was shrunk but has no vectors (an
/// earlier run degraded, or the vectors were removed since) is evicted and the
/// same query runs once more against a full-body index from `reload`, so the
/// search keeps working instead of refusing every later query.
fn run_dense_mode(
    root: &Path,
    index: std::sync::Arc<BM25Index>,
    run: impl Fn(&BM25Index) -> DenseRun,
    reload: impl FnOnce() -> Bm25LoadResult,
) -> String {
    let settle = |index: std::sync::Arc<BM25Index>, outcome: DenseRun| match outcome {
        DenseRun::Aligned(out) => {
            shrink_resident_after_embedding(root, index);
            out
        }
        other => other.into_text(),
    };
    match run(&index) {
        DenseRun::TruncatedUnaligned => {}
        outcome => return settle(index, outcome),
    }
    drop(index);
    if let Some(cache) = get_thread_cache() {
        lean_ctx::core::bm25_cache::evict_truncated(&cache, root);
    }
    tracing::info!(
        "[bm25_cache] resident index was shrunk without aligned embeddings; \
         reloading full bodies"
    );
    match reload() {
        Bm25LoadResult::Ready(fresh) if !fresh.content_truncated => {
            let outcome = run(&fresh);
            settle(fresh, outcome)
        }
        Bm25LoadResult::Ready(_) => DenseRun::TruncatedUnaligned.into_text(),
        Bm25LoadResult::Building => BM25_BUILDING.to_string(),
        Bm25LoadResult::Failed(reason) => bm25_failed(&reason),
    }
}

/// Reclaim the RAM held by full chunk bodies in the resident BM25 cache once the
/// dense/hybrid embedding pass has consumed and persisted them. Drops this
/// handler's `Arc` clone first so the cache becomes the sole owner and the trim
/// is zero-copy (see `bm25_cache::shrink_resident_to_snippet`).
///
/// `keep_lines = 5` matches the snippet window used everywhere results are
/// rendered (`bm25_index::search`, `dense_backend`, `hybrid_search`). Only fires
/// when embeddings are actually built (feature-gated); a BM25-only fallback build
/// must keep full bodies for a later real embedding pass.
fn shrink_resident_after_embedding(root: &Path, index: std::sync::Arc<BM25Index>) {
    #[cfg(feature = "embeddings")]
    {
        // Release our clone so the cache is the sole Arc owner; otherwise the
        // in-place trim is skipped and retried on the next search.
        let embedded = std::sync::Arc::as_ptr(&index);
        drop(index);
        if let Some(cache) = get_thread_cache() {
            let freed =
                lean_ctx::core::bm25_cache::shrink_resident_to_snippet(&cache, root, 5, embedded);
            if freed > 0 {
                tracing::info!(
                    "[bm25_cache] reclaimed ~{:.1}MB of resident chunk bodies post-embedding",
                    freed as f64 / 1_048_576.0
                );
            }
        }
    }
    #[cfg(not(feature = "embeddings"))]
    {
        let _ = (root, index);
    }
}

/// Structured single-root search used by the `semantic-search` CLI (`--json`)
/// and any programmatic caller (editor extensions). Mirrors `handle`'s
/// single-root logic but returns the ranked [`HybridResult`]s instead of a
/// formatted report, so callers control their own serialization. Reuses the
/// exact same hybrid/dense/BM25 ranking as the `ctx_semantic_search` MCP tool —
/// no second code path to drift.
pub fn search_hits(
    query: &str,
    path: &str,
    top_k: usize,
    mode: &str,
    languages: Option<&[String]>,
    path_glob: Option<&str>,
) -> Result<Vec<HybridResult>, String> {
    let (root, _) = resolve_search_root(path)?;
    lean_ctx::core::policy::runtime::with_project_source_view(&root.to_string_lossy(), || {
        search_hits_inner(query, path, top_k, mode, languages, path_glob)
    })?
}

fn search_hits_inner(
    query: &str,
    path: &str,
    top_k: usize,
    mode: &str,
    languages: Option<&[String]>,
    path_glob: Option<&str>,
) -> Result<Vec<HybridResult>, String> {
    let (root_buf, subdir) = resolve_search_root(path)?;
    let root = root_buf.as_path();

    let filter = SearchFilter::new(languages, path_glob)
        .map_err(|e| format!("invalid filter: {e}"))?
        .with_subdir(subdir);

    if lean_ctx::core::policy::runtime::is_active() && !mode.eq_ignore_ascii_case("bm25") {
        return Err(admitted::UNSUPPORTED.into());
    }
    let index = if mode.eq_ignore_ascii_case("bm25") {
        admitted::fresh_index(root, &filter, "ctx_search")?
    } else {
        std::sync::Arc::new(BM25Index::load_or_build(root))
    };
    if let Some(note) = index.incomplete_note() {
        // The hits are structured; the note goes to the log (stderr).
        tracing::warn!("{note}");
    }
    if index.doc_count == 0 {
        return Ok(Vec::new());
    }

    let results = match mode.to_lowercase().as_str() {
        "bm25" => bm25_hits(&index, query, top_k, &filter),
        "dense" => {
            #[cfg(feature = "embeddings")]
            {
                dense_results_for_root(query, root, &index, top_k, &filter).map(|(v, _)| v)?
            }
            #[cfg(not(feature = "embeddings"))]
            {
                return Err("dense mode requires the embeddings feature".to_string());
            }
        }
        _ => {
            #[cfg(feature = "embeddings")]
            {
                hybrid_results_for_root(query, root, &index, top_k, &filter).map(|(v, _)| v)?
            }
            #[cfg(not(feature = "embeddings"))]
            {
                bm25_hits(&index, query, top_k, &filter)
            }
        }
    };

    Ok(results)
}

fn bm25_hits(
    index: &BM25Index,
    query: &str,
    top_k: usize,
    filter: &SearchFilter,
) -> Vec<HybridResult> {
    let mut results = index.search(query, filtered_candidate_k(top_k, filter.is_active()));
    if filter.is_active() {
        results.retain(|x| filter.matches(&x.file_path));
    }
    results.truncate(top_k);
    results
        .into_iter()
        .map(HybridResult::from_bm25_public)
        .collect()
}

/// Rebuilds the BM25 search index for the given directory from scratch.
#[must_use]
pub fn handle_reindex(path: &str) -> String {
    guarded_legacy(path, || handle_reindex_inner(path))
}

fn handle_reindex_inner(path: &str) -> String {
    // Promote to the project root so the rebuilt index lands in the same
    // namespace the search path resolves to (#948) — reindexing a subdirectory
    // would otherwise build an index the search can never find.
    let (root_buf, _subdir) = match resolve_search_root(path) {
        Ok(v) => v,
        Err(e) => return format!("ERR: {e}"),
    };
    let root = root_buf.as_path();

    let (idx, saved) = BM25Index::reindex(root);
    reindex_answer(root, &idx, &saved.transpose())
}

/// "Reindexed" only when the index was built to its end and is on disk.
fn reindex_answer(
    root: &Path,
    idx: &BM25Index,
    saved: &std::io::Result<Option<SaveOutcome>>,
) -> String {
    let root = root.display();
    let files = idx.files.len();
    let chunks = idx.doc_count;
    match saved {
        Err(e) => format!("ERR: reindex of {root} failed, the index was not saved: {e}"),
        Ok(Some(SaveOutcome::SkippedTooLarge {
            compressed_bytes,
            limit_bytes,
        })) => format!(
            "ERR: reindex of {root} was not saved: {:.1} MB compressed exceeds the {:.0} MB cap. \
             Raise LEAN_CTX_BM25_MAX_CACHE_MB (or bm25_max_cache_mb in config) or add extra_ignore_patterns.",
            *compressed_bytes as f64 / 1_048_576.0,
            *limit_bytes as f64 / 1_048_576.0
        ),
        Ok(None) => format!(
            "ERR: reindex of {root} stopped early under memory pressure; \
             the previous index is kept: {files} files, {chunks} chunks"
        ),
        Ok(Some(SaveOutcome::Persisted { .. })) if idx.is_incomplete() => format!(
            "ERR: reindex of {root} stopped early under memory pressure; \
             a partial index was saved: {files} files, {chunks} chunks"
        ),
        Ok(Some(SaveOutcome::Persisted { .. })) => {
            format!("Reindexed {root}: {files} files, {chunks} chunks")
        }
    }
}

#[must_use]
pub fn handle_reindex_artifacts(path: &str, workspace: bool) -> String {
    guarded_legacy(path, || handle_reindex_artifacts_inner(path, workspace))
}

fn handle_reindex_artifacts_inner(path: &str, workspace: bool) -> String {
    let (root_buf, _subdir) = match resolve_search_root(path) {
        Ok(v) => v,
        Err(e) => return format!("ERR: {e}"),
    };
    let root = root_buf.as_path();

    let mut roots: Vec<std::path::PathBuf> = vec![root.to_path_buf()];
    let mut warnings: Vec<String> = Vec::new();

    if workspace {
        let linked = lean_ctx_ext::core::workspace_config::load_linked_projects(root);
        warnings.extend(linked.warnings);
        roots.extend(linked.roots);
    }

    let mut total_files = 0usize;
    let mut total_chunks = 0usize;
    for r in roots {
        let (idx, w) = lean_ctx_ext::core::artifact_index::rebuild_from_scratch(&r);
        warnings.extend(w);
        total_files += idx.files.len();
        total_chunks += idx.doc_count;
    }

    if warnings.is_empty() {
        format!("Reindexed artifacts: {total_files} files, {total_chunks} chunks")
    } else {
        format!(
            "Reindexed artifacts: {total_files} files, {total_chunks} chunks ({} warning(s))",
            warnings.len()
        )
    }
}

/// Find chunks semantically related to a given file location.
///
/// Marchionini (2006): Exploratory search navigates from known points.
/// This enables "show me similar code" workflows.
pub fn handle_find_related(
    file_path: &str,
    line: usize,
    project_root: &str,
    top_k: usize,
    crp_mode: CrpMode,
) -> String {
    guarded_legacy(project_root, || {
        handle_find_related_inner(file_path, line, project_root, top_k, crp_mode)
    })
}

fn guarded_legacy(path: &str, operation: impl FnOnce() -> String) -> String {
    let (root, _) = match resolve_search_root(path) {
        Ok(value) => value,
        Err(error) => return format!("ERR: {error}"),
    };
    lean_ctx::core::policy::runtime::with_project_source_view(&root.to_string_lossy(), || {
        if lean_ctx::core::policy::runtime::is_active() {
            admitted::UNSUPPORTED.into()
        } else {
            operation()
        }
    })
    .unwrap_or_else(|error| format!("ERR: {error}"))
}

/// `path` as the index may spell it, with forward slashes: relative to one of
/// `roots`, without a leading `./`. Results print `/` on every system, while a
/// Windows index holds `\`, so a copied path never matched (#2365).
fn index_relative(path: &str, roots: &[&str]) -> String {
    let plain = |p: &str| {
        let p = display_path(p);
        p.strip_prefix("//?/").map_or(p.clone(), str::to_string)
    };
    let path = plain(path);
    for root in roots {
        let root = plain(root);
        let root = root.trim_end_matches('/');
        if let Some((head, tail)) = path.split_at_checked(root.len())
            && (head == root || cfg!(windows) && head.eq_ignore_ascii_case(root))
            && !root.is_empty()
            && let Some(rel) = tail.strip_prefix('/')
        {
            return rel.to_string();
        }
    }
    path.trim_start_matches("./").to_string()
}

fn handle_find_related_inner(
    file_path: &str,
    line: usize,
    project_root: &str,
    top_k: usize,
    crp_mode: CrpMode,
) -> String {
    let (root_buf, _subdir) = match resolve_search_root(project_root) {
        Ok(v) => v,
        Err(e) => return format!("ERR: {e}"),
    };
    let root = root_buf.as_path();

    let index = BM25Index::load_or_build(root);
    if index.doc_count == 0 {
        return "ERR: empty index. Run ctx_index(action=\"build\") first.".to_string();
    }

    // Prefer the exact spelling: on Unix a backslash is a legal file name byte.
    let indexed_path = if index.chunks.iter().any(|c| c.file_path == file_path) {
        file_path.to_string()
    } else {
        let wanted = index_relative(file_path, &[&root.to_string_lossy(), project_root]);
        index
            .chunks
            .iter()
            .find(|c| display_path(&c.file_path) == wanted)
            .map_or(wanted, |c| c.file_path.clone())
    };

    // The chunk's text becomes the query: a chunk of a loaded index whose
    // source no longer admits it (G04, one serve-time gate for this request)
    // is neither used nor named — the answer is the one for a missing chunk.
    // Pack and role are pinned for the decision; a view that reports a change
    // answers like a missing chunk.
    let source_chunk =
        lean_ctx::core::bm25_index::source_gate::pinned(index.source_root.as_deref(), || {
            let mut gate = index.source_gate();
            index
                .chunks
                .iter()
                .find(|c| c.file_path == indexed_path && c.start_line <= line && c.end_line >= line)
                .filter(|chunk| {
                    lean_ctx::core::bm25_index::source_gate::chunk_served(&mut gate, chunk)
                })
        })
        .flatten();

    let Some(source_chunk) = source_chunk else {
        return format!(
            "ERR: no indexed chunk found at {file_path}:{line}. \
             Build or refresh the index with ctx_index(action=\"build\")."
        );
    };

    let query_text = source_chunk.content.clone();
    let source_file = display_path(&source_chunk.file_path);
    let source_start = source_chunk.start_line;

    let compact = crp_mode != CrpMode::Off;

    let results = find_related_internal(&query_text, root, &index, top_k + 5, compact);

    let mut lines: Vec<String> = results
        .into_iter()
        .filter(|l| !display_path(l).contains(&format!("{source_file}:{source_start}-")))
        .take(top_k)
        .collect();

    let header = if compact {
        format!(
            "find_related({file_path}:{line}) → {} results\n",
            lines.len()
        )
    } else {
        format!("Find related to {file_path}:{line} (semantic similarity)\n")
    };

    lines.insert(0, header);
    with_note(lines.join(""), index.incomplete_note())
}

fn find_related_internal(
    query: &str,
    root: &Path,
    index: &BM25Index,
    top_k: usize,
    compact: bool,
) -> Vec<String> {
    let Ok(filter) = SearchFilter::new(None, None) else {
        return vec!["ERR: filter init failed\n".to_string()];
    };
    let output = hybrid_search_mode(query, root, index, top_k, compact, &filter).into_text();
    output.lines().map(|l| format!("{l}\n")).collect()
}

fn truncate_query(q: &str, max: usize) -> &str {
    if q.len() <= max {
        return q;
    }
    match q.char_indices().nth(max) {
        Some((byte_idx, _)) => &q[..byte_idx],
        None => q,
    }
}

/// Public wrapper for eval harness: load embedding engine + index.
#[cfg(feature = "embeddings")]
pub fn load_engine_and_index_pub(
    root: &Path,
) -> Result<(&'static EmbeddingEngine, EmbeddingIndex), String> {
    load_engine_and_index(root)
}

/// Public wrapper for eval harness: prepare embeddings for a project.
#[cfg(feature = "embeddings")]
pub fn ensure_embeddings_for_eval(
    root: &Path,
    index: &BM25Index,
    engine: &EmbeddingEngine,
    embed_idx: &mut EmbeddingIndex,
) -> Result<AlignedEmbeddings, String> {
    ensure_embeddings(root, index, engine, embed_idx)
}

/// Public wrapper for eval harness: apply SPLADE boosting.
pub fn boost_with_splade_pub(
    results: &mut [HybridResult],
    splade: &[lean_ctx_ext::core::splade_retrieval::SpladeResult],
    weight: f64,
) {
    boost_with_splade(results, splade, weight);
}

mod admitted;
pub(crate) use lean_ctx::core::bm25_store;
mod dense;
pub(crate) mod multi_root;
mod rankings;
mod scope;
mod title_boost;

pub(crate) use bm25_store::*;
pub use bm25_store::{get_thread_cache, set_thread_cache};
pub(crate) use dense::*;
pub(crate) use multi_root::*;
pub(crate) use scope::*;

#[cfg(test)]
mod glossary_tests;
#[cfg(test)]
mod perf_tests;
#[cfg(test)]
mod rankings_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod title_boost_tests;
