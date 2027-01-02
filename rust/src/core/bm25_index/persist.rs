// SPDX-License-Identifier: Apache-2.0
//! The persisted BM25 index of a root: one writer at a time, and only results
//! worth keeping.
//!
//! - Every write happens under [`persist_lock`], which excludes the other
//!   threads of this process and the other lean-ctx processes. A rebuild reads
//!   the corpus without the lock and takes it only to publish.
//! - A rebuild carries the external chunks of the index stored *when it is
//!   published*, so an ingest that landed during the rebuild is kept.
//! - A build that memory pressure stopped never replaces a complete index. It
//!   is stored only while nothing better is, stays stale, and is retried with
//!   a growing pause (`build_backoff`).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{
    BM25Index, CHUNK_COUNT_WARNING, CHUNKER_VERSION, SaveOutcome, WALK_COMPLETE_KEY, ZSTD_LEVEL,
    bm25_index_looks_stale, bm25_index_looks_stale_fast, bounded_zstd_decode, index_dir,
    is_safe_bm25_root, max_bm25_cache_bytes, max_decompressed_bytes,
};
use crate::core::build_backoff::{self, IndexKind};

/// Shown with every search answered from an index whose build did not reach
/// its last file. A fixed text (#498).
pub const INCOMPLETE_INDEX_NOTE: &str = "[index incomplete: the last index build stopped early under memory pressure, so files may be missing from these results. It is retried automatically; to retry now run `lean-ctx index build-full`]";

/// How long a writer waits for another process that is writing the same index.
const PROCESS_LOCK_WAIT: Duration = Duration::from_secs(10);

static PERSIST: std::sync::Mutex<()> = std::sync::Mutex::new(());

thread_local! {
    /// Index directories this thread holds the persist lock of.
    static HELD: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

/// Lies beside the index while a rebuild from every file is asked for.
const REBUILD_REQUEST: &str = "bm25_rebuild.request";

/// Held by [`persist_lock`]; released on drop.
pub(crate) struct PersistGuard {
    dir: PathBuf,
    process: Option<std::fs::File>,
    // Dropped after `process` is unlocked (see `Drop`).
    _thread: Option<std::sync::MutexGuard<'static, ()>>,
}

impl Drop for PersistGuard {
    fn drop(&mut self) {
        if let Some(file) = &self.process {
            let _ = fs2::FileExt::unlock(file);
        }
        HELD.with(|held| {
            let mut held = held.borrow_mut();
            if let Some(at) = held.iter().rposition(|dir| *dir == self.dir) {
                held.remove(at);
            }
        });
    }
}

/// One load–change–save of the persisted index of `root` at a time, across
/// threads and processes. Two writers (two provider ingests a moment apart, an
/// eviction after a search) otherwise each save their own copy and drop the
/// other's chunks. Re-entrant: `save` takes it again under a caller that
/// already holds it. Fails when another process keeps the index locked.
pub(crate) fn persist_lock(root: &Path) -> std::io::Result<PersistGuard> {
    persist_lock_within(root, PROCESS_LOCK_WAIT)
}

pub(super) fn persist_lock_within(root: &Path, wait: Duration) -> std::io::Result<PersistGuard> {
    let dir = index_dir(root);
    let (held_any, held_dir) = HELD.with(|held| {
        let held = held.borrow();
        (!held.is_empty(), held.contains(&dir))
    });
    let thread = (!held_any).then(|| {
        PERSIST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    });
    let process = if held_dir {
        None
    } else {
        lock_for_processes(&dir, wait)?
    };
    HELD.with(|held| held.borrow_mut().push(dir.clone()));
    Ok(PersistGuard {
        dir,
        process,
        _thread: thread,
    })
}

/// The advisory lock file beside the index. `None` when the file system has no
/// locks: writers then still never share a temp file, so the index stays
/// readable.
fn lock_for_processes(dir: &Path, wait: Duration) -> std::io::Result<Option<std::fs::File>> {
    std::fs::create_dir_all(dir)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("bm25_index.lock"))?;
    let contended = fs2::lock_contended_error();
    let deadline = std::time::Instant::now() + wait;
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(Some(file)),
            Err(e)
                if e.raw_os_error() == contended.raw_os_error()
                    || e.kind() == std::io::ErrorKind::WouldBlock =>
            {
                if std::time::Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "another lean-ctx process is writing this search index",
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                tracing::debug!("[bm25] no file lock in {}: {e}", dir.display());
                return Ok(None);
            }
        }
    }
}

/// A temp file beside its target that no other writer uses, removed on drop
/// unless it replaced the target.
pub(super) struct TempBeside(PathBuf);

impl TempBeside {
    pub(super) fn new(target: &Path) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        Self(target.with_file_name(format!(
            ".{name}.lean-ctx.tmp.{}.{nanos}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }

    pub(super) fn replace(self, target: &Path) -> std::io::Result<()> {
        crate::core::atomic_fs::replace_file(&self.0, target)
    }
}

impl Drop for TempBeside {
    fn drop(&mut self) {
        // After `replace` the name is gone and this finds nothing.
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Remove the temp files of index writers that died. Call under
/// [`persist_lock`]: no live writer has one then.
fn remove_abandoned_temps(dir: &Path) {
    let now = SystemTime::now();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(".bm25_") {
            continue;
        }
        if let Ok(modified) = entry.metadata().and_then(|meta| meta.modified())
            && crate::core::atomic_fs::is_orphaned_temp(&name, modified, now)
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// An index a store handed out, with the result of the write it caused:
/// `None` when nothing was written.
pub type StoredBuild = (BM25Index, Option<std::io::Result<SaveOutcome>>);

impl BM25Index {
    /// Whether files of the corpus may be missing because a build stopped
    /// early: the build of this index, or a later one that could not replace
    /// it. A stored index without the completeness record counts too.
    pub fn is_incomplete(&self) -> bool {
        self.build_stopped
            || (self.source_root.is_some() && !self.dirs.contains_key(WALK_COMPLETE_KEY))
    }

    /// [`INCOMPLETE_INDEX_NOTE`] when it applies to this index.
    pub fn incomplete_note(&self) -> Option<&'static str> {
        self.is_incomplete().then_some(INCOMPLETE_INDEX_NOTE)
    }

    /// Write this index as the persisted index of `root`, under
    /// `persist_lock`. The target is replaced in one step from a temp file of
    /// this writer alone, so a reader never sees a half-written index. A caller
    /// that changes the stored index holds the lock from its `load` on.
    pub fn save(&self, root: &Path) -> std::io::Result<SaveOutcome> {
        if self.chunks.len() > CHUNK_COUNT_WARNING {
            tracing::warn!(
                "[bm25] index has {} chunks (threshold {}), consider adding extra_ignore_patterns",
                self.chunks.len(),
                CHUNK_COUNT_WARNING
            );
        }

        let dir = index_dir(root);
        std::fs::create_dir_all(&dir)?;
        let _write = persist_lock(root)?;
        remove_abandoned_temps(&dir);

        // #790: stream postcard → zstd → file to avoid holding the full
        // serialized buffer in memory. Temp-file + rename for atomicity.
        let target = dir.join("bm25_index.bin.zst");
        let tmp = TempBeside::new(&target);
        {
            let file = std::fs::File::create(tmp.path())?;
            let buf_writer = std::io::BufWriter::new(file);
            let mut encoder = zstd::Encoder::new(buf_writer, ZSTD_LEVEL)
                .map_err(|e| std::io::Error::other(format!("zstd encoder init: {e}")))?;
            postcard::to_io(self, &mut encoder)
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            // `into_inner` flushes and returns the error a dropped writer hides.
            encoder
                .finish()?
                .into_inner()
                .map_err(std::io::IntoInnerError::into_error)?;
        }

        let compressed_bytes = std::fs::metadata(tmp.path())?.len();
        let max_bytes = max_bm25_cache_bytes();
        if compressed_bytes > max_bytes {
            tracing::warn!(
                "[bm25] compressed index too large ({:.1} MB, limit {:.0} MB), refusing to persist: {}",
                compressed_bytes as f64 / 1_048_576.0,
                max_bytes / (1024 * 1024),
                dir.display()
            );
            return Ok(SaveOutcome::SkippedTooLarge {
                compressed_bytes,
                limit_bytes: max_bytes,
            });
        }

        tracing::info!(
            "[bm25] index: {:.1} MB zstd compressed",
            compressed_bytes as f64 / 1_048_576.0,
        );

        tmp.replace(&target)?;

        let _ = std::fs::remove_file(dir.join("bm25_index.bin"));
        let _ = std::fs::remove_file(dir.join("bm25_index.json"));

        let _ = std::fs::write(
            dir.join("project_root.txt"),
            root.to_string_lossy().as_bytes(),
        );
        self.save_provider_origins(&dir)?;

        Ok(SaveOutcome::Persisted { compressed_bytes })
    }

    /// The persisted index, only when it was admitted under the current
    /// admission policy: chunks admitted under another policy (or a legacy
    /// index built from raw sources) are never served or reused (G5, E3).
    pub fn load(root: &Path) -> Option<Self> {
        let admission = crate::core::context_admission::stores::StoreAdmission::current();
        // The directory name is a hash of this checkout; the root recorded at
        // save is the authority. An index recorded for another root is
        // rebuilt instead of served. (A restored hosted bundle carries no
        // record; its directory is already this checkout's partition.)
        let canonical = |path: &Path| crate::core::pathutil::safe_canonicalize_bounded(path, 2000);
        if std::fs::read_to_string(index_dir(root).join("project_root.txt"))
            .is_ok_and(|stored| canonical(Path::new(stored.trim())) != canonical(root))
        {
            return None;
        }
        Self::load_persisted(root)
            .filter(|idx| idx.admission_policy.as_deref() == Some(admission.digest()))
            .filter(|idx| idx.chunker_version == CHUNKER_VERSION)
            .map(|idx| idx.rooted_at(root).with_provider_origins(&index_dir(root)))
    }

    pub(super) fn load_persisted(root: &Path) -> Option<Self> {
        let dir = index_dir(root);
        let max_bytes = max_bm25_cache_bytes();

        let zst_path = dir.join("bm25_index.bin.zst");
        if zst_path.exists() {
            let meta = std::fs::metadata(&zst_path).ok()?;
            if meta.len() > max_bytes {
                tracing::warn!(
                    "[bm25] compressed index too large ({:.1} GB, limit {:.0} MB), quarantining: {}",
                    meta.len() as f64 / 1_073_741_824.0,
                    max_bytes / (1024 * 1024),
                    zst_path.display()
                );
                let quarantined = zst_path.with_extension("zst.quarantined");
                let _ = std::fs::rename(&zst_path, &quarantined);
                return None;
            }
            let compressed = std::fs::read(&zst_path).ok()?;
            let max_decompressed = max_decompressed_bytes(meta.len());
            let data = bounded_zstd_decode(&compressed, max_decompressed)?;
            let idx: Self = postcard::from_bytes(&data).ok()?;
            return Some(idx);
        }

        let bin_path = dir.join("bm25_index.bin");
        if bin_path.exists() {
            let meta = std::fs::metadata(&bin_path).ok()?;
            if meta.len() > max_bytes {
                tracing::warn!(
                    "[bm25] index too large ({:.1} GB, limit {:.0} MB), quarantining: {}",
                    meta.len() as f64 / 1_073_741_824.0,
                    max_bytes / (1024 * 1024),
                    bin_path.display()
                );
                let quarantined = bin_path.with_extension("bin.quarantined");
                let _ = std::fs::rename(&bin_path, &quarantined);
                return None;
            }
            let data = std::fs::read(&bin_path).ok()?;
            let idx: Self = postcard::from_bytes(&data).ok()?;
            // Auto-migrate: compress legacy .bin to .bin.zst
            if let Ok(compressed) = zstd::encode_all(data.as_slice(), ZSTD_LEVEL)
                && let Ok(_write) = persist_lock(root)
                && !zst_path.exists()
            {
                let zst_tmp = TempBeside::new(&zst_path);
                if std::fs::write(zst_tmp.path(), &compressed).is_ok()
                    && zst_tmp.replace(&zst_path).is_ok()
                {
                    tracing::info!(
                        "[bm25] migrated {:.1} MB → {:.1} MB zstd",
                        data.len() as f64 / 1_048_576.0,
                        compressed.len() as f64 / 1_048_576.0
                    );
                    let _ = std::fs::remove_file(&bin_path);
                }
            }
            return Some(idx);
        }

        let json_path = dir.join("bm25_index.json");
        if json_path.exists() {
            let meta = std::fs::metadata(&json_path).ok()?;
            if meta.len() > max_bytes {
                tracing::warn!(
                    "[bm25] index too large ({:.1} GB, limit {:.0} MB), quarantining: {}",
                    meta.len() as f64 / 1_073_741_824.0,
                    max_bytes / (1024 * 1024),
                    json_path.display()
                );
                let quarantined = json_path.with_extension("json.quarantined");
                let _ = std::fs::rename(&json_path, &quarantined);
                return None;
            }
            let data = std::fs::read_to_string(&json_path).ok()?;
            return serde_json::from_str(&data).ok();
        }

        None
    }

    pub fn load_or_build(root: &Path) -> Self {
        Self::load_or_build_inner(root, false).0
    }

    /// Like `load_or_build` but uses a fast sentinel-sampling staleness check
    /// that skips the expensive full directory walk for new-file detection.
    pub fn load_or_build_fast(root: &Path) -> Self {
        Self::load_or_build_inner(root, true).0
    }

    /// [`Self::load_or_build`] with the result of the write.
    pub fn load_or_build_stored(root: &Path) -> StoredBuild {
        Self::load_or_build_inner(root, false)
    }

    /// Build the index of `root` from every file, whatever is stored, and
    /// store it. External chunks are kept; a pause after a stopped build is
    /// not awaited.
    pub fn reindex(root: &Path) -> StoredBuild {
        if !is_safe_bm25_root(root) {
            return (Self::default(), Some(Err(unsafe_root(root))));
        }
        Self::build_from_directory(root).store_rebuilt(root)
    }

    /// Make the next [`Self::load_or_build`] build from every file, in whatever
    /// process it runs. The stored index stays until that build replaces it:
    /// deleting it would lose its external chunks, and every file with them
    /// when the build stops early.
    pub fn request_rebuild(root: &Path) -> std::io::Result<()> {
        if !is_safe_bm25_root(root) {
            return Err(unsafe_root(root));
        }
        let dir = index_dir(root);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(REBUILD_REQUEST), b"")?;
        // Asked for by hand: no pause after an earlier stopped build.
        build_backoff::completed(IndexKind::Bm25, root);
        build_backoff::completed(IndexKind::Bm25Reads, root);
        Ok(())
    }

    fn load_or_build_inner(root: &Path, fast_stale: bool) -> StoredBuild {
        if !is_safe_bm25_root(root) {
            return (Self::default(), Some(Err(unsafe_root(root))));
        }
        let request = index_dir(root).join(REBUILD_REQUEST);
        let requested = request.exists();
        let rebuilt = if let Some(mut idx) = Self::load(root) {
            let stale = requested
                || if fast_stale {
                    bm25_index_looks_stale_fast(&idx, root)
                } else {
                    bm25_index_looks_stale(&idx, root)
                };
            if !stale {
                return (idx, None);
            }
            if !build_backoff::may_build(IndexKind::Bm25, root) {
                // The last build of this stale index was stopped a moment
                // ago; another one now would only be stopped again.
                idx.build_stopped = true;
                return (idx, None);
            }
            tracing::debug!(
                "[bm25_index: stale index detected for {}; rebuilding]",
                root.display()
            );
            // With no file indexed there is nothing to reuse but the count of
            // failed reads, which ends the retries.
            if requested || (idx.files.is_empty() && !idx.has_failed_reads()) {
                Self::build_from_directory(root)
            } else {
                Self::rebuild_incremental(root, &idx)
            }
        } else {
            Self::build_from_directory(root)
        };
        let finished = !rebuilt.build_stopped;
        let stored = rebuilt.store_rebuilt(root);
        // A failed save is the caller's to report: repeating the whole build
        // on every search would only fail the same way. The request stays for
        // a build after the pause.
        if requested && finished {
            if matches!(stored.1, Some(Err(_))) {
                build_backoff::stopped(IndexKind::Bm25, root);
            } else {
                let _ = std::fs::remove_file(request);
            }
        }
        stored
    }

    /// Publish this fresh build of `root` and return what now answers for it.
    /// A stopped build yields to a stored index that is complete or holds more
    /// files.
    pub(super) fn store_rebuilt(self, root: &Path) -> StoredBuild {
        let lock = persist_lock(root);
        let stored = Self::load(root);
        if self.build_stopped {
            build_backoff::stopped(IndexKind::Bm25, root);
        } else {
            build_backoff::completed(IndexKind::Bm25, root);
        }
        if !self.has_failed_reads() {
            build_backoff::completed(IndexKind::Bm25Reads, root);
        } else if build_backoff::may_build(IndexKind::Bm25Reads, root) {
            // Not while a pause runs: builds for other files would extend it.
            build_backoff::stopped(IndexKind::Bm25Reads, root);
        }
        let Some(mut stored) = stored else {
            let saved = lock.and_then(|_write| self.save(root));
            return (self.rooted_at(root), Some(saved));
        };
        if self.build_stopped && (!stored.is_incomplete() || stored.files.len() > self.files.len())
        {
            stored.build_stopped = true;
            return (stored, None);
        }
        let rebuilt = self.carrying_external_from(&stored);
        drop(stored);
        let saved = lock.and_then(|_write| rebuilt.save(root));
        (rebuilt.rooted_at(root), Some(saved))
    }
}

fn unsafe_root(root: &Path) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("{} is not a project directory", root.display()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::bm25_index::ChunkKind;
    use crate::core::content_chunk::ContentChunk;
    use crate::core::providers::provenance::{Projection, ProviderOrigin};
    use crate::core::providers::provider_trait::ProviderParams;

    fn issue(item: usize) -> ContentChunk {
        let mut chunk = ContentChunk::from_provider(
            "tracker",
            "issues",
            &item.to_string(),
            "Outage",
            ChunkKind::Issue,
            format!("imported heliotrope {item}"),
            Vec::new(),
            None,
        );
        chunk.origin = Some(ProviderOrigin {
            version: 1,
            provider: "tracker".into(),
            resource: "issues".into(),
            binding: "0".repeat(64),
            params: ProviderParams::default(),
            item_id: item.to_string(),
            item_digest: "1".repeat(64),
            projection: Projection::default(),
        });
        chunk
    }

    fn project(files: usize) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("project");
        let root = dir.path().canonicalize().expect("canonical root");
        for i in 0..files {
            std::fs::write(
                root.join(format!("part_{i}.rs")),
                format!("pub fn part_{i}() -> u32 {{\n    {i}\n}}\n"),
            )
            .expect("source");
        }
        (dir, root)
    }

    fn has(index: &BM25Index, path: &str) -> bool {
        index.chunks.iter().any(|chunk| chunk.file_path == path)
    }

    /// What a build of `root` holds that stopped after some files.
    fn stopped_build(root: &Path, files: usize) -> BM25Index {
        let mut index = BM25Index::build_from_directory(root);
        let dropped: Vec<String> = {
            let mut names: Vec<String> = index.files.keys().cloned().collect();
            names.sort();
            names.split_off(files)
        };
        index.files.retain(|name, _| !dropped.contains(name));
        index.dirs.remove(WALK_COMPLETE_KEY);
        index.build_stopped = true;
        index
    }

    /// Every kind of skipped file is remembered: neither check calls the index
    /// stale until the file changes, whichever build wrote it.
    #[test]
    fn a_skipped_file_is_checked_again_only_when_it_changes() {
        let _data = crate::core::data_dir::isolated_data_dir();
        let _community = crate::core::policy::runtime::TestPolicyOverride::set(None);
        let (_dir, root) = project(2);
        let line = "pub const PAD: u8 = 0;\n";
        let skipped: [(&str, Vec<u8>); 4] = [
            ("empty.rs", Vec::new()),
            ("big.rs", line.repeat(100_000).into_bytes()),
            ("binary.rs", vec![0xff, 0x00, 0xfe, 0x01, 0x80, 0x00]),
            ("bundle.js", "a=1;".repeat(40_000).into_bytes()),
        ];
        for (name, content) in &skipped {
            std::fs::write(root.join(name), content).expect("skipped file");
        }

        let built = BM25Index::load_or_build(&root);
        for name in ["big.rs", "binary.rs", "bundle.js"] {
            assert!(!built.files.contains_key(name), "{name} is skipped");
        }
        let incremental = BM25Index::rebuild_incremental(&root, &built);
        for (how, index) in [("full", &built), ("incremental", &incremental)] {
            assert!(!bm25_index_looks_stale(index, &root), "{how}");
            assert!(!bm25_index_looks_stale_fast(index, &root), "{how}");
        }
        assert!(
            BM25Index::load_or_build_stored(&root).1.is_none(),
            "a current index is not written again"
        );

        // A log over the size limit that is written all the time.
        std::fs::write(root.join("big.rs"), line.repeat(100_001)).expect("grown");
        assert!(!bm25_index_looks_stale(&built, &root));
        assert!(!bm25_index_looks_stale_fast(&built, &root));

        let mut current = built;
        for (name, _) in &skipped {
            std::fs::write(root.join(name), "pub fn now_readable() {}\n").expect("change");
            assert!(
                bm25_index_looks_stale(&current, &root),
                "{name} changed and is indexable now"
            );
            current = BM25Index::load_or_build(&root);
            assert!(has(&current, name), "{name} is indexed after its change");
            assert!(!bm25_index_looks_stale(&current, &root));
        }
    }

    /// Both ways to rebuild from every file keep the imported items, and the
    /// asked-for rebuild runs although nothing looks stale.
    #[test]
    fn a_full_rebuild_keeps_imported_items() {
        let _data = crate::core::data_dir::isolated_data_dir();
        let _community = crate::core::policy::runtime::TestPolicyOverride::set(None);
        let (_dir, root) = project(1);
        let mut index = BM25Index::build_from_directory(&root);
        index.ingest_content_chunks([issue(1)]);
        index.save(&root).expect("persisted");

        let (reindexed, saved) = BM25Index::reindex(&root);
        assert!(matches!(saved, Some(Ok(SaveOutcome::Persisted { .. }))));
        assert!(has(&reindexed, "tracker://issues/1"));

        assert!(BM25Index::load_or_build_stored(&root).1.is_none());
        BM25Index::request_rebuild(&root).expect("requested");
        assert!(BM25Index::load_or_build_stored(&root).1.is_some());
        assert!(
            BM25Index::load_or_build_stored(&root).1.is_none(),
            "one request is one rebuild"
        );
        let stored = BM25Index::load(&root).expect("stored");
        assert!(has(&stored, "tracker://issues/1") && has(&stored, "part_0.rs"));
        assert!(stored.provider_origins.get("tracker://issues/1").is_some());
    }

    #[test]
    fn a_failed_save_is_reported() {
        let _data = crate::core::data_dir::isolated_data_dir();
        let _community = crate::core::policy::runtime::TestPolicyOverride::set(None);
        let (_dir, root) = project(1);
        // The index cannot replace a folder of its name.
        std::fs::create_dir_all(index_dir(&root).join("bm25_index.bin.zst").join("full"))
            .expect("blocker");
        let (index, saved) = BM25Index::reindex(&root);
        assert!(has(&index, "part_0.rs"));
        assert!(matches!(saved, Some(Err(_))), "got {saved:?}");
        let left: Vec<_> = std::fs::read_dir(index_dir(&root))
            .expect("index dir")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(left.is_empty(), "the temp file is removed: {left:?}");

        // A rebuild asked for by hand is not done until it is stored.
        BM25Index::request_rebuild(&root).expect("requested");
        let (_, saved) = BM25Index::load_or_build_stored(&root);
        assert!(matches!(saved, Some(Err(_))), "got {saved:?}");
        assert!(index_dir(&root).join(REBUILD_REQUEST).exists());
    }

    /// A read error is no reason to leave a file out for good: it is read
    /// again after a pause, but not for ever.
    #[cfg(unix)]
    #[test]
    fn a_file_whose_read_failed_is_read_again() {
        use crate::core::bm25_index::{MAX_FAILED_READS, SKIPPED_FILE_PREFIX, file_stamp};
        use std::os::unix::fs::PermissionsExt;
        let _data = crate::core::data_dir::isolated_data_dir();
        let _community = crate::core::policy::runtime::TestPolicyOverride::set(None);
        let (_dir, root) = project(2);
        let file = root.join("part_1.rs");
        let mode = |mode| {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).expect("mode");
        };
        mode(0o000);
        if std::fs::File::open(&file).is_ok() {
            return; // root reads everything
        }

        let mut index = BM25Index::load_or_build(&root);
        assert!(!has(&index, "part_1.rs"));
        assert!(!bm25_index_looks_stale(&index, &root), "not in the pause");
        // The error ends without the file changing.
        mode(0o644);
        index.dirs.insert(
            format!("{SKIPPED_FILE_PREFIX}part_1.rs"),
            file_stamp(&file).1,
        );
        index.save(&root).expect("saved");
        assert!(!bm25_index_looks_stale(&index, &root));
        build_backoff::completed(IndexKind::Bm25Reads, &root);
        assert!(bm25_index_looks_stale(&index, &root));
        assert!(bm25_index_looks_stale_fast(&index, &root));
        assert!(has(&BM25Index::load_or_build(&root), "part_1.rs"));

        // One that never becomes readable ends the retries.
        mode(0o000);
        std::fs::remove_file(index_dir(&root).join("bm25_index.bin.zst")).expect("stored");
        let builds = (0..2 * MAX_FAILED_READS)
            .filter(|_| {
                build_backoff::completed(IndexKind::Bm25Reads, &root);
                BM25Index::load_or_build_stored(&root).1.is_some()
            })
            .count();
        assert_eq!(builds as u64, MAX_FAILED_READS);
        mode(0o644);
    }

    /// Ingests from many threads, beside plain saves of a rebuild, end in one
    /// readable index with every imported item.
    #[test]
    fn concurrent_writers_lose_nothing() {
        let _data = crate::core::data_dir::isolated_data_dir();
        let _community = crate::core::policy::runtime::TestPolicyOverride::set(None);
        let (_dir, root) = project(3);
        BM25Index::load_or_build(&root);
        std::thread::scope(|scope| {
            for item in 0..8 {
                let root = &root;
                scope.spawn(move || {
                    let _write = persist_lock(root).expect("lock");
                    let mut index = BM25Index::load(root).expect("readable");
                    index.ingest_content_chunks([issue(item)]);
                    index.save(root).expect("saved");
                });
                scope.spawn(move || {
                    let rebuilt = BM25Index::build_from_directory(root);
                    assert!(matches!(rebuilt.store_rebuilt(root).1, Some(Ok(_))));
                });
            }
        });
        let stored = BM25Index::load(&root).expect("readable");
        for item in 0..8 {
            assert!(has(&stored, &format!("tracker://issues/{item}")), "{item}");
        }
    }

    /// Another process holds the lock file: the save fails after the wait and
    /// leaves the stored index as it is.
    #[test]
    fn a_locked_index_is_not_written() {
        let _data = crate::core::data_dir::isolated_data_dir();
        let (_dir, root) = project(1);
        let short = Duration::from_millis(50);
        // An own handle on the file, as another process has it.
        let other = lock_for_processes(&index_dir(&root), short).expect("free");
        if other.is_none() {
            return; // this file system has no locks
        }
        let refused = persist_lock_within(&root, short).err().expect("held");
        assert_eq!(refused.kind(), std::io::ErrorKind::WouldBlock);
        drop(other);
        drop(persist_lock_within(&root, short).expect("released"));
    }

    /// A stopped build leaves the complete index in place, and requests in the
    /// pause after it are answered from there, with the note, without a build.
    #[test]
    fn a_stopped_build_never_replaces_a_complete_index() {
        let _data = crate::core::data_dir::isolated_data_dir();
        let _community = crate::core::policy::runtime::TestPolicyOverride::set(None);
        let (_dir, root) = project(3);
        assert!(!BM25Index::load_or_build(&root).is_incomplete());
        std::fs::write(root.join("part_9.rs"), "pub fn part_9() {}\n").expect("new file");

        let (answer, saved) = stopped_build(&root, 1).store_rebuilt(&root);
        assert!(saved.is_none());
        assert_eq!(answer.files.len(), 3);
        assert_eq!(answer.incomplete_note(), Some(INCOMPLETE_INDEX_NOTE));
        assert!(!BM25Index::load(&root).expect("stored").is_incomplete());

        let (paused, saved) = BM25Index::load_or_build_stored(&root);
        assert!(saved.is_none(), "no build in the pause");
        assert!(paused.is_incomplete() && !has(&paused, "part_9.rs"));
        let shown = crate::core::bm25_index::get_or_start_build(&root).ok();
        assert!(shown.is_some_and(|index| index.is_incomplete()));

        build_backoff::completed(IndexKind::Bm25, &root);
        let retried = BM25Index::load_or_build(&root);
        assert!(!retried.is_incomplete() && has(&retried, "part_9.rs"));
    }

    /// Without a complete index the partial one is stored, but as partial: it
    /// is stale for both checks and finished after the pause.
    #[test]
    fn a_partial_index_is_never_fresh() {
        let _data = crate::core::data_dir::isolated_data_dir();
        let _community = crate::core::policy::runtime::TestPolicyOverride::set(None);
        let (_dir, root) = project(3);
        let (_, saved) = stopped_build(&root, 2).store_rebuilt(&root);
        assert!(matches!(saved, Some(Ok(SaveOutcome::Persisted { .. }))));
        let stored = BM25Index::load(&root).expect("stored");
        assert_eq!(stored.incomplete_note(), Some(INCOMPLETE_INDEX_NOTE));
        assert!(bm25_index_looks_stale(&stored, &root));
        assert!(bm25_index_looks_stale_fast(&stored, &root));

        stopped_build(&root, 1).store_rebuilt(&root);
        assert_eq!(BM25Index::load(&root).expect("stored").files.len(), 2);

        build_backoff::completed(IndexKind::Bm25, &root);
        let finished = BM25Index::load_or_build(&root);
        assert_eq!(finished.files.len(), 3);
        assert!(!finished.is_incomplete());
    }
}
