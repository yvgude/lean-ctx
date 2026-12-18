// SPDX-License-Identifier: Apache-2.0
//! Reuse of fresh admitted retrieval views across calls of one process.
//!
//! A fresh view (`admitted_build`) is a pure function of the ordered
//! (path, text) pairs admitted for the call. Every call still lists, jails,
//! reads and admits each source itself; only then is the digest of exactly
//! what was admitted compared with the views built before. Equal digests mean
//! the same admitted texts, so the earlier view is the same view: an edit, a
//! policy that now denies a source, or a narrower scope changes the digest.
//! No metadata (length, mtime) decides anything here, and nothing persists.

use std::path::Path;
use std::sync::{Mutex, OnceLock, PoisonError};

use super::BM25Index;

/// Views kept. Each is one corpus a client searches repeatedly.
const VIEWS: usize = 4;
/// Admitted text of the largest view kept; a larger corpus is folded batch
/// by batch as before, so the admitted texts are never all held at once.
pub(super) const MAX_TEXT_BYTES: usize = 8 * 1024 * 1024;

type Digest = [u8; 32];

fn views() -> &'static Mutex<Vec<(Digest, BM25Index)>> {
    static CACHE: OnceLock<Mutex<Vec<(Digest, BM25Index)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::with_capacity(VIEWS)))
}

/// The digest of one call's admitted sources, fed in path order.
pub(super) struct ViewKey {
    hasher: blake3::Hasher,
    text_bytes: usize,
}

impl ViewKey {
    pub(super) fn new(root: &Path) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"lean-ctx admitted bm25 view v1\0");
        hasher.update(&super::CHUNKER_VERSION.to_le_bytes());
        add_field(&mut hasher, root.to_string_lossy().as_bytes());
        Self {
            hasher,
            text_bytes: 0,
        }
    }

    /// Add one admitted source. `false` once the corpus is too large to keep
    /// a view of; the caller then stops collecting.
    pub(super) fn add(&mut self, path: &str, content: &str) -> bool {
        self.text_bytes = self.text_bytes.saturating_add(content.len());
        add_field(&mut self.hasher, path.as_bytes());
        add_field(&mut self.hasher, content.as_bytes());
        self.text_bytes <= MAX_TEXT_BYTES
    }

    pub(super) fn finish(self) -> Digest {
        *self.hasher.finalize().as_bytes()
    }
}

/// Length-prefixed, so no two pair sequences share a byte stream.
fn add_field(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// The view built before from the same admitted sources, if still kept.
pub(super) fn get(key: &Digest) -> Option<BM25Index> {
    let mut views = views().lock().unwrap_or_else(PoisonError::into_inner);
    let position = views.iter().position(|(held, _)| held == key)?;
    let entry = views.remove(position);
    let view = entry.1.clone();
    views.push(entry);
    Some(view)
}

/// Keep `view` for later calls that admit the same sources. Nothing is kept
/// under memory pressure.
pub(super) fn put(key: Digest, view: &BM25Index) {
    if crate::core::memory_guard::is_under_pressure() {
        let _ = clear();
        return;
    }
    let mut views = views().lock().unwrap_or_else(PoisonError::into_inner);
    views.retain(|(held, _)| *held != key);
    if views.len() >= VIEWS {
        views.remove(0);
    }
    views.push((key, view.clone()));
}

/// Drop every kept view; `true` when one was held. The memory guardian
/// sheds them under hard pressure (`eviction_orchestrator`).
pub fn clear() -> bool {
    let mut views = views().lock().unwrap_or_else(PoisonError::into_inner);
    let held = !views.is_empty();
    views.clear();
    held
}
