// SPDX-License-Identifier: Apache-2.0
//! Bounded in-process cache of query vectors (`EmbeddingEngine::embed_query_cached`).
//!
//! A search client asks the same query again (a re-rank, a paged view, a
//! dense and a hybrid pass): the model run for its vector dominates the
//! dense stage on small corpora. The key is the engine's index identity
//! (model plus query/document prefixes) and the exact query text, so a
//! vector is only ever reused for the model and text it was computed for.
//! Nothing is persisted and nothing about the cache reaches tool output.

use std::num::NonZeroUsize;
use std::sync::{Mutex, PoisonError};

use lru::LruCache;

/// Query vectors kept (about 4 KiB each for a 1024-dimension model).
const CAPACITY: usize = 256;

pub(super) type Key = (String, String);

static VECTORS: Mutex<Option<LruCache<Key, Vec<f32>>>> = Mutex::new(None);

fn with_cache<T>(operation: impl FnOnce(&mut LruCache<Key, Vec<f32>>) -> T) -> T {
    let mut slot = VECTORS.lock().unwrap_or_else(PoisonError::into_inner);
    let cache = slot.get_or_insert_with(|| {
        LruCache::new(NonZeroUsize::new(CAPACITY).unwrap_or(NonZeroUsize::MIN))
    });
    operation(cache)
}

pub(super) fn get(key: &Key) -> Option<Vec<f32>> {
    with_cache(|cache| cache.get(key).cloned())
}

pub(super) fn put(key: Key, vector: &[f32]) {
    with_cache(|cache| {
        cache.put(key, vector.to_vec());
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cache is process-wide: `the_cache_is_bounded` evicts the whole
    /// LRU, which would drop the other test's entry between its `put` and
    /// `get` when both run on parallel test threads.
    static SERIAL: Mutex<()> = Mutex::new(());

    #[test]
    fn a_vector_is_returned_only_for_its_model_and_exact_text() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (
            "model-a".to_owned(),
            "urlaub fristen query-vectors-test".to_owned(),
        );
        put(key.clone(), &[0.25, -1.0]);
        assert_eq!(get(&key), Some(vec![0.25, -1.0]));
        let other_model = ("model-b".to_owned(), key.1.clone());
        assert_eq!(get(&other_model), None);
        let other_text = (key.0.clone(), format!("{} ", key.1));
        assert_eq!(get(&other_text), None);
    }

    #[test]
    fn the_cache_is_bounded() {
        let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        for i in 0..(CAPACITY + 8) {
            put(("bounded-model".to_owned(), format!("q{i}")), &[i as f32]);
        }
        assert!(with_cache(|cache| cache.len()) <= CAPACITY);
    }
}
