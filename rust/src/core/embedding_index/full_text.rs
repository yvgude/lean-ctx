// SPDX-License-Identifier: Apache-2.0
//! Embedding input: the full text of a chunk, not the stored snippet.
//!
//! The BM25 index keeps only the first lines of a chunk (#790: whole bodies
//! made index builds and resident indexes spike). The embedding pass therefore
//! reads the source again, one file at a time, chunks it the same way and
//! embeds the full bodies; they are dropped with the batch they belong to.
//!
//! The re-read goes through the admitted reader (path jail, no-follow open,
//! project policy, gateway admission), and it only counts when the file still
//! is the one the BM25 index describes: same size and mtime before and after
//! the read, same chunks, stored text a prefix of the new body. Otherwise the
//! whole file is embedded from its stored snippets and recorded as such
//! ([`FileText::text_hash`] `None`); it is embedded again as soon as the BM25
//! index describes a newer state, and retried by every explicit build.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;

use super::{
    EMBED_CHECKPOINT_INTERVAL, EmbedCheckpoint, EmbeddingIndex, FileText, compute_file_hashes,
    hash_content,
};
use crate::core::bm25_index::{BM25Index, IndexedFileState};
use crate::core::context_admission::stores::StoreAdmission;

const TOOL: &str = "ctx_semantic_search";
/// Texts handed to the model at once; small enough for a determinate progress.
const BATCH_TEXTS: usize = 32;
/// Bytes of chunk text held for one batch.
const BATCH_BYTES: usize = 1 << 20;
/// Touched files one search re-reads to recognise unchanged text; the rest
/// waits for the next one.
const MAX_SETTLED_PER_CALL: usize = 1000;

/// What one [`EmbedPass`] did.
#[derive(Debug, Default)]
pub struct PassOutcome {
    /// Files whose vectors were replaced or removed, sorted like the input.
    pub embedded: Vec<String>,
    /// Files whose text had not changed: only the recorded state moved on.
    pub settled: usize,
}

impl PassOutcome {
    /// Whether the index differs from the persisted one.
    pub fn changed(&self) -> bool {
        self.settled > 0 || !self.embedded.is_empty()
    }
}

/// One run that brings the vectors of some files up to date.
pub struct EmbedPass<'a> {
    pub root: &'a Path,
    pub bm25: &'a BM25Index,
    /// Embed even files whose text did not change.
    pub force: bool,
}

impl EmbedPass<'_> {
    /// Embed every chunk of `files` with `embed` and merge whole files into
    /// `idx`. `progress` gets the number of chunks done; `checkpoint` gets the
    /// index at most once per `EMBED_CHECKPOINT_INTERVAL`. After an error
    /// `idx` holds every file finished before it.
    pub fn run(
        &self,
        idx: &mut EmbeddingIndex,
        files: &[String],
        embed: &mut dyn FnMut(&[&str]) -> anyhow::Result<Vec<Vec<f32>>>,
        progress: &mut dyn FnMut(usize),
        checkpoint: &mut dyn FnMut(&EmbeddingIndex),
    ) -> anyhow::Result<PassOutcome> {
        let texts = FullTexts::new(self.root, self.bm25);
        let mut merge = Merge {
            chunks: &self.bm25.chunks,
            file_hashes: compute_file_hashes(&self.bm25.chunks),
            finished: EmbedCheckpoint {
                pending: Vec::new(),
                ready_files: Vec::new(),
            },
            records: HashMap::new(),
        };
        let mut by_file: HashMap<&str, Vec<usize>> =
            files.iter().map(|f| (f.as_str(), Vec::new())).collect();
        for (i, chunk) in self.bm25.chunks.iter().enumerate() {
            if let Some(indices) = by_file.get_mut(chunk.file_path.as_str()) {
                indices.push(i);
            }
        }

        let mut outcome = PassOutcome::default();
        let mut from_snippet = 0usize;
        let mut done = 0usize;
        let mut batch: Vec<(usize, Cow<'_, str>)> = Vec::new();
        let mut batch_bytes = 0usize;
        // Files whose last chunk is in `batch`: finished once it is embedded.
        let mut batch_files: Vec<String> = Vec::new();
        let mut last_save = std::time::Instant::now();

        for file in files {
            if stop_requested() {
                merge.commit(idx);
                anyhow::bail!("embedding cancelled after {done} chunks");
            }
            let indices = by_file.remove(file.as_str()).unwrap_or_default();
            if indices.is_empty() {
                // No chunk left (deleted, or no longer indexed): drop its vectors.
                merge.finished.ready_files.push(file.clone());
                outcome.embedded.push(file.clone());
                continue;
            }

            let input = texts.input(idx, file, &indices, &merge.file_hashes, self.force);
            let (bodies, record) = match input {
                FileInput::Unchanged(record) => {
                    if let Some(record) = record {
                        outcome.settled += 1;
                        idx.file_texts.insert(file.clone(), record);
                        idx.changed_here.insert(file.clone());
                    }
                    done += indices.len();
                    progress(done);
                    continue;
                }
                FileInput::Embed { bodies, record } => (bodies, record),
            };
            if let Some(record) = record {
                from_snippet += usize::from(record.text_hash.is_none());
                merge.records.insert(file.clone(), record);
            }
            outcome.embedded.push(file.clone());

            let last = indices.len() - 1;
            let mut bodies = bodies.map(Vec::into_iter);
            for (nth, &i) in indices.iter().enumerate() {
                let text = bodies.as_mut().and_then(Iterator::next).map_or_else(
                    || Cow::Borrowed(self.bm25.chunks[i].content.as_str()),
                    Cow::Owned,
                );
                batch_bytes += text.len();
                batch.push((i, text));
                if nth == last {
                    batch_files.push(file.clone());
                }
                if batch.len() < BATCH_TEXTS && batch_bytes < BATCH_BYTES {
                    continue;
                }
                done += batch.len();
                if let Err(e) = merge.embed(&mut batch, &mut batch_files, embed) {
                    merge.commit(idx);
                    return Err(e);
                }
                batch_bytes = 0;
                progress(done);
                if last_save.elapsed() >= EMBED_CHECKPOINT_INTERVAL && merge.commit(idx) {
                    checkpoint(idx);
                    last_save = std::time::Instant::now();
                }
            }
        }

        if !batch.is_empty() {
            done += batch.len();
            if let Err(e) = merge.embed(&mut batch, &mut batch_files, embed) {
                merge.commit(idx);
                return Err(e);
            }
            progress(done);
        }
        merge.commit(idx);
        if from_snippet > 0 {
            tracing::info!(
                "[embedding_index] {from_snippet} files embedded from their stored snippets: \
                 the source changed since it was indexed or may not be read again"
            );
        }
        Ok(outcome)
    }
}

/// Recognise files that were only touched (a checkout, a formatter that
/// changed nothing): their state moves on without a model run. A file whose
/// text did change loses its record, so it stays stale and is not read again
/// by the next call. Returns whether `idx` changed.
pub fn settle_touched_files(idx: &mut EmbeddingIndex, root: &Path, bm25: &BM25Index) -> bool {
    let hashes = compute_file_hashes(&bm25.chunks);
    let mut touched: Vec<String> = idx
        .file_texts
        .iter()
        .filter(|(file, record)| {
            record.text_hash.is_some()
                && idx.file_hashes.contains_key(*file)
                && idx.file_hashes.get(*file) == hashes.get(*file)
                && bm25.files.get(*file).is_some_and(|s| !record.is_of(s))
        })
        .map(|(file, _)| file.clone())
        .collect();
    touched.sort();
    touched.truncate(MAX_SETTLED_PER_CALL);
    let texts = FullTexts::new(root, bm25);
    let mut changed = false;
    for file in touched {
        if stop_requested() {
            break;
        }
        let Some(state) = bm25.files.get(&file) else {
            continue;
        };
        let hash = texts.current_text(&file).map(|text| hash_content(&text));
        let same = hash.is_some()
            && idx
                .file_texts
                .get(&file)
                .is_some_and(|record| record.text_hash == hash);
        idx.changed_here.insert(file.clone());
        if same {
            idx.file_texts.insert(file, FileText::new(state, hash));
        } else {
            idx.file_texts.remove(&file);
        }
        changed = true;
    }
    changed
}

fn stop_requested() -> bool {
    crate::core::interrupt::is_cancelled() || crate::core::memory_guard::abort_after_reclaim()
}

/// Embedded chunks on their way into the index, whole files at a time.
struct Merge<'a> {
    chunks: &'a [crate::core::bm25_index::CodeChunk],
    file_hashes: HashMap<String, String>,
    finished: EmbedCheckpoint,
    records: HashMap<String, FileText>,
}

impl Merge<'_> {
    fn embed(
        &mut self,
        batch: &mut Vec<(usize, Cow<'_, str>)>,
        batch_files: &mut Vec<String>,
        embed: &mut dyn FnMut(&[&str]) -> anyhow::Result<Vec<Vec<f32>>>,
    ) -> anyhow::Result<()> {
        let texts: Vec<&str> = batch.iter().map(|(_, text)| text.as_ref()).collect();
        let vectors = embed(&texts)?;
        anyhow::ensure!(
            vectors.len() == batch.len(),
            "the model returned {} vectors for {} texts",
            vectors.len(),
            batch.len()
        );
        self.finished
            .pending
            .extend(batch.drain(..).map(|(i, _)| i).zip(vectors));
        self.finished.ready_files.append(batch_files);
        Ok(())
    }

    fn commit(&mut self, idx: &mut EmbeddingIndex) -> bool {
        let ready = self.finished.ready_files.clone();
        let changed = self.finished.commit(idx, self.chunks, &self.file_hashes);
        for file in ready {
            if let Some(record) = self.records.remove(&file) {
                idx.file_texts.insert(file, record);
            }
        }
        changed
    }
}

/// What the embedding pass does with one file.
enum FileInput {
    /// The vectors already are those of this text; a record is given when
    /// only the file state moved on.
    Unchanged(Option<FileText>),
    /// Embed `bodies`, one per chunk in the order of the asked indices, or
    /// the stored contents when there are none. `record` is missing for
    /// chunks that are no project file (provider and vault sources).
    Embed {
        bodies: Option<Vec<String>>,
        record: Option<FileText>,
    },
}

/// The admitted full texts behind the chunks of one BM25 index.
struct FullTexts<'a> {
    root: &'a Path,
    bm25: &'a BM25Index,
    /// One gateway snapshot for the whole pass.
    admission: StoreAdmission,
}

impl<'a> FullTexts<'a> {
    fn new(root: &'a Path, bm25: &'a BM25Index) -> Self {
        Self {
            root,
            bm25,
            admission: StoreAdmission::current(),
        }
    }

    fn input(
        &self,
        idx: &EmbeddingIndex,
        file: &str,
        indices: &[usize],
        hashes: &HashMap<String, String>,
        force: bool,
    ) -> FileInput {
        let Some(state) = self.bm25.files.get(file) else {
            return FileInput::Embed {
                bodies: None,
                record: None,
            };
        };
        // The record only speaks for vectors of the chunks as they are now.
        let known = idx.file_texts.get(file).filter(|_| {
            !force && hashes.contains_key(file) && idx.file_hashes.get(file) == hashes.get(file)
        });
        let unchanged = |hash: &Option<String>| {
            known
                .filter(|record| record.text_hash == *hash)
                .map(|record| {
                    let moved = !record.is_of(state);
                    FileInput::Unchanged(moved.then(|| FileText::new(state, hash.clone())))
                })
        };

        if let Some(text) = self.current_text(file) {
            let hash = Some(hash_content(&text));
            if let Some(input) = unchanged(&hash) {
                return input;
            }
            if let Some(bodies) = self.bodies(file, &text, indices) {
                return FileInput::Embed {
                    bodies: Some(bodies),
                    record: Some(FileText::new(state, hash)),
                };
            }
        }
        unchanged(&None).unwrap_or_else(|| FileInput::Embed {
            bodies: None,
            record: Some(FileText::new(state, None)),
        })
    }

    /// The admitted text of `file` while it is the file the index describes.
    fn current_text(&self, file: &str) -> Option<String> {
        let indexed = self.bm25.files.get(file)?;
        let path = self.root.join(file);
        let is_indexed = || IndexedFileState::from_path(&path).as_ref() == Some(indexed);
        if !is_indexed() {
            return None;
        }
        // Reading a source to embed it does not make it a source of the
        // running call's answer: a hit passes the serve-time gate first.
        let text = crate::core::archive::authority::without_capture(|| {
            crate::core::context_admission::capture::ADMISSIONS
                .sync_scope(None, || self.admitted(&path))
        })?;
        is_indexed().then_some(text)
    }

    fn admitted(&self, path: &Path) -> Option<String> {
        if !crate::core::extractors::is_binary_document(path) {
            return crate::core::admitted_sources::read_with_admission(
                self.root.to_str()?,
                path.to_str()?,
                TOOL,
                &self.admission,
            )
            .storable()
            .map(str::to_owned);
        }
        // The admitted reader refuses binary documents: same jail, same
        // project policy and gateway admission on the extracted text.
        let (path, warning) =
            crate::core::io_boundary::jail_and_check_path(TOOL, path, self.root).ok()?;
        if warning.is_some() {
            return None;
        }
        let bytes = std::fs::read(&path).ok()?;
        let text = crate::core::extractors::extract(&path, &bytes).text;
        if let Some(policy) = crate::core::policy::runtime::active() {
            let outcome = crate::core::policy::content::evaluate_text(&text, &policy);
            if outcome.blocked || outcome.text != text {
                return None;
            }
        }
        self.admission.admit(&text, &path, None)
    }

    /// The full body of every chunk in `indices`, when chunking `text` gives
    /// exactly the chunks the index holds for `file`.
    fn bodies(&self, file: &str, text: &str, indices: &[usize]) -> Option<Vec<String>> {
        let mut fresh = crate::core::derivation_cache::chunks(file, text);
        if fresh.len() != indices.len() {
            return None;
        }
        fresh.sort_by(|a, b| chunk_key(a).cmp(&chunk_key(b)));
        let mut order: Vec<usize> = (0..indices.len()).collect();
        order.sort_by_key(|&nth| chunk_key(&self.bm25.chunks[indices[nth]]));

        let mut bodies = vec![String::new(); indices.len()];
        for (nth, chunk) in order.into_iter().zip(fresh) {
            let stored = &self.bm25.chunks[indices[nth]];
            let lines = stored.content.lines().count();
            if chunk_key(stored) != chunk_key(&chunk)
                || !stored.content.lines().eq(chunk.content.lines().take(lines))
            {
                return None;
            }
            bodies[nth] = chunk.content;
        }
        Some(bodies)
    }
}

fn chunk_key(chunk: &crate::core::bm25_index::CodeChunk) -> (usize, usize, &str) {
    (chunk.start_line, chunk.end_line, chunk.symbol_name.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::policy::runtime::TestPolicyOverride;

    /// A function whose lines past the stored snippet hold `deep`.
    fn long_function(deep: &str) -> String {
        use std::fmt::Write as _;
        let mut source = String::from("pub fn settle_invoice() -> u32 {\n");
        for line in 0..28 {
            let _ = writeln!(source, "    let step_{line} = {line};");
        }
        let _ = writeln!(source, "    let {deep} = 1;\n    {deep}\n}}");
        source
    }

    /// Run a pass over everything stale; returns the texts the model got.
    fn embed_stale(idx: &mut EmbeddingIndex, root: &Path, bm25: &BM25Index) -> Vec<String> {
        embed(idx, root, bm25, &idx.stale_files(bm25))
    }

    fn embed(
        idx: &mut EmbeddingIndex,
        root: &Path,
        bm25: &BM25Index,
        files: &[String],
    ) -> Vec<String> {
        let mut seen = Vec::new();
        EmbedPass {
            root,
            bm25,
            force: false,
        }
        .run(
            idx,
            files,
            &mut |texts| {
                seen.extend(texts.iter().map(|t| (*t).to_owned()));
                Ok(vec![vec![0.5; 4]; texts.len()])
            },
            &mut |_| {},
            &mut |_| {},
        )
        .expect("pass");
        seen
    }

    /// Write `source` with an mtime of its own, so the state always differs.
    fn write(path: &Path, source: &str, age_secs: u64) {
        std::fs::write(path, source).expect("source");
        let time = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
        std::fs::File::options()
            .write(true)
            .open(path)
            .and_then(|f| f.set_modified(time))
            .expect("mtime");
    }

    #[test]
    fn a_long_function_is_embedded_whole_and_again_after_an_edit_below_the_snippet() {
        let _data = crate::core::data_dir::isolated_data_dir();
        let _community = TestPolicyOverride::set(None);
        let project = tempfile::tempdir().expect("project");
        let root = project.path();
        let file = root.join("billing.rs");
        write(&file, &long_function("reconciled_total"), 300);

        let bm25 = BM25Index::build_from_directory(root);
        assert!(
            bm25.chunks
                .iter()
                .all(|c| !c.content.contains("reconciled_total")),
            "the index itself keeps the snippet only (#790)"
        );
        let mut idx = EmbeddingIndex::new(4);
        let seen = embed_stale(&mut idx, root, &bm25);
        assert!(
            seen.iter().any(|t| t.contains("reconciled_total")),
            "{seen:?}"
        );
        assert!(idx.covers(&bm25.chunks));
        assert!(idx.stale_files(&bm25).is_empty());

        // The snippet, the line range and the size stay the same.
        write(&file, &long_function("reconciled_other"), 200);
        let edited = BM25Index::build_from_directory(root);
        assert!(idx.files_needing_update(&edited.chunks).is_empty());
        assert_eq!(idx.stale_files(&edited), ["billing.rs"]);
        // The guard's shortcut must not take the edit for a touch.
        assert!(settle_touched_files(&mut idx, root, &edited));
        assert_eq!(idx.stale_files(&edited), ["billing.rs"]);
        let seen = embed_stale(&mut idx, root, &edited);
        assert!(
            seen.iter().any(|t| t.contains("reconciled_other")),
            "{seen:?}"
        );
        assert!(idx.stale_files(&edited).is_empty());
    }

    #[test]
    fn a_touched_file_is_settled_without_a_model_run() {
        let _data = crate::core::data_dir::isolated_data_dir();
        let _community = TestPolicyOverride::set(None);
        let project = tempfile::tempdir().expect("project");
        let root = project.path();
        let file = root.join("billing.rs");
        write(&file, &long_function("reconciled_total"), 300);
        let mut idx = EmbeddingIndex::new(4);
        embed_stale(&mut idx, root, &BM25Index::build_from_directory(root));

        write(&file, &long_function("reconciled_total"), 200);
        let touched = BM25Index::build_from_directory(root);
        assert_eq!(idx.stale_files(&touched), ["billing.rs"]);
        let mut by_guard = idx.clone();
        assert!(settle_touched_files(&mut by_guard, root, &touched));
        assert!(by_guard.stale_files(&touched).is_empty());

        assert!(embed_stale(&mut idx, root, &touched).is_empty());
        assert!(idx.stale_files(&touched).is_empty());
        assert!(idx.covers(&touched.chunks));
    }

    /// A stopped index build says nothing about the files it did not reach.
    #[test]
    fn an_incomplete_index_drops_no_vectors() {
        let _data = crate::core::data_dir::isolated_data_dir();
        let _community = TestPolicyOverride::set(None);
        let project = tempfile::tempdir().expect("project");
        let root = project.path();
        write(&root.join("billing.rs"), &long_function("total"), 300);
        write(&root.join("orders.rs"), &long_function("order"), 300);
        let full = BM25Index::build_from_directory(root);
        let mut idx = EmbeddingIndex::new(4);
        embed_stale(&mut idx, root, &full);

        let mut partial = BM25Index::build_from_directory(root);
        partial.chunks.retain(|c| c.file_path == "billing.rs");
        partial.files.remove("orders.rs");
        partial.build_stopped = true;
        assert!(embed_stale(&mut idx, root, &partial).is_empty());
        assert!(idx.covers(&full.chunks), "orders.rs keeps its vectors");

        // The same index as a finished build: the file is gone.
        partial.build_stopped = false;
        embed_stale(&mut idx, root, &partial);
        assert!(!idx.covers(&full.chunks) && idx.covers(&partial.chunks));
    }

    #[test]
    fn a_file_newer_than_the_index_uses_the_snippet_until_the_index_catches_up() {
        let _data = crate::core::data_dir::isolated_data_dir();
        let _community = TestPolicyOverride::set(None);
        let project = tempfile::tempdir().expect("project");
        let root = project.path();
        let file = root.join("billing.rs");
        write(&file, &long_function("reconciled_total"), 300);
        let outdated = BM25Index::build_from_directory(root);
        write(&file, &long_function("reconciled_other"), 200);

        let mut idx = EmbeddingIndex::new(4);
        let seen = embed_stale(&mut idx, root, &outdated);
        assert!(!seen.is_empty());
        assert!(
            seen.iter().all(|t| !t.contains("reconciled_")),
            "text of another state must not get the indexed chunk's vector: {seen:?}"
        );
        // Neither a search nor a build repeats it for the same index state.
        assert!(idx.stale_files(&outdated).is_empty());
        let retry = idx.snippet_files(&outdated);
        assert_eq!(retry, ["billing.rs"]);
        assert!(embed(&mut idx, root, &outdated, &retry).is_empty());

        let current = BM25Index::build_from_directory(root);
        let seen = embed_stale(&mut idx, root, &current);
        assert!(
            seen.iter().any(|t| t.contains("reconciled_other")),
            "{seen:?}"
        );
        assert!(idx.stale_files(&current).is_empty());
        assert!(idx.snippet_files(&current).is_empty());
    }

    /// An index entry that points out of the project (a planted link) must
    /// not bring the outside text to the model.
    #[cfg(unix)]
    #[test]
    fn a_source_outside_the_project_is_not_read_again() {
        let _data = crate::core::data_dir::isolated_data_dir();
        let _community = TestPolicyOverride::set(None);
        let project = tempfile::tempdir().expect("project");
        let outside = tempfile::tempdir().expect("outside");
        let root = project.path();
        let file = root.join("billing.rs");
        write(&file, &long_function("reconciled_total"), 300);
        let mut bm25 = BM25Index::build_from_directory(root);

        let target = outside.path().join("billing.rs");
        write(&target, &long_function("reconciled_total"), 300);
        std::fs::remove_file(&file).expect("remove");
        std::os::unix::fs::symlink(&target, &file).expect("link");
        // Even an index state that matches the outside file does not help.
        let state = IndexedFileState::from_path(&file).expect("state");
        bm25.files.insert("billing.rs".to_owned(), state);

        let mut idx = EmbeddingIndex::new(4);
        let seen = embed_stale(&mut idx, root, &bm25);
        assert!(!seen.is_empty());
        assert!(
            seen.iter().all(|t| !t.contains("reconciled_total")),
            "{seen:?}"
        );
    }

    #[test]
    fn an_error_keeps_the_files_finished_before_it() {
        let _data = crate::core::data_dir::isolated_data_dir();
        let _community = TestPolicyOverride::set(None);
        let project = tempfile::tempdir().expect("project");
        let root = project.path();
        for n in 0..40 {
            write(
                &root.join(format!("f{n:02}.rs")),
                &long_function("reconciled_total"),
                300,
            );
        }
        let bm25 = BM25Index::build_from_directory(root);
        let mut idx = EmbeddingIndex::new(4);
        let files = idx.stale_files(&bm25);
        let mut calls = 0;
        let result = EmbedPass {
            root,
            bm25: &bm25,
            force: false,
        }
        .run(
            &mut idx,
            &files,
            &mut |texts| {
                calls += 1;
                anyhow::ensure!(calls == 1, "model failed");
                Ok(vec![vec![0.5; 4]; texts.len()])
            },
            &mut |_| {},
            &mut |_| {},
        );
        assert!(result.is_err());
        let left = idx.stale_files(&bm25);
        assert!(!left.is_empty() && left.len() < files.len(), "{left:?}");
        assert!(left.iter().all(|f| !idx.file_texts.contains_key(f)));
    }
}
