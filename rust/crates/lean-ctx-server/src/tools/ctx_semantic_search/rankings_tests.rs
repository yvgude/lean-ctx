// SPDX-License-Identifier: Apache-2.0
//! Behaviour of the reused admitted view and of `mode="both"`: the text
//! modes answer exactly as before, a kept view never hides an edit, and
//! `both` returns each ranking as its own mode ranks it.

use std::path::{Path, PathBuf};

use lean_ctx::core::policy::runtime::TestPolicyOverride;
use serde_json::Value;

use crate::tools::CrpMode;

fn call(root: &Path, query: &str, mode: &str) -> String {
    super::handle_for_tool(
        "ctx_search",
        query,
        &root.to_string_lossy(),
        5,
        CrpMode::Off,
        None,
        None,
        Some(mode),
        None,
        None,
    )
}

/// An isolated data directory whose configuration keeps the embedding model
/// unloaded, so no test reaches for a model download.
fn data_dir_without_embeddings() -> lean_ctx::core::data_dir::IsolatedDataDir {
    lean_ctx::core::data_dir::isolated_data_dir_with(|dir| {
        std::fs::write(dir.join("config.toml"), "memory_profile = \"low\"\n").unwrap();
    })
}

fn brain(pages: usize) -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    super::perf_tests::write_brain(&root, pages);
    (temp, root)
}

/// (file, score) of each hit of a non-compact `mode="bm25"` answer.
fn text_hits(answer: &str) -> Vec<(String, String)> {
    let mut hits = Vec::new();
    let mut lines = answer.lines();
    while let Some(line) = lines.next() {
        let Some(rest) = line.strip_prefix("--- Result ") else {
            continue;
        };
        let score = rest
            .split_once("(score: ")
            .and_then(|(_, s)| s.split_once(')'))
            .map(|(s, _)| s.to_owned())
            .unwrap();
        let file = lines
            .next()
            .and_then(|l| l.split_once(" :: "))
            .map(|(f, _)| f.to_owned())
            .unwrap();
        hits.push((file, score));
    }
    hits
}

#[test]
fn bm25_answer_is_identical_with_and_without_a_kept_view() {
    let _data = data_dir_without_embeddings();
    let _policy = TestPolicyOverride::set(None);
    let (_temp, root) = brain(40);
    lean_ctx::core::bm25_index::clear_admitted_views();
    let cold = call(&root, "Urlaub Fristen", "bm25");
    let warm = call(&root, "Urlaub Fristen", "bm25");
    assert_eq!(
        cold, warm,
        "a kept view must answer byte for byte as a fresh one"
    );
    lean_ctx::core::bm25_index::clear_admitted_views();
    assert_eq!(cold, call(&root, "Urlaub Fristen", "bm25"));
    assert!(
        cold.starts_with("Semantic search (BM25): \"Urlaub Fristen\" (5 results from "),
        "{cold}"
    );
    assert_eq!(text_hits(&cold).len(), 5);
}

#[test]
fn an_edit_is_found_even_when_length_and_mtime_are_unchanged() {
    let _data = data_dir_without_embeddings();
    let _policy = TestPolicyOverride::set(None);
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let page = root.join("note.md");
    std::fs::write(root.join("other.md"), "# Other\n\nnothing related here\n").unwrap();
    std::fs::write(&page, "# Note\n\nqqcanaryalpha lives here\n").unwrap();
    assert!(call(&root, "qqcanaryalpha", "bm25").contains("note.md"));
    // Warm: the same sources again reuse the kept view.
    assert!(call(&root, "qqcanaryalpha", "bm25").contains("note.md"));

    let before = std::fs::metadata(&page).unwrap();
    std::fs::write(&page, "# Note\n\nqqcanaryomega lives here\n").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&page)
        .unwrap()
        .set_modified(before.modified().unwrap())
        .unwrap();
    let after = std::fs::metadata(&page).unwrap();
    assert_eq!(before.len(), after.len());
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());

    assert!(call(&root, "qqcanaryomega", "bm25").contains("note.md"));
    assert!(!call(&root, "qqcanaryalpha", "bm25").contains("note.md"));
}

#[test]
fn both_returns_the_bm25_ranking_with_raw_scores_and_a_dense_section() {
    let _data = data_dir_without_embeddings();
    let _policy = TestPolicyOverride::set(None);
    let (_temp, root) = brain(40);
    let text = call(&root, "Urlaub Fristen", "bm25");
    let both = call(&root, "Urlaub Fristen", "both");
    let doc: Value = serde_json::from_str(&both).expect("mode=both answers JSON");
    assert_eq!(doc["mode"], "both");
    assert_eq!(doc["query"], "Urlaub Fristen");
    assert_eq!(doc["top_k"], 5);

    let bm25 = doc["bm25"]["results"].as_array().unwrap();
    let expected = text_hits(&text);
    assert_eq!(bm25.len(), expected.len());
    let mut previous = f64::INFINITY;
    for (i, (hit, (file, score))) in bm25.iter().zip(&expected).enumerate() {
        assert_eq!(hit["rank"], i + 1);
        assert_eq!(hit["file"].as_str().unwrap(), file);
        let raw = hit["score"].as_f64().unwrap();
        assert_eq!(&format!("{raw:.2}"), score, "the raw score of the bm25 hit");
        assert!(raw <= previous);
        previous = raw;
        for key in ["symbol", "kind", "start_line", "end_line", "snippet"] {
            assert!(!hit[key].is_null(), "{key} missing");
        }
    }
    assert!(doc["bm25"]["indexed_chunks"].as_u64().unwrap() > 0);

    // No model here: the dense stage reports why instead of failing the call.
    let dense = &doc["dense"];
    assert!(
        dense["results"].is_array() || dense["error"].is_string(),
        "{dense}"
    );
    if let Some(error) = dense["error"].as_str() {
        assert!(
            error.contains("memory_profile=low") || error.contains("being built"),
            "{error}"
        );
    }

    // Deterministic (#498): the same call answers the same bytes.
    assert_eq!(both, call(&root, "Urlaub Fristen", "both"));
}

#[test]
fn both_is_withheld_under_content_policy_like_every_non_bm25_mode() {
    let _data = data_dir_without_embeddings();
    let _policy = TestPolicyOverride::set(Some(
        lean_ctx::core::policy::load(
            "name = \"search-test\"\nversion = \"1.0.0\"\ndescription = \"test\"\n",
        )
        .unwrap(),
    ));
    let (_temp, root) = brain(3);
    assert_eq!(call(&root, "Urlaub", "both"), super::admitted::UNSUPPORTED);
}
