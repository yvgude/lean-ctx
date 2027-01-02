// SPDX-License-Identifier: Apache-2.0
//! Unit tests for the semantic-search stack (moved verbatim in the split).

#[cfg(test)]
mod filter_tests {
    #[allow(clippy::wildcard_imports)]
    use super::super::*;

    #[test]
    fn filter_language_rust() {
        let f = SearchFilter::new(Some(&["rust".into()]), None).unwrap();
        assert!(f.matches("src/main.rs"));
        assert!(!f.matches("src/main.ts"));
    }

    #[test]
    fn filter_path_glob() {
        let f = SearchFilter::new(None, Some("rust/src/**")).unwrap();
        assert!(f.matches("rust/src/core/mod.rs"));
        assert!(!f.matches("website/src/pages/index.astro"));
    }
}

#[cfg(test)]
mod dense_availability_tests {
    #[allow(clippy::wildcard_imports)]
    use super::super::*;

    /// #1259: a project that never built embeddings must be reported as
    /// degraded, so the default path can say so instead of calling BM25 hits
    /// "semantic".
    #[test]
    fn missing_embeddings_bin_is_reported_as_degraded() {
        // Isolated data dir: vectors and config of other tests (or of the
        // machine) must not decide whether this fresh project has an index.
        let _data = lean_ctx::core::data_dir::isolated_data_dir();
        let dir = tempfile::tempdir().expect("project");
        let root = dir.path().canonicalize().expect("canonical root");
        assert_eq!(dense_index_missing(&root), cfg!(feature = "embeddings"));
    }

    /// A finished `build-semantic` makes hybrid the default mode; a
    /// resumable checkpoint (`embeddings.partial`) or no index keeps BM25.
    #[test]
    fn a_finished_dense_index_makes_hybrid_the_default() {
        let _data = lean_ctx::core::data_dir::isolated_data_dir();
        let dir = tempfile::tempdir().expect("project");
        let root = dir.path().canonicalize().expect("canonical root");
        assert!(!dense_index_ready(&root));

        lean_ctx::core::embedding_index::EmbeddingIndex::new(8)
            .save(&root)
            .expect("save vectors");
        assert_eq!(dense_index_ready(&root), cfg!(feature = "embeddings"));

        let marker = lean_ctx::core::index_namespace::vectors_dir(&root).join("embeddings.partial");
        std::fs::write(&marker, "3 9\n").expect("checkpoint marker");
        assert!(!dense_index_ready(&root));
        lean_ctx::core::embedding_index::clear_partial_marker(&root);
        assert_eq!(dense_index_ready(&root), cfg!(feature = "embeddings"));
    }

    /// The header shows the query as asked, never the glossary terms that
    /// were added for the ranking.
    #[test]
    fn the_header_echoes_the_asked_query() {
        let out =
            "Semantic search (Hybrid): \"Urlaub planen ferien\" (2 results)\nhit\n".to_string();
        assert_eq!(
            show_asked(out, "Urlaub planen ferien", "Urlaub planen"),
            "Semantic search (Hybrid): \"Urlaub planen\" (2 results)\nhit\n"
        );
        let same = "x \"q\"\n".to_string();
        assert_eq!(show_asked(same.clone(), "q", "q"), same);
    }
}

#[cfg(test)]
mod root_resolution_tests {
    #[allow(clippy::wildcard_imports)]
    use super::super::*;

    #[test]
    fn subdir_filter_scopes_results_to_subtree() {
        let f = SearchFilter::new(None, None)
            .unwrap()
            .with_subdir(Some("crate_a/src".to_string()));
        assert!(f.is_active());
        assert!(f.matches("crate_a/src/auth.rs"));
        assert!(f.matches("crate_a/src/nested/db.rs"));
        assert!(!f.matches("crate_b/src/auth.rs"));
        // Boundary: the prefix must be a whole path segment, not a substring.
        assert!(!f.matches("crate_a/src_extra/x.rs"));
        // Backslash input is normalized before matching.
        assert!(f.matches(r"crate_a\src\win.rs"));
    }

    #[test]
    fn subdir_filter_combines_with_extension_filter() {
        let f = SearchFilter::new(Some(&["rust".to_string()]), None)
            .unwrap()
            .with_subdir(Some("src".to_string()));
        assert!(f.matches("src/main.rs"));
        assert!(!f.matches("src/readme.md"), "wrong extension");
        assert!(!f.matches("docs/main.rs"), "outside subdir");
    }

    #[test]
    fn empty_subdir_is_no_scope() {
        let f = SearchFilter::new(None, None)
            .unwrap()
            .with_subdir(Some(String::new()));
        assert!(!f.is_active());
        assert!(f.matches("anything/here.rs"));
    }

    #[test]
    fn search_subdir_filter_derives_relative_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("a").join("b");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(search_subdir_filter(root, &sub).as_deref(), Some("a/b"));
        assert_eq!(search_subdir_filter(root, root), None);
        // A path that is not under root yields no scope.
        assert_eq!(search_subdir_filter(&sub, root), None);
    }

    #[test]
    fn resolve_search_root_promotes_subdir_to_project_root() {
        // #948: the index namespace is keyed on the project root; a subdir search
        // must resolve to that same root (and keep the subdir as a scope) instead
        // of hashing to a different, empty namespace.
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let root = lean_ctx::core::pathutil::safe_canonicalize_or_self(tmp.path());
        let sub = root.join("crate_a").join("src");
        std::fs::create_dir_all(&sub).unwrap();

        // Pin the project root so resolution is deterministic regardless of host
        // config; remove the env before asserting so a failure cannot leak it.
        lean_ctx::test_env::set_var("LEAN_CTX_PROJECT_ROOT", root.to_string_lossy().as_ref());
        let from_sub = resolve_search_root(&sub.to_string_lossy());
        let from_root = resolve_search_root(&root.to_string_lossy());
        lean_ctx::test_env::remove_var("LEAN_CTX_PROJECT_ROOT");

        let (resolved, subdir) = from_sub.unwrap();
        assert_eq!(resolved, root, "subdir must promote to the project root");
        assert_eq!(subdir.as_deref(), Some("crate_a/src"));

        let (resolved_root, subdir_root) = from_root.unwrap();
        assert_eq!(resolved_root, root);
        assert_eq!(subdir_root, None, "the root itself carries no subdir scope");
    }

    #[test]
    fn resolve_search_root_errors_on_missing_path() {
        assert!(resolve_search_root("/definitely/not/here/xyzzy-7f3a91").is_err());
    }

    #[test]
    fn a_pinned_root_does_not_claim_another_projects_path() {
        // #1875: with project A pinned, a search rooted in project B must hit
        // B's corpus — the pin used to win for every path.
        let _lock = lean_ctx::core::data_dir::test_env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let base = lean_ctx::core::pathutil::safe_canonicalize_or_self(tmp.path());
        let (a, b) = (base.join("project_a"), base.join("project_b"));
        for p in [&a, &b] {
            std::fs::create_dir_all(p.join(".git")).unwrap();
        }
        std::fs::create_dir_all(b.join("src")).unwrap();

        lean_ctx::test_env::set_var("LEAN_CTX_PROJECT_ROOT", a.to_string_lossy().as_ref());
        let from_b = resolve_search_root(&b.to_string_lossy());
        let from_b_sub = resolve_search_root(&b.join("src").to_string_lossy());
        let from_a = resolve_search_root(&a.to_string_lossy());
        lean_ctx::test_env::remove_var("LEAN_CTX_PROJECT_ROOT");

        assert_eq!(from_b.unwrap(), (b.clone(), None));
        assert_eq!(from_b_sub.unwrap(), (b, Some("src".to_string())));
        assert_eq!(from_a.unwrap(), (a, None), "paths inside the pin keep it");
    }

    #[test]
    fn request_authority_still_rejects_another_projects_path() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("authorized");
        let b = tmp.path().join("foreign");
        std::fs::create_dir_all(a.join("src")).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        lean_ctx::core::policy::runtime::REQUEST_PROJECT.sync_scope(
            std::cell::RefCell::new(Some(a.clone())),
            || {
                assert_eq!(
                    resolve_search_root(&a.join("src").to_string_lossy()).unwrap(),
                    (a.canonicalize().unwrap(), Some("src".into()))
                );
                assert_eq!(
                    resolve_search_root(&b.to_string_lossy()).unwrap_err(),
                    "source path is outside the request authority"
                );
            },
        );
    }

    /// I07/S03: the search query is remembered in the caller's own session.
    /// It was saved into the project's latest session — another agent's when
    /// that agent had saved last.
    #[test]
    fn the_search_query_lands_in_the_callers_session_not_the_latest() {
        use lean_ctx::core::session::SessionState;
        let _data = lean_ctx::core::data_dir::isolated_data_dir();
        let _community = lean_ctx::core::policy::runtime::TestPolicyOverride::set(None);
        let tmp = tempfile::tempdir().unwrap();
        let root = lean_ctx::core::pathutil::safe_canonicalize_or_self(tmp.path());
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(
            root.join("auth.rs"),
            "fn validate_token(token: &str) -> bool { true }\n",
        )
        .unwrap();
        let root_s = root.to_string_lossy().into_owned();

        let mut a1 = SessionState::new();
        a1.project_root = Some(root_s.clone());
        a1.save().unwrap();
        let mut a2 = SessionState::new();
        a2.project_root = Some(root_s.clone());
        let a2 = std::sync::Arc::new(tokio::sync::RwLock::new(a2));

        let search = || {
            handle_for_tool(
                "ctx_search",
                "validate token",
                &root_s,
                5,
                CrpMode::Off,
                None,
                None,
                Some("bm25"),
                None,
                None,
            )
        };
        lean_ctx::core::session::caller::scope(Some(a2.clone()), search);
        // Without a caller (CLI) nothing is written anywhere.
        search();

        let a1_stored = SessionState::load_by_id_for_project_root(&a1.id, &root_s)
            .unwrap()
            .unwrap();
        assert_eq!(a1_stored.last_semantic_query, None);
        assert_eq!(
            a2.try_read().unwrap().last_semantic_query.as_deref(),
            Some("validate token")
        );
    }
}

#[cfg(all(test, feature = "embeddings"))]
mod cold_start_guard_tests {
    #[allow(clippy::wildcard_imports)]
    use super::super::*;

    #[test]
    fn budget_zero_disables_guard() {
        // 0 = "always embed inline" (pre-#512 behavior), regardless of size.
        assert!(!exceeds_inline_embed_budget(1_000_000, 0));
    }

    #[test]
    fn budget_is_inclusive_and_triggers_above_threshold() {
        assert!(!exceeds_inline_embed_budget(0, 2000), "warm index: inline");
        assert!(
            !exceeds_inline_embed_budget(2000, 2000),
            "at the budget: still inline"
        );
        assert!(
            exceeds_inline_embed_budget(2001, 2000),
            "over the budget: degrade"
        );
    }

    #[test]
    fn default_threshold_positive_when_env_unset() {
        // With the env override unset the default must be a real, positive guard.
        if std::env::var_os("LEAN_CTX_HYBRID_INLINE_EMBED_MAX").is_none() {
            assert!(inline_embed_max_chunks() >= 1);
        }
    }

    /// gh-2282: after the first hybrid/dense search the resident index is
    /// shrunk to snippets. Those bodies hash as changed, so the pending count
    /// covers every chunk, yet `ensure_embeddings` only re-aligns them. The
    /// guard must let that search through instead of refusing it as a cold
    /// start.
    #[test]
    fn truncated_resident_index_is_never_a_cold_start() {
        use lean_ctx::core::bm25_index::{BM25Index, ChunkKind, CodeChunk};
        use std::fmt::Write as _;
        let chunks = inline_embed_max_chunks().min(5_000) + 1;
        let mut index = BM25Index::from_chunks_for_test(
            (0..chunks)
                .map(|i| CodeChunk {
                    input_origin: None,
                    file_path: format!("f{i}.rs"),
                    symbol_name: format!("f{i}"),
                    kind: ChunkKind::Function,
                    start_line: 1,
                    end_line: 12,
                    content: (0..12).fold(String::new(), |mut s, l| {
                        let _ = writeln!(s, "line {l}");
                        s
                    }),
                    tokens: vec![format!("f{i}")],
                    token_count: 1,
                })
                .collect(),
        );
        let mut embed_idx = EmbeddingIndex::new(8);
        let root = Path::new("/tmp/lean-ctx-no-such-project");
        if inline_embed_max_chunks() > 0 && inline_embed_max_chunks() < chunks {
            assert_eq!(
                cold_start_embed_guard(&mut embed_idx, root, &index),
                Some(chunks)
            );
        }
        index.shrink_resident_content_to_snippet(5);
        assert!(index.content_truncated);
        assert_eq!(cold_start_embed_guard(&mut embed_idx, root, &index), None);
    }

    #[test]
    fn dense_build_hint_always_points_at_the_cli_build() {
        let full = dense_build_hint(22_741, false);
        assert!(full.contains("lean-ctx index build-semantic"));
        assert!(full.contains("22741"));
        let compact = dense_build_hint(22_741, true);
        assert!(compact.contains("lean-ctx index build-semantic"));
        assert!(compact.contains("22741"));
    }
}

#[cfg(test)]
mod determinism_tests {
    #[allow(clippy::wildcard_imports)]
    use super::super::*;

    #[test]
    fn rrf_merge_hybrid_is_deterministic_on_ties() {
        let a = HybridResult {
            file_path: "a.rs".to_string(),
            symbol_name: "foo".to_string(),
            kind: lean_ctx::core::bm25_index::ChunkKind::Function,
            start_line: 1,
            end_line: 1,
            snippet: "a".to_string(),
            rrf_score: 0.0,
            bm25_score: None,
            dense_score: None,
            bm25_rank: None,
            dense_rank: None,
        };
        let b = HybridResult {
            file_path: "b.rs".to_string(),
            symbol_name: "foo".to_string(),
            kind: lean_ctx::core::bm25_index::ChunkKind::Function,
            start_line: 1,
            end_line: 1,
            snippet: "b".to_string(),
            rrf_score: 0.0,
            bm25_score: None,
            dense_score: None,
            bm25_rank: None,
            dense_rank: None,
        };

        // Two lists with swapped ranks yield identical RRF sums for a and b.
        let fused = rrf_merge_hybrid(
            vec![
                ("root".to_string(), vec![a.clone(), b.clone()]),
                ("root".to_string(), vec![b.clone(), a.clone()]),
            ],
            10,
        );

        assert_eq!(fused.len(), 2);
        assert_eq!(fused[0].file_path, "a.rs");
        assert_eq!(fused[1].file_path, "b.rs");
    }
}

#[cfg(test)]
mod dense_config_tests {
    use lean_ctx::core::hybrid_search::HybridConfig;

    /// #686: dense stays on by default — the flip is opt-in, no behavior change.
    #[test]
    fn dense_enabled_defaults_true() {
        assert!(HybridConfig::default().dense_enabled);
    }

    /// #686: `[search].dense_enabled = false` parses and leaves siblings at default.
    #[test]
    fn dense_enabled_deserializes_false() {
        let cfg: HybridConfig = toml::from_str("dense_enabled = false").unwrap();
        assert!(!cfg.dense_enabled);
        assert_eq!(cfg.bm25_candidates, 75);
        assert_eq!(cfg.splade_weight, 0.5);
    }
}

#[cfg(all(test, feature = "embeddings"))]
mod dense_toggle_tests {
    #[allow(clippy::wildcard_imports)]
    use super::super::*;
    use lean_ctx::core::bm25_index::{BM25Index, ChunkKind, CodeChunk, tokenize};
    use lean_ctx::core::hybrid_search::HybridConfig;

    fn small_index() -> BM25Index {
        BM25Index::from_chunks_for_test(vec![
            CodeChunk {
                input_origin: None,
                file_path: "auth.rs".into(),
                symbol_name: "validate_token".into(),
                kind: ChunkKind::Function,
                start_line: 1,
                end_line: 10,
                content: "fn validate_token(token: &str) -> bool { check_jwt_expiry(token) }"
                    .into(),
                tokens: tokenize("fn validate_token token str bool check_jwt_expiry token"),
                token_count: 0,
            },
            CodeChunk {
                input_origin: None,
                file_path: "db.rs".into(),
                symbol_name: "connect_database".into(),
                kind: ChunkKind::Function,
                start_line: 1,
                end_line: 5,
                content: "fn connect_database(url: &str) -> Pool { create_pool(url) }".into(),
                tokens: tokenize("fn connect_database url str Pool create_pool url"),
                token_count: 0,
            },
        ])
    }

    /// #686: the dense-disabled body ranks via BM25 (+ graph + rerank + SPLADE),
    /// emits a BM25 header, finds the lexical match, and crucially never loads the
    /// embedding engine or writes `embeddings.json` — the on-disk vector footprint
    /// and embed latency disappear.
    #[test]
    fn bm25_graph_search_ranks_without_embeddings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let index = small_index();
        let cfg = HybridConfig {
            dense_enabled: false,
            ..Default::default()
        };
        let filter = SearchFilter::new(None, None).unwrap();

        let out = bm25_graph_search(
            "jwt token validation",
            root,
            &index,
            5,
            false,
            &filter,
            &cfg,
        );

        assert!(
            out.contains("Semantic search (BM25"),
            "expected BM25 header, got: {out}"
        );
        assert!(
            out.contains("validate_token"),
            "expected lexical match, got: {out}"
        );
        assert!(
            !root.join("embeddings.json").exists(),
            "dense-disabled path must not persist embeddings.json"
        );
    }
}

#[cfg(test)]
mod session_boost_switch_tests {
    use super::super::multi_root::session_boost_disabled;

    #[test]
    fn session_boost_switch_accepts_documented_off_values() {
        for off in ["0", "false", "OFF", " no "] {
            assert!(session_boost_disabled(Some(off)), "{off:?} disables");
        }
        for on in ["1", "true", "", "yes"] {
            assert!(!session_boost_disabled(Some(on)), "{on:?} keeps the boost");
        }
        assert!(!session_boost_disabled(None), "unset keeps the boost");
    }
}

#[cfg(all(test, feature = "embeddings"))]
mod pressure_wait_tests {
    use super::super::dense::wait_for_pressure_to_clear;
    use std::cell::Cell;
    use std::time::Duration;

    #[test]
    fn no_pressure_returns_immediately() {
        assert!(wait_for_pressure_to_clear(
            || false,
            Duration::from_secs(5),
            Duration::from_secs(5)
        ));
    }

    #[test]
    fn short_spike_clears_within_the_wait() {
        let calls = Cell::new(0u32);
        let cleared = wait_for_pressure_to_clear(
            || {
                calls.set(calls.get() + 1);
                calls.get() < 3
            },
            Duration::from_secs(5),
            Duration::from_millis(1),
        );
        assert!(cleared);
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn lasting_pressure_gives_up_after_the_wait() {
        let start = std::time::Instant::now();
        assert!(!wait_for_pressure_to_clear(
            || true,
            Duration::from_millis(30),
            Duration::from_millis(5)
        ));
        assert!(start.elapsed() >= Duration::from_millis(30));
    }
}

/// A hybrid run that degraded (no vectors) must not shrink the resident
/// index, and a resident index shrunk without vectors must be reloaded with
/// full bodies instead of failing every later query.
#[cfg(all(test, feature = "embeddings"))]
mod truncated_resident_tests {
    #[allow(clippy::wildcard_imports)]
    use super::super::*;
    use lean_ctx::core::bm25_cache::{Bm25CacheEntry, SharedBm25Cache};
    use lean_ctx::core::bm25_index::{ChunkKind, CodeChunk};
    use std::sync::{Arc, Mutex};

    fn full_index() -> BM25Index {
        BM25Index::from_chunks_for_test(
            (0..4)
                .map(|i| CodeChunk {
                    input_origin: None,
                    file_path: format!("f{i}.md"),
                    symbol_name: format!("f{i}"),
                    kind: ChunkKind::Function,
                    start_line: 1,
                    end_line: 12,
                    content: "line\n".repeat(12),
                    tokens: vec![format!("f{i}")],
                    token_count: 1,
                })
                .collect(),
        )
    }

    fn resident(root: &Path, index: &Arc<BM25Index>) -> SharedBm25Cache {
        let cache: SharedBm25Cache = Arc::new(Mutex::new(Some(Bm25CacheEntry {
            root: root.to_path_buf(),
            index: Arc::clone(index),
            loaded_at: std::time::Instant::now(),
            fingerprint: lean_ctx::core::bm25_cache::IndexFingerprint::default(),
        })));
        set_thread_cache(Arc::clone(&cache));
        cache
    }

    fn cached(cache: &SharedBm25Cache) -> Option<Arc<BM25Index>> {
        cache
            .lock()
            .unwrap()
            .as_ref()
            .map(|entry| Arc::clone(&entry.index))
    }

    /// Mirrors the decision order of `hybrid_search_mode`: no persisted
    /// vectors, so the cold-start guard degrades to BM25.
    fn degraded_hybrid(embed_idx: &EmbeddingIndex) -> impl Fn(&BM25Index) -> DenseRun + '_ {
        move |idx| {
            if truncated_resident_without_vectors(embed_idx, idx) {
                DenseRun::TruncatedUnaligned
            } else {
                DenseRun::Unaligned("bm25 fallback".to_string())
            }
        }
    }

    #[test]
    fn degraded_run_keeps_full_resident_bodies() {
        let root = Path::new("/tmp/lean-ctx-truncated-resident-a");
        let cache = resident(root, &Arc::new(full_index()));
        let embed_idx = EmbeddingIndex::new(8);
        for _ in 0..2 {
            let index = cached(&cache).unwrap();
            let out = run_dense_mode(root, index, degraded_hybrid(&embed_idx), || {
                unreachable!("a full-body index needs no reload")
            });
            assert_eq!(out, "bm25 fallback");
            assert!(!cached(&cache).unwrap().content_truncated);
        }
    }

    #[test]
    fn truncated_index_without_vectors_reloads_full_bodies() {
        let root = Path::new("/tmp/lean-ctx-truncated-resident-b");
        let mut shrunk = full_index();
        shrunk.shrink_resident_content_to_snippet(5);
        let cache = resident(root, &Arc::new(shrunk));
        let embed_idx = EmbeddingIndex::new(8);
        let index = cached(&cache).unwrap();
        let out = run_dense_mode(root, index, degraded_hybrid(&embed_idx), || {
            Bm25LoadResult::Ready(Arc::new(full_index()))
        });
        assert_eq!(out, "bm25 fallback");
        assert!(cached(&cache).is_none(), "the shrunk entry is evicted");
    }

    #[test]
    fn aligned_run_shrinks_and_second_query_still_aligns() {
        let root = Path::new("/tmp/lean-ctx-truncated-resident-c");
        let full = full_index();
        let mut embed_idx = EmbeddingIndex::new(8);
        let vectors: Vec<(usize, Vec<f32>)> =
            (0..full.chunks.len()).map(|i| (i, vec![0.5; 8])).collect();
        let files: Vec<String> = full.chunks.iter().map(|c| c.file_path.clone()).collect();
        embed_idx.update(&full.chunks, &vectors, &files, None);
        let cache = resident(root, &Arc::new(full));
        let aligned = |idx: &BM25Index| {
            if truncated_resident_without_vectors(&embed_idx, idx) {
                DenseRun::TruncatedUnaligned
            } else {
                DenseRun::Aligned("dense".to_string())
            }
        };
        for _ in 0..2 {
            let index = cached(&cache).unwrap();
            let out = run_dense_mode(root, index, aligned, || {
                unreachable!("vectors cover the shrunk index")
            });
            assert_eq!(out, "dense");
            assert!(cached(&cache).unwrap().content_truncated);
        }
    }
}

#[cfg(test)]
mod incomplete_index_tests {
    #[allow(clippy::wildcard_imports)]
    use super::super::*;
    use lean_ctx::core::bm25_index::INCOMPLETE_INDEX_NOTE;

    #[test]
    fn only_a_complete_saved_reindex_reads_as_success() {
        let root = Path::new("/project");
        let mut index = BM25Index::default();
        let persisted = || {
            Ok(Some(SaveOutcome::Persisted {
                compressed_bytes: 1,
            }))
        };
        assert_eq!(
            reindex_answer(root, &index, &persisted()),
            "Reindexed /project: 0 files, 0 chunks"
        );
        let refused = Ok(Some(SaveOutcome::SkippedTooLarge {
            compressed_bytes: 2,
            limit_bytes: 1,
        }));
        let failed = Err(std::io::Error::other("disk full"));
        assert!(reindex_answer(root, &index, &failed).contains("disk full"));
        for outcome in [refused, failed, Ok(None)] {
            assert!(reindex_answer(root, &index, &outcome).starts_with("ERR:"));
        }
        index.build_stopped = true;
        assert!(reindex_answer(root, &index, &persisted()).starts_with("ERR:"));
    }

    #[test]
    fn an_answer_ends_with_the_note_but_an_error_stays_as_it_is() {
        let note = Some(INCOMPLETE_INDEX_NOTE);
        assert_eq!(
            with_note("hit".into(), note),
            format!("hit\n\n{INCOMPLETE_INDEX_NOTE}\n")
        );
        assert_eq!(with_note("ERR: no".into(), note), "ERR: no");
        assert_eq!(with_note("hit".into(), None), "hit");
    }
}

/// GH #2365: results print `/`, a Windows index holds `\\`.
#[test]
fn find_related_accepts_every_spelling_of_an_indexed_path() {
    let roots = ["//?/C:/work/repo", "/private/tmp/repo/"];
    for spelling in [
        "src/auth.rs",
        "src\\auth.rs",
        "./src/auth.rs",
        ".\\src\\auth.rs",
        "C:\\work\\repo\\src\\auth.rs",
        "/private/tmp/repo/src/auth.rs",
    ] {
        assert_eq!(super::index_relative(spelling, &roots), "src/auth.rs");
    }
    // A sibling folder that only shares the prefix is another file.
    assert_eq!(
        super::index_relative("/private/tmp/repo2/a.rs", &roots),
        "/private/tmp/repo2/a.rs"
    );
}
