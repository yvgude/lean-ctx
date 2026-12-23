// SPDX-License-Identifier: Apache-2.0
//! Dense & hybrid search modes: inline-embed budget, engine + embedding
//! index loading, embedding alignment.

use std::path::Path;

use lean_ctx::core::bm25_index::BM25Index;
#[cfg(feature = "embeddings")]
use lean_ctx::core::embedding_index::{EmbedPass, EmbeddingIndex, settle_touched_files};
#[cfg(feature = "embeddings")]
use lean_ctx::core::embeddings::{EmbeddingEngine, windows::MAX_WINDOWS};
#[cfg(feature = "embeddings")]
use lean_ctx::core::hnsw::FlatEmbeddings;
#[cfg(feature = "embeddings")]
use lean_ctx::core::hybrid_search::HybridConfig;
use lean_ctx::core::hybrid_search::format_hybrid_results;

#[allow(clippy::wildcard_imports)]
use super::*;

/// #512: max chunks the hybrid/dense path will embed *inline* (under the
/// per-request watchdog) before degrading instead of embedding. A server that
/// started before the on-disk dense index existed would otherwise embed the
/// whole corpus on the first query — observed as a runaway 500%+ CPU child the
/// 120s watchdog abandons but cannot cancel. Tunable via
/// `LEAN_CTX_HYBRID_INLINE_EMBED_MAX`; `0` disables the guard (always embed
/// inline — the pre-#512 behavior).
#[cfg(feature = "embeddings")]
pub(crate) fn inline_embed_max_chunks() -> usize {
    const DEFAULT_MAX: usize = 2000;
    std::env::var("LEAN_CTX_HYBRID_INLINE_EMBED_MAX")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX)
}

/// Pure budget check for the cold-start guard (#512): `max == 0` disables it,
/// and the budget is inclusive (`pending == max` still embeds inline).
#[cfg(feature = "embeddings")]
pub(crate) fn exceeds_inline_embed_budget(pending: usize, max: usize) -> bool {
    max > 0 && pending > max
}

/// Decide whether this call would trigger a large inline embed the watchdog
/// cannot safely bound (#512). Returns the pending-chunk count when the call
/// should degrade instead of embedding inline; `None` keeps the normal path
/// (warm index, or an incremental embed of only a few changed chunks).
///
/// A resident index shrunk to snippets after embedding never embeds inline:
/// `ensure_embeddings` only re-aligns it. Its snippet bodies hash as changed,
/// so counting them would refuse every search after the first (gh-2282).
///
/// The budget counts model inputs, not chunks: a chunk longer than the model's
/// window is embedded in several. Files that were only touched (a checkout)
/// are recognised by their text before the call degrades because of them.
#[cfg(feature = "embeddings")]
pub(crate) fn cold_start_embed_guard(
    embed_idx: &mut EmbeddingIndex,
    root: &Path,
    index: &BM25Index,
) -> Option<usize> {
    if index.content_truncated {
        return None;
    }
    let max = inline_embed_max_chunks();
    let (mut pending, mut inputs) = pending_embeds(embed_idx, index);
    if exceeds_inline_embed_budget(inputs, max) && settle_touched_files(embed_idx, root, index) {
        if let Err(e) = embed_idx.save(root) {
            tracing::warn!("saving settled embedding states failed: {e}");
        }
        (pending, inputs) = pending_embeds(embed_idx, index);
    }
    exceeds_inline_embed_budget(inputs, max).then_some(pending)
}

/// Chunks of stale files, and the model inputs they cost by estimate.
#[cfg(feature = "embeddings")]
fn pending_embeds(embed_idx: &EmbeddingIndex, index: &BM25Index) -> (usize, usize) {
    /// Index terms per model input: below the smallest window (256 tokens),
    /// since a term can take more than one token.
    const TERMS_PER_INPUT: usize = 200;
    let stale = embed_idx.stale_files(index);
    let stale: std::collections::HashSet<&str> = stale.iter().map(String::as_str).collect();
    index
        .chunks
        .iter()
        .filter(|c| stale.contains(c.file_path.as_str()))
        .fold((0, 0), |(chunks, inputs), c| {
            let windows = c.token_count.div_ceil(TERMS_PER_INPUT);
            (chunks + 1, inputs + windows.clamp(1, MAX_WINDOWS))
        })
}

/// Outcome of one dense or hybrid run against a BM25 index. Only an `Aligned`
/// run proves that persisted vectors cover every chunk of that index, so only
/// it may shrink the resident bodies to snippets afterwards.
#[derive(Debug)]
pub(crate) enum DenseRun {
    /// Ranked with vectors aligned to every chunk of the index.
    Aligned(String),
    /// Answered without aligned vectors (BM25 fallback, build hint or error):
    /// the resident bodies must stay full for a later embedding pass.
    Unaligned(String),
    /// The index was shrunk to snippets but no persisted vectors cover it. Its
    /// bodies cannot be embedded, so the caller reloads a full-body index.
    TruncatedUnaligned,
}

impl DenseRun {
    /// The answer text for callers whose index is never the resident one
    /// (freshly loaded, so never truncated).
    pub(crate) fn into_text(self) -> String {
        match self {
            Self::Aligned(text) | Self::Unaligned(text) => text,
            Self::TruncatedUnaligned => "ERR: resident index lost its embeddings after \
                 shrinking to snippets; retry, or use mode=bm25"
                .to_string(),
        }
    }
}

/// A resident index shrunk to snippets is only usable for dense ranking when
/// the persisted vectors already cover every chunk; otherwise
/// `ensure_embeddings` would refuse it (it never embeds snippet bodies).
#[cfg(feature = "embeddings")]
pub(crate) fn truncated_resident_without_vectors(
    embed_idx: &EmbeddingIndex,
    index: &BM25Index,
) -> bool {
    index.content_truncated && !embed_idx.covers(&index.chunks)
}

/// One-line, deterministic hint pointing at the out-of-band dense build. Shared
/// by the hybrid fallback and the dense fail-fast so the guidance never drifts.
#[cfg(feature = "embeddings")]
pub(crate) fn dense_build_hint(pending: usize, compact: bool) -> String {
    if compact {
        format!("[dense not built: {pending} chunks pending — run: lean-ctx index build-semantic]")
    } else {
        format!(
            "[lean-ctx: dense index not built ({pending} chunks would embed inline). \
             Build it once — no per-query embed, no cold-start hang: \
             lean-ctx index build-semantic]"
        )
    }
}

/// #1259: is the default BM25 ranking running *because* the dense index was
/// never built? Cheap enough for the hot path — a file-existence check, no
/// engine load. Callers use it to label the degradation instead of reporting
/// lexical hits as "semantic". False when dense is deliberately off (#686):
/// there is nothing to build then.
pub(crate) fn dense_index_missing(root: &Path) -> bool {
    #[cfg(feature = "embeddings")]
    {
        HybridConfig::from_config().dense_enabled
            && !lean_ctx::core::index_namespace::vectors_dir(root)
                .join("embeddings.bin")
                .exists()
    }
    #[cfg(not(feature = "embeddings"))]
    {
        let _ = root;
        false
    }
}

/// Whether a search without a requested mode runs hybrid: dense is enabled,
/// `build-semantic` left a finished index (`embeddings.bin`, no resumable
/// `embeddings.partial` checkpoint), and the memory guard allows loading the
/// vectors. Otherwise the default stays BM25 (#1259 labels the degradation).
pub(crate) fn dense_index_ready(root: &Path) -> bool {
    #[cfg(feature = "embeddings")]
    {
        HybridConfig::from_config().dense_enabled
            && lean_ctx::core::index_namespace::vectors_dir(root)
                .join("embeddings.bin")
                .exists()
            && lean_ctx::core::embedding_index::partial_progress(root).is_none()
            && !lean_ctx::core::memory_guard::abort_requested()
            && !lean_ctx::core::memory_guard::is_under_pressure()
    }
    #[cfg(not(feature = "embeddings"))]
    {
        let _ = root;
        false
    }
}

pub(crate) fn hybrid_search_mode(
    query: &str,
    root: &Path,
    index: &BM25Index,
    top_k: usize,
    compact: bool,
    filter: &SearchFilter,
) -> DenseRun {
    #[cfg(feature = "embeddings")]
    {
        let cfg = HybridConfig::from_config();

        // Dense disabled (#686): skip the embedding engine + index build/persist
        // and rank with BM25 + graph proximity + reranking (+ SPLADE) only — the
        // exact fallback the pipeline uses when embeddings are absent, so results
        // stay coherent while the vector footprint and embed latency disappear.
        if !cfg.dense_enabled {
            return DenseRun::Unaligned(bm25_graph_search(
                query, root, index, top_k, compact, filter, &cfg,
            ));
        }

        let (engine, mut embed_idx) = match load_engine_and_index(root) {
            Ok(v) => v,
            Err(e) => return DenseRun::Unaligned(format!("ERR: {e}")),
        };

        if truncated_resident_without_vectors(&embed_idx, index) {
            return DenseRun::TruncatedUnaligned;
        }

        // #512: cold-start guard. Never embed a large corpus inline under the
        // request watchdog (it produces a runaway the watchdog abandons but
        // cannot cancel). Degrade to the BM25+graph path — the same coherent
        // fallback used when dense is disabled — and tell the user to build the
        // dense index once, out of band. Incremental embeds (few changed chunks
        // on a warm index) stay inline and fast.
        if let Some(pending) = cold_start_embed_guard(&mut embed_idx, root, index) {
            let base = bm25_graph_search(query, root, index, top_k, compact, filter, &cfg);
            return DenseRun::Unaligned(format!("{base}\n{}", dense_build_hint(pending, compact)));
        }

        let (aligned, coverage, changed_files) =
            match ensure_embeddings(root, index, engine, &mut embed_idx) {
                Ok(v) => v,
                Err(e) => return DenseRun::Unaligned(format!("ERR: {e}")),
            };

        let backend = match lean_ctx_ext::core::dense_backend::DenseBackendKind::try_from_env() {
            Ok(v) => v,
            Err(e) => return DenseRun::Unaligned(format!("ERR: {e}")),
        };
        let filter_fn = |p: &str| filter.matches(p);
        let filter_pred: Option<&dyn Fn(&str) -> bool> = filter
            .is_active()
            .then_some(&filter_fn as &dyn Fn(&str) -> bool);
        // Interleave keeps each retriever's order; the session graph and the
        // SPLADE boost would reorder it, so neither applies there.
        let interleave = cfg.fusion == lean_ctx::core::hybrid_search::FusionMode::Interleave;
        let graph_ranks = if interleave {
            None
        } else {
            graph_rrf_ranks_for_search_root(root)
        };
        let graph_ranks_ref = graph_ranks.as_ref();
        let mut results = match lean_ctx_ext::core::dense_backend::hybrid_results(
            backend,
            root,
            index,
            engine,
            &aligned,
            &changed_files,
            query,
            top_k,
            &cfg,
            filter_pred,
            graph_ranks_ref,
        ) {
            Ok(v) => v,
            Err(e) => return DenseRun::Unaligned(format!("ERR: {e}")),
        };

        if cfg.splade_weight > 0.0 && !interleave {
            let splade = lean_ctx_ext::core::splade_retrieval::hybrid_retrieve(query, index, top_k);
            if !splade.is_empty() {
                boost_with_splade(&mut results, &splade, cfg.splade_weight);
            }
        }

        results.truncate(top_k);

        let header = if compact {
            format!(
                "semantic_search(hybrid,{top_k}) → {} results, {} chunks, embed_cov={:.0}%\n",
                results.len(),
                index.doc_count,
                coverage * 100.0
            )
        } else {
            format!(
                "Semantic search (Hybrid): \"{}\" ({} results from {} indexed chunks in {}, embeddings coverage {:.0}%)\n",
                truncate_query(query, 60),
                results.len(),
                index.doc_count,
                lean_ctx::core::pathutil::strip_verbatim(root.to_path_buf()).display(),
                coverage * 100.0
            )
        };

        DenseRun::Aligned(format!(
            "{header}{}",
            format_hybrid_results(&results, compact)
        ))
    }
    #[cfg(not(feature = "embeddings"))]
    {
        let mut results = index.search(query, filtered_candidate_k(top_k, filter.is_active()));
        if filter.is_active() {
            results.retain(|x| filter.matches(&x.file_path));
        }

        let graph_ranks = graph_rrf_ranks_for_search_root(root);
        if let Some(ref graph_ranks) = graph_ranks {
            const GRAPH_RRF_K: f64 = 60.0;
            for r in &mut results {
                if let Some(&rank) = graph_ranks.get(&r.file_path) {
                    r.score += 1.0 / (GRAPH_RRF_K + rank as f64 + 1.0);
                }
            }
            results.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }

        results.truncate(top_k);
        let graph_tag = if graph_ranks.is_some() { "+graph" } else { "" };
        let header = if compact {
            format!(
                "semantic_search(bm25{graph_tag},{top_k}) → {} results, {} chunks indexed\n",
                results.len(),
                index.doc_count
            )
        } else {
            format!(
                "Semantic search (BM25{graph_tag}): \"{}\" ({} results from {} indexed chunks in {})\n",
                truncate_query(query, 60),
                results.len(),
                index.doc_count,
                lean_ctx::core::pathutil::strip_verbatim(root.to_path_buf()).display(),
            )
        };
        DenseRun::Unaligned(format!(
            "{header}{}",
            format_search_results(&results, compact)
        ))
    }
}

pub(crate) fn dense_search_mode(
    query: &str,
    root: &Path,
    index: &BM25Index,
    top_k: usize,
    compact: bool,
    filter: &SearchFilter,
) -> DenseRun {
    let (results, coverage) = match dense_hits(query, root, index, top_k, compact, filter) {
        Ok(ranked) => ranked,
        Err(answer) => return answer,
    };
    let header = if compact {
        format!(
            "semantic_search(dense,{top_k}) → {} results, {} chunks, embed_cov={:.0}%\n",
            results.len(),
            index.doc_count,
            coverage * 100.0
        )
    } else {
        format!(
            "Semantic search (Dense): \"{}\" ({} results from {} indexed chunks in {}, embeddings coverage {:.0}%)\n",
            truncate_query(query, 60),
            results.len(),
            index.doc_count,
            lean_ctx::core::pathutil::strip_verbatim(root.to_path_buf()).display(),
            coverage * 100.0
        )
    };
    DenseRun::Aligned(format!(
        "{header}{}",
        format_hybrid_results(&results, compact)
    ))
}

/// The dense ranking of `mode="dense"` (and of `mode="both"`): the top
/// `top_k` hits, each with its similarity, and the embeddings coverage; or
/// the answer to give instead (build hint, error, truncated index).
pub(crate) fn dense_hits(
    query: &str,
    root: &Path,
    index: &BM25Index,
    top_k: usize,
    compact: bool,
    filter: &SearchFilter,
) -> Result<(Vec<lean_ctx::core::hybrid_search::HybridResult>, f64), DenseRun> {
    #[cfg(feature = "embeddings")]
    {
        let (engine, mut embed_idx) =
            load_engine_and_index(root).map_err(|e| DenseRun::Unaligned(format!("ERR: {e}")))?;

        if truncated_resident_without_vectors(&embed_idx, index) {
            return Err(DenseRun::TruncatedUnaligned);
        }

        // #512: explicit dense has no BM25 fallback to degrade into, so fail fast
        // with the same actionable hint rather than embed the whole corpus inline
        // under the watchdog (the cold-start runaway). A warm/incremental index
        // passes through untouched.
        if let Some(pending) = cold_start_embed_guard(&mut embed_idx, root, index) {
            return Err(DenseRun::Unaligned(dense_build_hint(pending, compact)));
        }

        let (aligned, coverage, changed_files) =
            ensure_embeddings(root, index, engine, &mut embed_idx)
                .map_err(|e| DenseRun::Unaligned(format!("ERR: {e}")))?;

        let backend = lean_ctx_ext::core::dense_backend::DenseBackendKind::try_from_env()
            .map_err(|e| DenseRun::Unaligned(format!("ERR: {e}")))?;

        let filter_fn = |p: &str| filter.matches(p);
        let filter_pred: Option<&dyn Fn(&str) -> bool> = filter
            .is_active()
            .then_some(&filter_fn as &dyn Fn(&str) -> bool);

        let title_weight = lean_ctx::core::bm25_index::page_fields::dense_weight();
        let candidate_k = super::title_boost::candidate_k(
            filtered_candidate_k(top_k, filter.is_active()),
            top_k,
            title_weight,
        );
        let mut results = lean_ctx_ext::core::dense_backend::dense_results_as_hybrid(
            backend,
            root,
            index,
            engine,
            &aligned,
            &changed_files,
            query,
            candidate_k,
            filter_pred,
        )
        .map_err(|e| DenseRun::Unaligned(format!("ERR: {e}")))?;
        boost_dense_titles(&mut results, index, engine, query, title_weight);
        results.truncate(top_k);
        Ok((results, coverage))
    }
    #[cfg(not(feature = "embeddings"))]
    {
        let _ = (query, root, index, top_k, compact, filter);
        Err(DenseRun::Unaligned(
            "ERR: embeddings feature not enabled".to_string(),
        ))
    }
}

/// Applies the dense title boost (`title_boost`) to `results`, embedding the
/// title text of the candidate pages that have one. A failed query or title
/// embedding leaves the ranking as it is.
#[cfg(feature = "embeddings")]
fn boost_dense_titles(
    results: &mut [lean_ctx::core::hybrid_search::HybridResult],
    index: &BM25Index,
    engine: &EmbeddingEngine,
    query: &str,
    weight: f64,
) {
    if weight <= 0.0 || index.page_fields.is_empty() {
        return;
    }
    let mut texts: Vec<String> = Vec::new();
    for result in results.iter() {
        if let Some(fields) = index.page_fields.get(&result.file_path) {
            let text = fields.text();
            if !texts.contains(&text) {
                texts.push(text);
            }
        }
    }
    if texts.is_empty() {
        return;
    }
    let Ok(query_vec) = engine.embed_query_cached(query) else {
        return;
    };
    let vectors = super::title_boost::vectors::for_texts(engine, &texts);
    super::title_boost::apply(results, index, weight, |text| {
        vectors
            .get(text)
            .map(|v| lean_ctx::core::embeddings::cosine_similarity(&query_vec, v))
    });
}

#[cfg(feature = "embeddings")]
/// How long a semantic call waits for hard memory pressure to clear before it
/// fails. The guardian samples every 3 s under pressure, so this spans two
/// samples: a short spike (another process freeing memory) no longer turns
/// into a failed search.
const PRESSURE_WAIT: std::time::Duration = std::time::Duration::from_secs(7);
#[cfg(feature = "embeddings")]
const PRESSURE_POLL: std::time::Duration = std::time::Duration::from_millis(200);

#[cfg(feature = "embeddings")]
/// Polls `under_pressure` until it reports `false` or `wait` has passed.
/// Returns whether the pressure cleared.
pub(crate) fn wait_for_pressure_to_clear(
    under_pressure: impl Fn() -> bool,
    wait: std::time::Duration,
    poll: std::time::Duration,
) -> bool {
    let deadline = std::time::Instant::now() + wait;
    loop {
        if !under_pressure() {
            return true;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep(poll.min(deadline - now));
    }
}

#[cfg(feature = "embeddings")]
fn reject_under_hard_pressure(operation: &str) -> Result<(), String> {
    if wait_for_pressure_to_clear(
        lean_ctx::core::memory_guard::abort_requested,
        PRESSURE_WAIT,
        PRESSURE_POLL,
    ) {
        Ok(())
    } else {
        Err(format!(
            "{operation} cancelled during hard memory pressure (waited {} s; retry later or use mode=bm25)",
            PRESSURE_WAIT.as_secs()
        ))
    }
}

#[cfg(feature = "embeddings")]
pub(crate) fn load_engine_and_index(
    root: &Path,
) -> Result<(&'static EmbeddingEngine, EmbeddingIndex), String> {
    reject_under_hard_pressure("semantic embedding load")?;
    let cfg = lean_ctx::core::config::Config::load();
    let profile = lean_ctx::core::config::MemoryProfile::effective(&cfg);
    if !profile.embeddings_enabled() {
        return Err("embeddings disabled by memory_profile=low".into());
    }

    let engine = {
        let _phase = lean_ctx::core::phase_timing::enter("dense: embedding engine load");
        lean_ctx::core::embeddings::shared_engine()
            .ok_or_else(|| "embedding engine load failed".to_string())?
    };

    let identity = engine.index_identity();
    let model_name = identity.as_str();
    let mut idx = EmbeddingIndex::load(root)
        .unwrap_or_else(|| EmbeddingIndex::new_with_model(engine.dimensions(), model_name));

    if let Some((stored, current)) = idx.model_mismatch(model_name) {
        tracing::warn!(
            "[embeddings] model changed: {stored} → {current}. Re-indexing all embeddings."
        );
        idx = EmbeddingIndex::new_with_model(engine.dimensions(), model_name);
    } else if idx.dimension_mismatch(engine.dimensions()) {
        tracing::warn!(
            "[embeddings] dimension mismatch: index={}d, engine={}d. Re-indexing.",
            idx.dimensions,
            engine.dimensions()
        );
        idx = EmbeddingIndex::new_with_model(engine.dimensions(), model_name);
    }

    if idx.model_id.is_none() {
        idx.model_id = Some(model_name.to_string());
    }

    Ok((engine, idx))
}

/// Aligned embedding corpus as a single contiguous [`FlatEmbeddings`] allocation,
/// plus coverage and the list of files re-embedded this call. The flat row-major
/// layout gives sequential memory access during dot-product scoring — one
/// dereference instead of the two-level indirection of `Arc<[Vec<f32>]>`.
#[cfg(feature = "embeddings")]
pub(crate) type AlignedEmbeddings = (FlatEmbeddings, f64, Vec<String>);

#[cfg(feature = "embeddings")]
pub(crate) fn ensure_embeddings(
    root: &Path,
    index: &BM25Index,
    engine: &EmbeddingEngine,
    embed_idx: &mut EmbeddingIndex,
) -> Result<AlignedEmbeddings, String> {
    // A resident index whose bodies were shrunk to snippets (post-embedding RAM
    // reclaim) must NEVER drive re-embedding: `files_needing_update` hashes
    // `c.content`, so the shorter snippets would falsely flag every file as
    // changed and replace vectors persisted earlier this session. Embeddings
    // for exactly these chunks were already built and saved before truncation,
    // and alignment is keyed by (path, start, end) — not content — so we just
    // re-align here. If a file genuinely changed, the BM25 cache fingerprint
    // goes stale and a fresh index (reloaded from disk) replaces this one,
    // restoring the normal re-embed path.
    // The MCP modes check `truncated_resident_without_vectors` first and reload
    // a full-body index instead of reaching this refusal.
    if index.content_truncated {
        let aligned = embed_idx.get_aligned_flat(&index.chunks).ok_or_else(|| {
            "embedding alignment failed on truncated resident index; \
                 refusing to re-embed snippet-only bodies"
                .to_string()
        })?;
        let coverage = embed_idx.coverage(index.chunks.len());
        return Ok((aligned, coverage, Vec::new()));
    }

    let _phase = lean_ctx::core::phase_timing::enter("dense: embedding changed chunks");
    let stale = embed_idx.stale_files(index);
    let mut changed_files = Vec::new();
    if !stale.is_empty() {
        changed_files = embed_and_save(root, index, engine, embed_idx, &stale, false)?;
    }

    if let Some(aligned) = embed_idx.get_aligned_flat(&index.chunks) {
        if !changed_files.is_empty() {
            lean_ctx::core::embedding_index::clear_partial_marker(root);
        }
        let coverage = embed_idx.coverage(index.chunks.len());
        return Ok((aligned, coverage, changed_files));
    }

    // Alignment missing: rebuild everything once via batched inference.
    let mut all_files: Vec<String> = index.chunks.iter().map(|c| c.file_path.clone()).collect();
    all_files.sort();
    all_files.dedup();
    embed_and_save(root, index, engine, embed_idx, &all_files, true)?;

    let aligned = embed_idx
        .get_aligned_flat(&index.chunks)
        .ok_or_else(|| "embedding alignment failed after full rebuild".to_string())?;
    lean_ctx::core::embedding_index::clear_partial_marker(root);
    let coverage = embed_idx.coverage(index.chunks.len());
    Ok((aligned, coverage, all_files))
}

/// Embed the full chunk texts of `files` and persist the index; `force` embeds
/// files whose text did not change, too. Returns the files whose vectors were
/// replaced or removed: exactly those an external vector store has to sync.
#[cfg(feature = "embeddings")]
fn embed_and_save(
    root: &Path,
    index: &BM25Index,
    engine: &EmbeddingEngine,
    embed_idx: &mut EmbeddingIndex,
    files: &[String],
    force: bool,
) -> Result<Vec<String>, String> {
    let outcome = EmbedPass {
        root,
        bm25: index,
        force,
    }
    .run(
        embed_idx,
        files,
        &mut |texts| engine.embed_documents(texts),
        &mut |_| {},
        &mut |_| {},
    )
    .map_err(|e| format!("batch embed failed: {e}"))?;
    if outcome.changed() {
        reject_under_hard_pressure(if force {
            "embedding rebuild"
        } else {
            "embedding update"
        })?;
        embed_idx
            .save(root)
            .map_err(|e| format!("save embeddings failed: {e}"))?;
    }
    Ok(outcome.embedded)
}
