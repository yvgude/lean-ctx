// SPDX-License-Identifier: Apache-2.0
//! Dense title boost: a markdown page's frontmatter `title` and
//! `description` (`bm25_index::page_fields`) compete with its chunks in
//! `mode=dense`. The best-ranked chunk of each page scores the larger of its
//! own similarity and `weight × cos(query, title + description)`. Weight 0
//! (`[search] title_boost_dense`, `LEAN_CTX_SEARCH_TITLE_BOOST_DENSE`) keeps
//! today's ranking. Only pages already among the gated candidates move; no
//! chunk is added, so the boost cannot bypass the source gate.

use lean_ctx::core::bm25_index::BM25Index;
use lean_ctx::core::hybrid_search::HybridResult;

/// Candidates the dense search returns before the boost reorders and cuts
/// them to `top_k`, so a page whose title matches but whose chunks rank just
/// below the cut can still move up. Weight 0 keeps `base`.
pub(crate) fn candidate_k(base: usize, top_k: usize, weight: f64) -> usize {
    if weight <= 0.0 {
        return base;
    }
    base.max(top_k.saturating_mul(8)).max(48)
}

/// Raises the best chunk of each page to `weight × title_similarity` when
/// that is larger, then sorts by score (ties: path, start line). `title_sim`
/// gives the query similarity of a page's title text, `None` when it has no
/// vector. Weight 0 or no page fields leave `results` untouched.
pub(crate) fn apply(
    results: &mut [HybridResult],
    index: &BM25Index,
    weight: f64,
    mut title_sim: impl FnMut(&str) -> Option<f32>,
) {
    if weight <= 0.0 || index.page_fields.is_empty() {
        return;
    }
    let mut seen = std::collections::HashSet::new();
    let mut boosted = false;
    for result in results.iter_mut() {
        let Some(fields) = index.page_fields.get(&result.file_path) else {
            continue;
        };
        if !seen.insert(result.file_path.clone()) {
            continue;
        }
        let Some(sim) = title_sim(&fields.text()) else {
            continue;
        };
        let candidate = (weight * f64::from(sim)) as f32;
        let current = result.dense_score.unwrap_or(result.rrf_score as f32);
        if candidate > current {
            result.dense_score = Some(candidate);
            result.rrf_score = f64::from(candidate);
            boosted = true;
        }
    }
    if boosted {
        results.sort_by(|a, b| {
            b.rrf_score
                .partial_cmp(&a.rrf_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.file_path.cmp(&b.file_path))
                .then_with(|| a.start_line.cmp(&b.start_line))
        });
    }
}

/// Title vectors of the running process, keyed by the engine identity and
/// the exact title text. Not persisted: the first query after a start embeds
/// the titles of the pages among its candidates once.
#[cfg(feature = "embeddings")]
pub(crate) mod vectors {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    use lean_ctx::core::embeddings::EmbeddingEngine;

    const MAX_ENTRIES: usize = 8192;

    type Key = (String, String);

    fn cache() -> &'static Mutex<HashMap<Key, Vec<f32>>> {
        static CACHE: OnceLock<Mutex<HashMap<Key, Vec<f32>>>> = OnceLock::new();
        CACHE.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// The vectors of `texts` (document side), embedding only those not yet
    /// cached, in one batch. A failed batch yields no vectors.
    pub(crate) fn for_texts(
        engine: &EmbeddingEngine,
        texts: &[String],
    ) -> HashMap<String, Vec<f32>> {
        let identity = engine.index_identity();
        let mut out = HashMap::new();
        let mut missing: Vec<&str> = Vec::new();
        if let Ok(guard) = cache().lock() {
            for text in texts {
                match guard.get(&(identity.clone(), text.clone())) {
                    Some(v) => {
                        out.insert(text.clone(), v.clone());
                    }
                    None if !missing.contains(&text.as_str()) => missing.push(text),
                    None => {}
                }
            }
        }
        if missing.is_empty() {
            return out;
        }
        let Ok(embedded) = engine.embed_batch(&missing) else {
            return out;
        };
        if let Ok(mut guard) = cache().lock() {
            if guard.len() + missing.len() > MAX_ENTRIES {
                guard.clear();
            }
            for (text, vector) in missing.iter().zip(embedded) {
                guard.insert((identity.clone(), (*text).to_owned()), vector.clone());
                out.insert((*text).to_owned(), vector);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lean_ctx::core::bm25_index::ChunkKind;
    use lean_ctx::core::bm25_index::page_fields::PageFields;

    fn hit(path: &str, start: usize, score: f32) -> HybridResult {
        HybridResult {
            file_path: path.into(),
            symbol_name: String::new(),
            kind: ChunkKind::Other,
            start_line: start,
            end_line: start + 5,
            snippet: String::new(),
            rrf_score: f64::from(score),
            bm25_score: None,
            dense_score: Some(score),
            bm25_rank: None,
            dense_rank: None,
        }
    }

    fn index_with_title(path: &str, title: &str) -> BM25Index {
        let mut index = BM25Index::new();
        index.page_fields.insert(
            path.into(),
            PageFields {
                title: title.into(),
                description: String::new(),
            },
        );
        index
    }

    fn order(results: &[HybridResult]) -> Vec<(String, usize)> {
        results
            .iter()
            .map(|r| (r.file_path.clone(), r.start_line))
            .collect()
    }

    #[test]
    fn weight_zero_keeps_ranking() {
        let index = index_with_title("b.md", "Holidays");
        let mut results = vec![hit("a.md", 0, 0.6), hit("b.md", 10, 0.5)];
        let before = order(&results);
        apply(&mut results, &index, 0.0, |_| Some(0.99));
        assert_eq!(order(&results), before);
        assert_eq!(results[1].dense_score, Some(0.5));
        assert_eq!(candidate_k(6, 6, 0.0), 6);
    }

    #[test]
    fn title_match_moves_page_above_body_only_match() {
        let index = index_with_title("b.md", "Holidays");
        let mut results = vec![
            hit("a.md", 0, 0.6),
            hit("b.md", 10, 0.5),
            hit("b.md", 30, 0.4),
        ];
        apply(&mut results, &index, 1.0, |text| {
            assert_eq!(text, "Holidays");
            Some(0.8)
        });
        assert_eq!(
            order(&results),
            vec![("b.md".into(), 10), ("a.md".into(), 0), ("b.md".into(), 30)]
        );
        assert_eq!(results[0].dense_score, Some(0.8));
        assert!(candidate_k(6, 6, 1.0) >= 48);
    }

    #[test]
    fn weaker_title_never_lowers_a_chunk() {
        let index = index_with_title("a.md", "Unrelated");
        let mut results = vec![hit("a.md", 0, 0.7), hit("b.md", 0, 0.6)];
        apply(&mut results, &index, 1.0, |_| Some(0.2));
        assert_eq!(results[0].dense_score, Some(0.7));
        assert_eq!(order(&results)[0].0, "a.md");
    }
}
