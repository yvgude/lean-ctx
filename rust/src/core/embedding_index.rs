//! Persistent, incremental embedding index.
//!
//! Stores pre-computed chunk embeddings alongside file content hashes.
//! On re-index, only files whose hash has changed get re-embedded,
//! avoiding expensive model inference for unchanged code. The vectors are
//! those of the full chunk texts (`full_text`), not of the stored snippets.
//!
//! Storage format: `~/.lean-ctx/vectors/<project_hash>/embeddings.bin` (postcard)

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};

use super::bm25_index::{BM25Index, CodeChunk, IndexedFileState};
use super::embedding_quant::{self, QuantizedVector};
use super::hnsw::FlatEmbeddings;

#[cfg(feature = "embeddings")]
mod full_text;
#[cfg(feature = "embeddings")]
pub use full_text::{EmbedPass, PassOutcome, settle_touched_files};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddingIndex {
    pub version: u32,
    pub dimensions: usize,
    /// Model identifier that generated these embeddings.
    /// Used for mismatch detection when the user switches models.
    #[serde(default)]
    pub model_id: Option<String>,
    pub entries: Vec<EmbeddingEntry>,
    pub file_hashes: HashMap<String, String>,
    /// The file text behind the vectors of each project file: `file_hashes`
    /// covers the stored snippets only and misses an edit below them.
    pub file_texts: HashMap<String, FileText>,
    /// Files changed in this copy since it was loaded: all a save writes, so
    /// what other writers stored for other files meanwhile stays.
    #[serde(skip)]
    changed_here: HashSet<String>,
}

/// The file state and text the vectors of one file were computed from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileText {
    mtime_ms: u64,
    size_bytes: u64,
    /// Hash of the admitted file text; `None` when the vectors came from the
    /// stored snippets because the full text could not be used.
    text_hash: Option<String>,
}

impl FileText {
    #[cfg(feature = "embeddings")]
    fn new(state: &IndexedFileState, text_hash: Option<String>) -> Self {
        Self {
            mtime_ms: state.mtime_ms,
            size_bytes: state.size_bytes,
            text_hash,
        }
    }

    /// Whether this record was taken from the file in `state`.
    fn is_of(&self, state: &IndexedFileState) -> bool {
        self.mtime_ms == state.mtime_ms && self.size_bytes == state.size_bytes
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddingEntry {
    pub file_path: String,
    pub symbol_name: String,
    pub start_line: usize,
    pub end_line: usize,
    /// int8-quantized embedding (turbovec-derived) — 4× smaller on disk.
    pub quant: QuantizedVector,
    pub content_hash: String,
}

impl EmbeddingEntry {
    /// Write the dequantized embedding directly into `dest`, avoiding
    /// intermediate `Vec<f32>` allocation.
    fn write_into_flat(&self, dest: &mut Vec<f32>) {
        let q = &self.quant;
        let scale = q.scale;
        if scale == 0.0 {
            dest.resize(dest.len() + q.code.len(), 0.0);
        } else {
            for &c in &q.code {
                dest.push(f32::from(c) * scale);
            }
        }
    }
}

/// Outcome of a `build_or_update` call from the index orchestrator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbeddingBuildOutcome {
    /// Embeddings were built or already up-to-date.
    Ready,
    /// Skipped because the embeddings feature is not enabled or disabled by config.
    Skipped,
    /// The embedding engine (ONNX model) is not available.
    /// Carries the reason so the orchestrator can show a helpful message.
    ModelNotAvailable(String),
    /// Build failed with an error.
    Failed,
}

impl EmbeddingBuildOutcome {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Skipped => "skipped",
            Self::ModelNotAvailable(_) => "model-not-available",
            Self::Failed => "failed",
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::ModelNotAvailable(r) => Some(r.as_str()),
            _ => None,
        }
    }
}

/// Build or update the persistent embedding index for a project.
///
/// Called by the index orchestrator during `build-full` / `build` after the BM25
/// index is ready.  This is a *background-friendly* operation: it runs the ONNX
/// model incrementally (only chunks whose content hash changed) and persists
/// `embeddings.bin` (postcard) so subsequent `ctx_semantic_search` calls find a warm cache.
///
/// Returns [`EmbeddingBuildOutcome`] — the orchestrator uses this to set the
/// semantic component state without aborting the overall index build.
///
/// Feature-gated: when `embeddings` is not compiled in, this is a no-op that
/// returns `Skipped`.
pub fn build_or_update(root: &Path, bm25: &BM25Index) -> EmbeddingBuildOutcome {
    #[cfg(feature = "embeddings")]
    {
        // Respect the config gates so the orchestrator does not force-embed when
        // the user explicitly opted out.
        let cfg = crate::core::config::Config::load();
        if !cfg.search.dense_enabled {
            tracing::info!("[embedding_index] build_or_update skipped: search.dense_enabled=false");
            return EmbeddingBuildOutcome::Skipped;
        }
        let profile = crate::core::config::MemoryProfile::effective(&cfg);
        if !profile.embeddings_enabled() {
            tracing::info!(
                "[embedding_index] build_or_update skipped: memory_profile disables embeddings"
            );
            return EmbeddingBuildOutcome::Skipped;
        }

        // Bootstrap the model if it isn't on disk yet. `build_or_update` only
        // runs for an explicit build request (`index build` / `build-full` /
        // `build-semantic`), so a cold machine should download the model now
        // rather than dead-end. `is_available()` is just a file check, so the
        // earlier short-circuit on it meant the auto-download never started
        // (#545). `ensure_downloaded()` is pure network/file IO and never
        // initializes ORT, so the teardown-safety rationale for deferring the
        // `shared_engine()` load still holds: on download failure we return
        // without ever having touched the ONNX Runtime.
        let root_key = root.to_string_lossy().to_string();
        if !crate::core::embeddings::EmbeddingEngine::is_available() {
            tracing::info!(
                "[embedding_index] embedding model absent — downloading from HuggingFace"
            );
            // Download has no reliable total → indeterminate progress.
            crate::core::index_progress::report(
                &root_key,
                crate::core::index_progress::IndexComponent::Semantic,
                0,
                0,
            );
            if let Err(e) = crate::core::embeddings::EmbeddingEngine::ensure_downloaded() {
                let reason = format!("embedding model auto-download from HuggingFace failed: {e}");
                tracing::warn!("[embedding_index] build_or_update failed: {reason}");
                return EmbeddingBuildOutcome::ModelNotAvailable(reason);
            }
        }

        let engine = match crate::core::embeddings::shared_engine_result() {
            Ok(engine) => engine,
            Err(e) => {
                let reason = format!(
                    "embedding model files found but engine failed to load: {e}. Check with `lean-ctx embeddings status`"
                );
                tracing::warn!("[embedding_index] build_or_update failed: {reason}");
                return EmbeddingBuildOutcome::ModelNotAvailable(reason);
            }
        };

        let identity = engine.index_identity();
        let model_name = identity.as_str();
        let mut idx = EmbeddingIndex::load(root)
            .unwrap_or_else(|| EmbeddingIndex::new_with_model(engine.dimensions(), model_name));

        // Detect model / dimension changes → rebuild from scratch.
        if let Some((stored, current)) = idx.model_mismatch(model_name) {
            tracing::info!(
                "[embedding_index] model changed: {stored} → {current}. Re-building from scratch."
            );
            idx = EmbeddingIndex::new_with_model(engine.dimensions(), model_name);
        } else if idx.dimension_mismatch(engine.dimensions()) {
            tracing::info!(
                "[embedding_index] dimension mismatch: index={}d, engine={}d. Re-building.",
                idx.dimensions,
                engine.dimensions()
            );
            idx = EmbeddingIndex::new_with_model(engine.dimensions(), model_name);
        }

        // An explicit build also retries the files a search could only embed
        // from their stored snippets.
        let mut changed_files = idx.stale_files(bm25);
        changed_files.extend(idx.snippet_files(bm25));
        changed_files.sort();
        changed_files.dedup();

        if changed_files.is_empty() {
            tracing::info!(
                "[embedding_index] all {} chunks up-to-date, nothing to embed",
                bm25.chunks.len()
            );
            clear_partial_marker(root);
            return EmbeddingBuildOutcome::Ready;
        }

        let chunk_total = {
            let changed_set: std::collections::HashSet<&str> =
                changed_files.iter().map(String::as_str).collect();
            bm25.chunks
                .iter()
                .filter(|c| changed_set.contains(c.file_path.as_str()))
                .count() as u64
        };
        tracing::info!(
            "[embedding_index] checking {count} changed files ({total} chunks in index)",
            count = changed_files.len(),
            total = bm25.chunks.len()
        );

        let report = |done: usize| {
            crate::core::index_progress::report(
                &root_key,
                crate::core::index_progress::IndexComponent::Semantic,
                done as u64,
                chunk_total,
            );
        };
        report(0);

        // Periodic checkpoint: an interrupted build (CLI exit, editor
        // restart, memory abort) must not throw away hours of CPU work.
        let checkpoint = |idx: &EmbeddingIndex| {
            if let Err(e) = save_progress(idx, root, &bm25.chunks) {
                tracing::warn!("[embedding_index] checkpoint save failed: {e}");
            }
        };
        let pass = EmbedPass {
            root,
            bm25,
            force: false,
        }
        .run(
            &mut idx,
            &changed_files,
            &mut |texts| engine.embed_documents(texts),
            &mut |done| report(done),
            &mut |idx| checkpoint(idx),
        );
        let outcome = match pass {
            Ok(outcome) => outcome,
            Err(e) => {
                tracing::error!("[embedding_index] batch embed failed: {e}");
                // Keep what is done: the next build resumes from here.
                checkpoint(&idx);
                return EmbeddingBuildOutcome::Failed;
            }
        };

        if outcome.changed()
            && let Err(e) = save_progress(&idx, root, &bm25.chunks)
        {
            tracing::error!("[embedding_index] save failed: {e}");
            return EmbeddingBuildOutcome::Failed;
        }

        tracing::info!(
            "[embedding_index] {embedded} files embedded, {settled} unchanged ({total} chunks)",
            embedded = outcome.embedded.len(),
            settled = outcome.settled,
            total = bm25.chunks.len()
        );
        EmbeddingBuildOutcome::Ready
    }

    #[cfg(not(feature = "embeddings"))]
    {
        let _ = (root, bm25);
        EmbeddingBuildOutcome::Skipped
    }
}

/// Minimum time between checkpoint saves during a build.
#[cfg(feature = "embeddings")]
const EMBED_CHECKPOINT_INTERVAL: std::time::Duration = std::time::Duration::from_mins(1);

/// Embeddings computed but not yet merged into the index. Only whole files are
/// merged, so a persisted checkpoint never records a hash for a half-embedded
/// file and the next build re-embeds exactly the unfinished ones.
#[cfg(feature = "embeddings")]
struct EmbedCheckpoint {
    pending: Vec<(usize, Vec<f32>)>,
    ready_files: Vec<String>,
}

#[cfg(feature = "embeddings")]
impl EmbedCheckpoint {
    /// Merge every fully embedded file into `idx`. Returns whether anything changed.
    fn commit(
        &mut self,
        idx: &mut EmbeddingIndex,
        chunks: &[CodeChunk],
        file_hashes: &HashMap<String, String>,
    ) -> bool {
        if self.ready_files.is_empty() {
            return false;
        }
        let ready: std::collections::HashSet<&str> =
            self.ready_files.iter().map(String::as_str).collect();
        let (done, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|(i, _)| ready.contains(chunks[*i].file_path.as_str()));
        drop(ready);
        idx.update(chunks, &done, &self.ready_files, Some(file_hashes));
        self.pending = rest;
        self.ready_files.clear();
        true
    }
}

/// Current on-disk format version. Used for forward-compatibility checks.
/// v4: vectors of full chunk texts and `file_texts`; v3 held vectors of the
/// first ten lines and is dropped once.
const CURRENT_VERSION: u32 = 4;

impl EmbeddingIndex {
    pub fn new(dimensions: usize) -> Self {
        Self {
            version: CURRENT_VERSION,
            dimensions,
            model_id: None,
            entries: Vec::new(),
            file_hashes: HashMap::new(),
            file_texts: HashMap::new(),
            changed_here: HashSet::new(),
        }
    }

    /// Create a new index tagged with a specific model identity.
    pub fn new_with_model(dimensions: usize, model_id: &str) -> Self {
        Self {
            version: CURRENT_VERSION,
            dimensions,
            model_id: Some(model_id.to_string()),
            entries: Vec::new(),
            file_hashes: HashMap::new(),
            file_texts: HashMap::new(),
            changed_here: HashSet::new(),
        }
    }

    /// Check if the index was built with a different model than currently selected.
    /// Returns `Some((stored_model, current_model))` on mismatch, `None` if compatible.
    pub fn model_mismatch<'a>(&'a self, current_model: &'a str) -> Option<(&'a str, &'a str)> {
        match &self.model_id {
            Some(stored) if stored != current_model => Some((stored, current_model)),
            _ => None,
        }
    }

    /// Check if index dimensions are incompatible with the current engine.
    pub fn dimension_mismatch(&self, engine_dimensions: usize) -> bool {
        self.dimensions != engine_dimensions && !self.entries.is_empty()
    }

    /// Approximate heap memory used by this index in bytes.
    pub fn memory_usage_bytes(&self) -> usize {
        let entries_size: usize = self
            .entries
            .iter()
            .map(|e| {
                e.file_path.len()
                    + e.symbol_name.len()
                    + e.content_hash.len()
                    + e.quant.code.len()
                    + 4
                    + 48
            })
            .sum();
        let hashes_size: usize = self
            .file_hashes
            .iter()
            .map(|(k, v)| k.len() + v.len() + 32)
            .sum();
        let texts_size: usize = self
            .file_texts
            .iter()
            .map(|(k, v)| k.len() + v.text_hash.as_ref().map_or(0, String::len) + 48)
            .sum();
        entries_size + hashes_size + texts_size
    }

    /// Drops all in-memory data to free heap. Index can be re-loaded from disk.
    pub fn unload(&mut self) {
        let usage = self.memory_usage_bytes();
        self.entries = Vec::new();
        self.file_hashes = HashMap::new();
        self.file_texts = HashMap::new();
        self.changed_here = HashSet::new();
        tracing::info!(
            "[embeddings] unloaded index, freed ~{:.1}MB",
            usage as f64 / 1_048_576.0
        );
    }

    /// Load a previously saved index, or create a new empty one.
    pub fn load_or_new(root: &Path, dimensions: usize) -> Self {
        Self::load(root).unwrap_or_else(|| Self::new(dimensions))
    }

    /// Determine which files need re-embedding based on content hashes.
    ///
    /// When the index is empty (no prior embeddings), skips hash computation
    /// entirely by returning all unique file paths from chunks directly.
    pub fn files_needing_update(&self, chunks: &[CodeChunk]) -> Vec<String> {
        // Empty index: every file needs embedding — skip O(chunks) hash iteration.
        if self.file_hashes.is_empty() {
            let mut files: Vec<String> = chunks.iter().map(|c| c.file_path.clone()).collect();
            files.sort();
            files.dedup();
            return files;
        }

        let current_hashes = compute_file_hashes(chunks);

        let mut needs_update = Vec::new();
        for (file, hash) in &current_hashes {
            match self.file_hashes.get(file) {
                Some(old_hash) if old_hash == hash => {}
                _ => needs_update.push(file.clone()),
            }
        }

        for file in self.file_hashes.keys() {
            if !current_hashes.contains_key(file) {
                needs_update.push(file.clone());
            }
        }

        needs_update
    }

    /// Number of `chunks` a re-embed pass would have to embed right now — i.e.
    /// the chunks belonging to files flagged by [`Self::files_needing_update`].
    ///
    /// Used by the hybrid/dense cold-start guard (#512): on a server that came
    /// up before the on-disk index existed, the first query would otherwise embed
    /// the *entire* corpus inline under the request watchdog, producing a runaway
    /// the watchdog abandons but cannot cancel. Counting the pending chunks up
    /// front lets the caller fall back instead of starting that embed.
    pub fn pending_chunk_count(&self, chunks: &[CodeChunk]) -> usize {
        let changed = self.files_needing_update(chunks);
        if changed.is_empty() {
            return 0;
        }
        let changed: std::collections::HashSet<&str> = changed.iter().map(String::as_str).collect();
        chunks
            .iter()
            .filter(|c| changed.contains(c.file_path.as_str()))
            .count()
    }

    /// Files whose vectors are not those of `bm25`: the ones
    /// [`Self::files_needing_update`] names by their stored chunks, and those
    /// whose file state moved on since they were embedded — an edit below the
    /// stored snippet changes no chunk. Sorted.
    ///
    /// A file an incomplete `bm25` has no chunk of may just not have been
    /// reached by its build: it is not among them and keeps its vectors.
    pub fn stale_files(&self, bm25: &BM25Index) -> Vec<String> {
        let mut files = self.files_needing_update(&bm25.chunks);
        files.extend(self.indexed_files(bm25, |state, record| {
            record.is_none_or(|record| !record.is_of(state))
        }));
        if bm25.is_incomplete() {
            let reached: HashSet<&str> = bm25.chunks.iter().map(|c| c.file_path.as_str()).collect();
            files.retain(|file| reached.contains(file.as_str()));
        }
        files.sort();
        files.dedup();
        files
    }

    /// Files embedded from their stored snippets because the full text could
    /// not be used then.
    pub fn snippet_files(&self, bm25: &BM25Index) -> Vec<String> {
        self.indexed_files(bm25, |_, record| {
            record.is_some_and(|record| record.text_hash.is_none())
        })
    }

    /// Project files with chunks in `bm25` that `wanted` picks. Provider and
    /// vault sources have no file state and are not among them.
    fn indexed_files(
        &self,
        bm25: &BM25Index,
        wanted: impl Fn(&IndexedFileState, Option<&FileText>) -> bool,
    ) -> Vec<String> {
        let with_chunks: std::collections::HashSet<&str> =
            bm25.chunks.iter().map(|c| c.file_path.as_str()).collect();
        with_chunks
            .into_iter()
            .filter(|file| {
                bm25.files
                    .get(*file)
                    .is_some_and(|state| wanted(state, self.file_texts.get(*file)))
            })
            .map(str::to_owned)
            .collect()
    }

    /// Update the index with new embeddings for changed files.
    /// Preserves existing embeddings for unchanged files.
    ///
    /// `precomputed_hashes` can be passed to avoid re-computing file hashes
    /// when the caller already has them (e.g. from `files_needing_update`).
    /// When `None`, hashes are computed from `chunks`.
    pub fn update(
        &mut self,
        chunks: &[CodeChunk],
        new_embeddings: &[(usize, Vec<f32>)],
        changed_files: &[String],
        precomputed_hashes: Option<&HashMap<String, String>>,
    ) {
        let changed: std::collections::HashSet<&str> =
            changed_files.iter().map(String::as_str).collect();
        self.entries
            .retain(|e| !changed.contains(e.file_path.as_str()));

        for file in changed_files {
            self.file_hashes.remove(file);
            self.file_texts.remove(file);
            self.changed_here.insert(file.clone());
        }

        let computed;
        let current_hashes = if let Some(hashes) = precomputed_hashes {
            hashes
        } else {
            computed = compute_file_hashes(chunks);
            &computed
        };
        for file in changed_files {
            if let Some(hash) = current_hashes.get(file) {
                self.file_hashes.insert(file.clone(), hash.clone());
            }
        }

        for &(chunk_idx, ref embedding) in new_embeddings {
            if let Some(chunk) = chunks.get(chunk_idx) {
                let content_hash = hash_content(&chunk.content);
                self.entries.push(EmbeddingEntry {
                    file_path: chunk.file_path.clone(),
                    symbol_name: chunk.symbol_name.clone(),
                    start_line: chunk.start_line,
                    end_line: chunk.end_line,
                    quant: embedding_quant::quantize(embedding),
                    content_hash,
                });
            }
        }
    }

    /// Drops the vectors and file hashes of every source starting with one
    /// of `prefixes` or equal to one of `sources`: the chunks they were
    /// embedded from left the BM25 index (a pruned external source, a page
    /// withdrawn or dropped from a vault replica), so their vectors must not
    /// outlive them. Returns the number of vectors dropped.
    pub fn remove_sources(
        &mut self,
        prefixes: &[&str],
        sources: &std::collections::HashSet<&str>,
    ) -> usize {
        let gone =
            |path: &str| sources.contains(path) || prefixes.iter().any(|p| path.starts_with(p));
        let before = self.entries.len();
        self.entries.retain(|e| !gone(&e.file_path));
        self.file_hashes.retain(|path, _| !gone(path));
        self.file_texts.retain(|path, _| !gone(path));
        before - self.entries.len()
    }

    /// Whether an embedding exists for every chunk, keyed like
    /// [`Self::get_aligned_flat`] by `(path, start, end)` but without building
    /// the vector matrix.
    pub fn covers(&self, chunks: &[CodeChunk]) -> bool {
        self.covered(chunks) == chunks.len()
    }

    /// How many of `chunks` have an embedding.
    fn covered(&self, chunks: &[CodeChunk]) -> usize {
        let keys: std::collections::HashSet<(&str, usize, usize)> = self
            .entries
            .iter()
            .map(|e| (e.file_path.as_str(), e.start_line, e.end_line))
            .collect();
        chunks
            .iter()
            .filter(|c| keys.contains(&(c.file_path.as_str(), c.start_line, c.end_line)))
            .count()
    }

    /// Get all embeddings in chunk order (aligned with BM25Index.chunks) as a
    /// single contiguous [`FlatEmbeddings`] allocation. Returns None if the index
    /// doesn't cover all chunks.
    ///
    /// The flat layout (_n_vectors × _dim_ in row-major order) gives sequential
    /// memory access during dot-product scoring — one dereference instead of the
    /// two-level indirection of `Arc<[Vec<f32>]>`.
    pub fn get_aligned_flat(&self, chunks: &[CodeChunk]) -> Option<FlatEmbeddings> {
        let dim = self.dimensions;
        let mut map: HashMap<(&str, usize, usize), &EmbeddingEntry> =
            HashMap::with_capacity(self.entries.len());
        for e in &self.entries {
            map.insert((e.file_path.as_str(), e.start_line, e.end_line), e);
        }

        let n = chunks.len();
        let mut data = Vec::with_capacity(n * dim);
        for chunk in chunks {
            let entry = map.get(&(chunk.file_path.as_str(), chunk.start_line, chunk.end_line))?;
            entry.write_into_flat(&mut data);
        }
        Some(FlatEmbeddings {
            data: Arc::from(data),
            dim,
        })
    }

    pub fn coverage(&self, total_chunks: usize) -> f64 {
        if total_chunks == 0 {
            return 0.0;
        }
        // Vectors of files an incomplete index did not reach come on top.
        (self.entries.len() as f64 / total_chunks as f64).min(1.0)
    }

    /// Store the files changed in this copy. Whatever another writer stored
    /// for other files since this copy was loaded stays; for the same file
    /// the last save wins.
    pub fn save(&self, root: &Path) -> std::io::Result<()> {
        self.save_merged(root).map(drop)
    }

    /// [`Self::save`], returning what was stored when it is not this copy.
    fn save_merged(&self, root: &Path) -> std::io::Result<Option<Self>> {
        let _write = super::bm25_index::persist_lock(root)?;
        let merged = Self::load(root)
            .filter(|stored| {
                // Vectors of another model or size are replaced as a whole.
                stored.dimensions == self.dimensions
                    && (stored.model_id == self.model_id || stored.model_id.is_none())
            })
            .map(|stored| self.merged_into(stored));
        merged.as_ref().unwrap_or(self).write(root)?;
        Ok(merged)
    }

    /// `stored` with the files changed here as they are here.
    fn merged_into(&self, mut stored: Self) -> Self {
        let changed = |file: &String| self.changed_here.contains(file);
        stored.model_id.clone_from(&self.model_id);
        stored.entries.retain(|e| !changed(&e.file_path));
        stored.file_hashes.retain(|file, _| !changed(file));
        stored.file_texts.retain(|file, _| !changed(file));
        stored.entries.extend(
            self.entries
                .iter()
                .filter(|e| changed(&e.file_path))
                .cloned(),
        );
        for file in &self.changed_here {
            if let Some(hash) = self.file_hashes.get(file) {
                stored.file_hashes.insert(file.clone(), hash.clone());
            }
            if let Some(text) = self.file_texts.get(file) {
                stored.file_texts.insert(file.clone(), text.clone());
            }
        }
        stored
    }

    /// Replace the stored index by this one; call under `persist_lock`.
    fn write(&self, root: &Path) -> std::io::Result<()> {
        let dir = index_dir(root);
        std::fs::create_dir_all(&dir)?;
        // Binary (postcard) — compact, fast, deterministic.
        let data = postcard::to_allocvec(self).map_err(std::io::Error::other)?;
        // `load` deletes an undecodable index; a torn write would force a
        // full re-embed instead of costing nothing.
        crate::core::atomic_fs::try_atomic_write(&dir.join("embeddings.bin"), &data, None)?;
        Ok(())
    }

    pub fn load(root: &Path) -> Option<Self> {
        let bin_path = index_dir(root).join("embeddings.bin");
        let data = std::fs::read(&bin_path).ok()?;
        // The version is the first field of every layout: read it alone, an
        // older layout does not decode as the current struct.
        let version = postcard::take_from_bytes::<u32>(&data).map(|(version, _)| version);
        if let Ok(version) = version
            && version != CURRENT_VERSION
        {
            // A stale schema (older/newer bin layout) must not be trusted —
            // postcard can silently mis-decode a changed struct. Drop it and
            // rebuild rather than serving garbage vectors.
            tracing::warn!(
                "[embeddings] index format v{version} != current v{CURRENT_VERSION} — \
                 removing and rebuilding from scratch"
            );
            let _ = std::fs::remove_file(&bin_path);
            return None;
        }
        if let Ok(index) = postcard::from_bytes::<Self>(&data) {
            return Some(index);
        }
        tracing::warn!(
            "[embeddings] corrupt embeddings.bin — removing and will rebuild from scratch"
        );
        let _ = std::fs::remove_file(&bin_path);
        None
    }
}

fn index_dir(root: &Path) -> PathBuf {
    crate::core::index_namespace::vectors_dir(root)
}

/// Written next to `embeddings.bin` while it holds an interrupted build's
/// checkpoint: `<embedded chunks> <total chunks>`. Removed by the final save.
fn partial_marker_path(root: &Path) -> PathBuf {
    index_dir(root).join("embeddings.partial")
}

/// `(embedded, total)` chunks when the persisted index is an incomplete
/// checkpoint that `lean-ctx index build-semantic` would resume.
pub fn partial_progress(root: &Path) -> Option<(u64, u64)> {
    let text = std::fs::read_to_string(partial_marker_path(root)).ok()?;
    let mut parts = text.split_whitespace().map(str::parse::<u64>);
    match (parts.next(), parts.next()) {
        (Some(Ok(done)), Some(Ok(total))) => Some((done, total)),
        _ => None,
    }
}

/// Drops the persisted vectors of sources whose chunks just left the BM25
/// index of `root` ([`EmbeddingIndex::remove_sources`]). Nothing to do
/// without a persisted index; skipped under memory pressure (loading the
/// vectors costs their size): a vector without a chunk is never served
/// (`get_aligned_flat` aligns by chunk) and the next embedding pass drops it
/// (`files_needing_update` flags a source no chunk has).
pub fn prune_persisted(
    root: &Path,
    prefixes: &[&str],
    sources: &std::collections::HashSet<&str>,
) -> usize {
    if prefixes.is_empty() && sources.is_empty() {
        return 0;
    }
    if !index_dir(root).join("embeddings.bin").exists() {
        return 0;
    }
    if crate::core::memory_guard::abort_requested()
        || crate::core::memory_guard::is_under_pressure()
    {
        tracing::info!("[embeddings] vector prune deferred: memory pressure");
        return 0;
    }
    let _write = match super::bm25_index::persist_lock(root) {
        Ok(write) => write,
        Err(e) => {
            tracing::warn!("[embeddings] vector prune skipped: {e}");
            return 0;
        }
    };
    let Some(mut idx) = EmbeddingIndex::load(root) else {
        return 0;
    };
    let hashes = idx.file_hashes.len();
    let removed = idx.remove_sources(prefixes, sources);
    if (removed > 0 || idx.file_hashes.len() != hashes) && idx.write(root).is_err() {
        tracing::warn!("[embeddings] save after vector prune failed");
    }
    removed
}

/// Drop the partial marker once a caller has persisted a fully covering index.
pub fn clear_partial_marker(root: &Path) {
    let _ = std::fs::remove_file(partial_marker_path(root));
}

/// Persist `idx` as a resumable checkpoint (`done < total`) or as the finished
/// index, keeping the partial marker in step with what is on disk: `done`
/// counts the chunks of `chunks` that have a stored vector.
#[cfg(feature = "embeddings")]
fn save_progress(idx: &EmbeddingIndex, root: &Path, chunks: &[CodeChunk]) -> std::io::Result<()> {
    // Held across both files, so the marker describes the index beside it.
    let _write = super::bm25_index::persist_lock(root)?;
    let merged = idx.save_merged(root)?;
    let done = merged.as_ref().unwrap_or(idx).covered(chunks);
    let marker = partial_marker_path(root);
    if done < chunks.len() {
        let body = format!("{done} {}\n", chunks.len());
        crate::core::atomic_fs::try_atomic_write(&marker, body.as_bytes(), None)?;
    } else {
        match std::fs::remove_file(&marker) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

fn hash_content(content: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(content.as_bytes());
    crate::core::agent_identity::hex_encode(&hasher.finalize())
}

fn compute_file_hashes(chunks: &[CodeChunk]) -> HashMap<String, String> {
    let mut by_file: HashMap<&str, Vec<&CodeChunk>> = HashMap::new();
    for chunk in chunks {
        by_file
            .entry(chunk.file_path.as_str())
            .or_default()
            .push(chunk);
    }

    let mut out: HashMap<String, String> = HashMap::with_capacity(by_file.len());
    for (file, mut file_chunks) in by_file {
        file_chunks.sort_by(|a, b| {
            (a.start_line, a.end_line, a.symbol_name.as_str()).cmp(&(
                b.start_line,
                b.end_line,
                b.symbol_name.as_str(),
            ))
        });

        let mut hasher = Md5::new();
        hasher.update(file.as_bytes());
        for c in file_chunks {
            hasher.update(c.start_line.to_le_bytes());
            hasher.update(c.end_line.to_le_bytes());
            hasher.update(c.symbol_name.as_bytes());
            hasher.update([kind_tag(&c.kind)]);
            hasher.update(c.content.as_bytes());
        }
        out.insert(
            file.to_string(),
            crate::core::agent_identity::hex_encode(&hasher.finalize()),
        );
    }
    out
}

fn kind_tag(kind: &super::bm25_index::ChunkKind) -> u8 {
    use super::bm25_index::ChunkKind;
    match kind {
        ChunkKind::Function => 1,
        ChunkKind::Struct => 2,
        ChunkKind::Impl => 3,
        ChunkKind::Module => 4,
        ChunkKind::Class => 5,
        ChunkKind::Method => 6,
        ChunkKind::Other => 7,
        ChunkKind::Issue => 8,
        ChunkKind::PullRequest => 9,
        ChunkKind::WikiPage => 10,
        ChunkKind::DbSchema => 11,
        ChunkKind::ApiEndpoint => 12,
        ChunkKind::Ticket => 13,
        ChunkKind::ExternalOther => 14,
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::core::bm25_index::{ChunkKind, CodeChunk};

    fn make_chunk(file: &str, name: &str, content: &str, start: usize, end: usize) -> CodeChunk {
        CodeChunk {
            input_origin: None,
            file_path: file.to_string(),
            symbol_name: name.to_string(),
            kind: ChunkKind::Function,
            start_line: start,
            end_line: end,
            content: content.to_string(),
            tokens: vec![name.to_string()],
            token_count: 1,
        }
    }

    fn dummy_embedding(dim: usize) -> Vec<f32> {
        vec![0.1; dim]
    }

    #[test]
    fn new_index_is_empty() {
        let idx = EmbeddingIndex::new(384);
        assert!(idx.entries.is_empty());
        assert!(idx.file_hashes.is_empty());
        assert_eq!(idx.dimensions, 384);
    }

    #[test]
    fn covers_requires_an_entry_for_every_chunk() {
        let chunks = vec![
            make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3),
            make_chunk("b.rs", "fn_b", "fn b() {}", 1, 3),
        ];
        let mut idx = EmbeddingIndex::new(4);
        assert!(!idx.covers(&chunks));
        idx.update(&chunks, &[(0, dummy_embedding(4))], &["a.rs".into()], None);
        assert!(!idx.covers(&chunks));
        idx.update(&chunks, &[(1, dummy_embedding(4))], &["b.rs".into()], None);
        assert!(idx.covers(&chunks));
        assert_eq!(idx.covers(&chunks), idx.get_aligned_flat(&chunks).is_some());
    }

    #[test]
    fn files_needing_update_all_new() {
        let idx = EmbeddingIndex::new(384);
        let chunks = vec![
            make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3),
            make_chunk("b.rs", "fn_b", "fn b() {}", 1, 3),
        ];
        let needs = idx.files_needing_update(&chunks);
        assert_eq!(needs.len(), 2);
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn checkpoint_commits_only_fully_embedded_files() {
        let chunks = vec![
            make_chunk("a.rs", "fn_a1", "fn a1() {}", 1, 3),
            make_chunk("b.rs", "fn_b", "fn b() {}", 1, 3),
            make_chunk("a.rs", "fn_a2", "fn a2() {}", 5, 7),
        ];
        let hashes = compute_file_hashes(&chunks);
        let mut idx = EmbeddingIndex::new(384);
        // a.rs has one of its two chunks embedded; b.rs is complete.
        let mut checkpoint = EmbedCheckpoint {
            pending: vec![(0, dummy_embedding(384)), (1, dummy_embedding(384))],
            ready_files: vec!["b.rs".to_string()],
        };

        assert!(checkpoint.commit(&mut idx, &chunks, &hashes));
        assert_eq!(idx.entries.len(), 1);
        assert_eq!(idx.entries[0].file_path, "b.rs");
        assert_eq!(
            checkpoint.pending.len(),
            1,
            "a.rs chunk waits for its sibling"
        );
        assert!(
            checkpoint.ready_files.is_empty(),
            "{:?}",
            checkpoint.ready_files
        );
        // The half-embedded file gets no hash, so a resumed build re-embeds it.
        assert_eq!(idx.files_needing_update(&chunks), vec!["a.rs".to_string()]);
        assert!(!checkpoint.commit(&mut idx, &chunks, &hashes));

        checkpoint.pending.push((2, dummy_embedding(384)));
        checkpoint.ready_files.push("a.rs".to_string());
        assert!(checkpoint.commit(&mut idx, &chunks, &hashes));
        assert_eq!(idx.entries.len(), 3);
        {
            let found = &idx.files_needing_update(&chunks);
            assert!(found.is_empty(), "{found:?}");
        }
        assert!(idx.get_aligned_flat(&chunks).is_some());
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn checkpoint_marker_tracks_partial_and_clears_on_completion() {
        let _lock = crate::core::data_dir::test_env_lock();
        let data_dir = tempfile::tempdir().unwrap();
        crate::test_env::set_var("LEAN_CTX_DATA_DIR", data_dir.path());
        let project_dir = tempfile::tempdir().unwrap();
        let root = project_dir.path();

        let chunks = vec![
            make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3),
            make_chunk("b.rs", "fn_b", "fn b() {}", 1, 3),
        ];
        let mut idx = EmbeddingIndex::new(3);
        idx.update(&chunks, &[(0, vec![1.0, 0.0, 0.0])], &["a.rs".into()], None);
        save_progress(&idx, root, &chunks).unwrap();
        assert_eq!(partial_progress(root), Some((1, 2)));
        // The checkpoint itself is a loadable index that resumes at b.rs.
        let resumed = EmbeddingIndex::load(root).unwrap();
        assert_eq!(
            resumed.files_needing_update(&chunks),
            vec!["b.rs".to_string()]
        );

        idx.update(&chunks, &[(1, vec![0.0, 1.0, 0.0])], &["b.rs".into()], None);
        save_progress(&idx, root, &chunks).unwrap();
        assert_eq!(partial_progress(root), None);

        crate::test_env::remove_var("LEAN_CTX_DATA_DIR");
    }

    #[test]
    fn files_needing_update_unchanged() {
        let mut idx = EmbeddingIndex::new(384);
        let chunks = vec![make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3)];

        idx.update(
            &chunks,
            &[(0, dummy_embedding(384))],
            &["a.rs".to_string()],
            None,
        );

        let needs = idx.files_needing_update(&chunks);
        assert!(needs.is_empty(), "unchanged file should not need update");
    }

    #[test]
    fn files_needing_update_changed_content() {
        let mut idx = EmbeddingIndex::new(384);
        let chunks_v1 = vec![make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3)];
        idx.update(
            &chunks_v1,
            &[(0, dummy_embedding(384))],
            &["a.rs".to_string()],
            None,
        );

        let chunks_v2 = vec![make_chunk("a.rs", "fn_a", "fn a() { modified }", 1, 3)];
        let needs = idx.files_needing_update(&chunks_v2);
        assert!(
            needs.contains(&"a.rs".to_string()),
            "changed file should need update"
        );
    }

    #[test]
    fn files_needing_update_detects_change_in_later_chunk() {
        let mut idx = EmbeddingIndex::new(3);
        let chunks_v1 = vec![
            make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3),
            make_chunk("a.rs", "fn_b", "fn b() {}", 10, 12),
        ];
        idx.update(
            &chunks_v1,
            &[(0, vec![0.1, 0.1, 0.1]), (1, vec![0.2, 0.2, 0.2])],
            &["a.rs".to_string()],
            None,
        );

        let chunks_v2 = vec![
            make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3),
            make_chunk("a.rs", "fn_b", "fn b() { changed }", 10, 12),
        ];
        let needs = idx.files_needing_update(&chunks_v2);
        assert!(
            needs.contains(&"a.rs".to_string()),
            "changing a later chunk should trigger re-embedding"
        );
    }

    #[test]
    fn files_needing_update_deleted_file() {
        let mut idx = EmbeddingIndex::new(384);
        let chunks = vec![
            make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3),
            make_chunk("b.rs", "fn_b", "fn b() {}", 1, 3),
        ];
        idx.update(
            &chunks,
            &[(0, dummy_embedding(384)), (1, dummy_embedding(384))],
            &["a.rs".to_string(), "b.rs".to_string()],
            None,
        );

        let chunks_after = vec![make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3)];
        let needs = idx.files_needing_update(&chunks_after);
        assert!(
            needs.contains(&"b.rs".to_string()),
            "deleted file should trigger update"
        );
    }

    #[test]
    fn pending_chunk_count_cold_start_counts_every_chunk() {
        let idx = EmbeddingIndex::new(384);
        let chunks = vec![
            make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3),
            make_chunk("a.rs", "fn_b", "fn b() {}", 10, 12),
            make_chunk("b.rs", "fn_c", "fn c() {}", 1, 3),
        ];
        assert_eq!(
            idx.pending_chunk_count(&chunks),
            3,
            "an empty index must report every chunk as pending (cold start)"
        );
    }

    #[test]
    fn pending_chunk_count_zero_when_fully_embedded() {
        let mut idx = EmbeddingIndex::new(384);
        let chunks = vec![
            make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3),
            make_chunk("b.rs", "fn_b", "fn b() {}", 1, 3),
        ];
        idx.update(
            &chunks,
            &[(0, dummy_embedding(384)), (1, dummy_embedding(384))],
            &["a.rs".to_string(), "b.rs".to_string()],
            None,
        );
        assert_eq!(
            idx.pending_chunk_count(&chunks),
            0,
            "a fully-embedded index has no pending chunks (warm path stays inline)"
        );
    }

    #[test]
    fn pending_chunk_count_only_counts_changed_files_chunks() {
        let mut idx = EmbeddingIndex::new(384);
        let chunks_v1 = vec![
            make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3),
            make_chunk("a.rs", "fn_b", "fn b() {}", 10, 12),
            make_chunk("b.rs", "fn_c", "fn c() {}", 1, 3),
        ];
        idx.update(
            &chunks_v1,
            &[
                (0, dummy_embedding(384)),
                (1, dummy_embedding(384)),
                (2, dummy_embedding(384)),
            ],
            &["a.rs".to_string(), "b.rs".to_string()],
            None,
        );

        // Only b.rs changed → its single chunk is pending, a.rs's two are not.
        let chunks_v2 = vec![
            make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3),
            make_chunk("a.rs", "fn_b", "fn b() {}", 10, 12),
            make_chunk("b.rs", "fn_c", "fn c() { changed }", 1, 3),
        ];
        assert_eq!(
            idx.pending_chunk_count(&chunks_v2),
            1,
            "incremental update must only count the changed file's chunks"
        );
    }

    #[test]
    fn update_preserves_unchanged() {
        let mut idx = EmbeddingIndex::new(384);
        let chunks = vec![
            make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3),
            make_chunk("b.rs", "fn_b", "fn b() {}", 1, 3),
        ];
        idx.update(
            &chunks,
            &[(0, dummy_embedding(384)), (1, dummy_embedding(384))],
            &["a.rs".to_string(), "b.rs".to_string()],
            None,
        );
        assert_eq!(idx.entries.len(), 2);

        idx.update(&chunks, &[(0, vec![0.5; 384])], &["a.rs".to_string()], None);
        assert_eq!(idx.entries.len(), 2);

        let b_entry = idx.entries.iter().find(|e| e.file_path == "b.rs").unwrap();
        let b_embed = b_entry.quant.dequantize();
        assert!(
            (b_embed[0] - 0.1).abs() < 1e-6,
            "b.rs embedding should be preserved"
        );
    }

    #[test]
    fn get_aligned_flat_ok() {
        let mut idx = EmbeddingIndex::new(2);
        let chunks = vec![
            make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3),
            make_chunk("b.rs", "fn_b", "fn b() {}", 1, 3),
        ];
        idx.update(
            &chunks,
            &[(0, vec![1.0, 0.0]), (1, vec![0.0, 1.0])],
            &["a.rs".to_string(), "b.rs".to_string()],
            None,
        );

        let flat = idx.get_aligned_flat(&chunks).unwrap();
        assert_eq!(flat.n_vectors(), 2);
        assert_eq!(flat.dim, 2);
        assert!((flat.get(0)[0] - 1.0).abs() < 1e-6);
        assert!((flat.get(1)[1] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn get_aligned_flat_missing() {
        let idx = EmbeddingIndex::new(384);
        let chunks = vec![make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3)];
        assert!(idx.get_aligned_flat(&chunks).is_none());
    }

    #[test]
    fn coverage_calculation() {
        let mut idx = EmbeddingIndex::new(384);
        assert!((idx.coverage(10) - 0.0).abs() < 1e-6);

        let chunks = vec![make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3)];
        idx.update(
            &chunks,
            &[(0, dummy_embedding(384))],
            &["a.rs".to_string()],
            None,
        );
        assert!((idx.coverage(2) - 0.5).abs() < 1e-6);
        assert!((idx.coverage(1) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn save_and_load_roundtrip() {
        let _lock = crate::core::data_dir::test_env_lock();
        let data_dir = tempfile::tempdir().unwrap();
        crate::test_env::set_var("LEAN_CTX_DATA_DIR", data_dir.path());

        let project_dir = tempfile::tempdir().unwrap();

        let mut idx = EmbeddingIndex::new(3);
        let chunks = vec![make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3)];
        idx.update(
            &chunks,
            &[(0, vec![1.0, 2.0, 3.0])],
            &["a.rs".to_string()],
            None,
        );
        idx.save(project_dir.path()).unwrap();

        let loaded = EmbeddingIndex::load(project_dir.path()).unwrap();
        assert_eq!(loaded.dimensions, 3);
        assert_eq!(loaded.entries.len(), 1);
        // int8-quantized round-trip: within one quantization step of the original.
        let recon = loaded.entries[0].quant.dequantize();
        assert!((recon[0] - 1.0).abs() < 0.02);
        assert!((recon[1] - 2.0).abs() < 0.02);
        assert!((recon[2] - 3.0).abs() < 0.02);

        crate::test_env::remove_var("LEAN_CTX_DATA_DIR");
    }

    /// Two loaded copies and a prune in between: each save adds its own files
    /// and brings nothing back.
    #[test]
    fn a_save_keeps_what_others_stored_meanwhile() {
        let _data = crate::core::data_dir::isolated_data_dir();
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let chunks: Vec<_> = ["a.rs", "b.rs", "c.rs", "issue://1"]
            .map(|file| make_chunk(file, "f", "fn f() {}", 1, 3))
            .into();
        let add = |idx: &mut EmbeddingIndex, nth: usize, value: f32| {
            let file = chunks[nth].file_path.clone();
            idx.update(&chunks, &[(nth, vec![value; 3])], &[file], None);
        };
        let mut first = EmbeddingIndex::new_with_model(3, "m");
        add(&mut first, 0, 1.0);
        add(&mut first, 3, 1.0);
        first.save(root).unwrap();

        let mut slow = EmbeddingIndex::load(root).unwrap();
        let mut fast = EmbeddingIndex::load(root).unwrap();
        add(&mut fast, 0, 2.0);
        add(&mut fast, 1, 2.0);
        fast.save(root).unwrap();
        assert_eq!(prune_persisted(root, &["issue://"], &HashSet::new()), 1);
        add(&mut slow, 2, 3.0);
        slow.save(root).unwrap();

        let stored = EmbeddingIndex::load(root).unwrap();
        assert!(stored.covers(&chunks[..3]));
        assert_eq!(stored.entries.len(), 3, "the pruned source stays gone");
        let vector = &stored.get_aligned_flat(&chunks[..1]).unwrap().data;
        assert!((vector[0] - 2.0).abs() < 0.05, "the newer vector stays");

        let mut other = EmbeddingIndex::new_with_model(3, "other");
        add(&mut other, 1, 1.0);
        other.save(root).unwrap();
        assert_eq!(EmbeddingIndex::load(root).unwrap().entries.len(), 1);
    }

    /// An index of the previous format (vectors of the first ten lines) is
    /// dropped by its version, and the rebuilt one is kept.
    #[test]
    fn an_index_of_the_previous_format_is_dropped_once() {
        /// The v3 layout, field by field.
        #[derive(Serialize)]
        struct V3 {
            version: u32,
            dimensions: usize,
            model_id: Option<String>,
            entries: Vec<EmbeddingEntry>,
            file_hashes: HashMap<String, String>,
        }
        let _data = crate::core::data_dir::isolated_data_dir();
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let chunks = vec![make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3)];
        let mut idx = EmbeddingIndex::new(3);
        idx.update(&chunks, &[(0, vec![1.0, 2.0, 3.0])], &["a.rs".into()], None);

        let v3 = V3 {
            version: 3,
            dimensions: 3,
            model_id: None,
            entries: idx.entries.clone(),
            file_hashes: idx.file_hashes.clone(),
        };
        let bin = index_dir(root).join("embeddings.bin");
        std::fs::create_dir_all(index_dir(root)).unwrap();
        std::fs::write(&bin, postcard::to_allocvec(&v3).unwrap()).unwrap();
        assert!(EmbeddingIndex::load(root).is_none());
        assert!(!bin.exists());

        idx.save(root).unwrap();
        for _ in 0..2 {
            let loaded = EmbeddingIndex::load(root).expect("current format");
            assert!(loaded.covers(&chunks));
        }
    }

    #[test]
    fn new_with_model_sets_model_id() {
        let idx = EmbeddingIndex::new_with_model(768, "jina-code-v2");
        assert_eq!(idx.model_id, Some("jina-code-v2".to_string()));
        assert_eq!(idx.dimensions, 768);
    }

    #[test]
    fn model_mismatch_detection() {
        let idx = EmbeddingIndex::new_with_model(768, "all-MiniLM-L6-v2");
        assert!(idx.model_mismatch("all-MiniLM-L6-v2").is_none());
        assert!(idx.model_mismatch("jina-code-v2").is_some());

        let (stored, current) = idx.model_mismatch("jina-code-v2").unwrap();
        assert_eq!(stored, "all-MiniLM-L6-v2");
        assert_eq!(current, "jina-code-v2");
    }

    #[test]
    fn model_mismatch_none_when_no_model_id() {
        let idx = EmbeddingIndex::new(384);
        assert!(idx.model_mismatch("anything").is_none());
    }

    #[test]
    fn dimension_mismatch_detection() {
        let mut idx = EmbeddingIndex::new(384);
        assert!(!idx.dimension_mismatch(384));
        assert!(!idx.dimension_mismatch(768)); // no entries = no mismatch

        let chunks = vec![make_chunk("a.rs", "fn_a", "fn a() {}", 1, 3)];
        idx.update(
            &chunks,
            &[(0, dummy_embedding(384))],
            &["a.rs".to_string()],
            None,
        );
        assert!(!idx.dimension_mismatch(384));
        assert!(idx.dimension_mismatch(768));
    }
}
