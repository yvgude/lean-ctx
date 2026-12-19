// SPDX-License-Identifier: Apache-2.0
//! The frontmatter title/description boost reaches the served ranking:
//! `ctx_search(action=semantic, mode=bm25)` over a markdown directory scores
//! the page whose title names the query higher once the boost is configured,
//! and answers exactly as before when it is 0.

use std::path::Path;

use lean_ctx::core::policy::runtime::TestPolicyOverride;

use crate::tools::CrpMode;

fn bm25(root: &Path, query: &str) -> String {
    super::handle_for_tool(
        "ctx_search",
        query,
        &root.to_string_lossy(),
        6,
        CrpMode::Off,
        None,
        None,
        Some("bm25"),
        None,
        None,
    )
}

/// (file name, score) of each hit of a non-compact `mode="bm25"` answer.
fn hits(answer: &str) -> Vec<(String, String)> {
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
            .unwrap_or_default();
        let file = lines
            .next()
            .and_then(|l| l.split_once(" :: "))
            .map(|(f, _)| f.rsplit(['/', '\\']).next().unwrap_or(f).to_owned())
            .unwrap_or_default();
        hits.push((file, score));
    }
    hits
}

/// A brain whose `release.md` names the query only in its title, while
/// `notes.md` repeats the query words in its body.
fn write_brain(root: &Path) {
    let pages = [
        (
            "release.md",
            "---\ntitle: Deploy rules\ndescription: How we ship to production\n---\n\n# Overview\n\nEvery change goes through review and a green pipeline first.\n",
        ),
        (
            "notes.md",
            "---\ntitle: Meeting notes\n---\n\n# Notes\n\nWe talked about deploy rules and the deploy window again.\n",
        ),
        (
            "holidays.md",
            "---\ntitle: Holidays\n---\n\n# Holidays\n\nTwenty five days a year.\n",
        ),
        (
            "lunch.md",
            "---\ntitle: Lunch menu\n---\n\n# Lunch\n\nSoup on Mondays.\n",
        ),
        (
            "printer.md",
            "---\ntitle: Printer setup\n---\n\n# Printer\n\nAdd the printer by its address.\n",
        ),
        (
            "wifi.md",
            "---\ntitle: Wifi access\n---\n\n# Wifi\n\nAsk the office for the guest password.\n",
        ),
    ];
    for (name, text) in pages {
        std::fs::write(root.join(name), text).unwrap();
    }
}

/// The bm25 answer for "deploy rules" with `[search] title_boost_bm25` set.
fn answer_with_boost(weight: &str) -> String {
    let _data = lean_ctx::core::data_dir::isolated_data_dir_with(|dir| {
        std::fs::write(
            dir.join("config.toml"),
            format!("memory_profile = \"low\"\n\n[search]\ntitle_boost_bm25 = {weight}\n"),
        )
        .unwrap();
    });
    let _policy = TestPolicyOverride::set(None);
    lean_ctx::core::bm25_index::clear_admitted_views();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    write_brain(&root);
    let answer = bm25(&root, "deploy rules");
    lean_ctx::core::bm25_index::clear_admitted_views();
    answer
}

#[test]
fn configured_title_boost_changes_the_served_bm25_ranking() {
    let off = hits(&answer_with_boost("0.0"));
    let on = hits(&answer_with_boost("4.0"));
    assert_eq!(
        on.first().map(|h| h.0.as_str()),
        Some("release.md"),
        "{on:?}"
    );
    let score = |hits: &[(String, String)], file: &str| {
        hits.iter()
            .find(|h| h.0 == file)
            .and_then(|h| h.1.parse::<f64>().ok())
    };
    let (Some(before), Some(after)) = (score(&off, "release.md"), score(&on, "release.md")) else {
        panic!("release.md must be found in both rankings: {off:?} / {on:?}");
    };
    assert!(after > before, "boosted score {after} must exceed {before}");
    assert_eq!(
        score(&off, "notes.md"),
        score(&on, "notes.md"),
        "a page without a title match keeps its score"
    );
}

#[test]
fn a_zero_boost_answers_byte_for_byte_as_no_boost() {
    let zero = answer_with_boost("0.0");
    let _data = lean_ctx::core::data_dir::isolated_data_dir_with(|dir| {
        std::fs::write(dir.join("config.toml"), "memory_profile = \"low\"\n").unwrap();
    });
    let _policy = TestPolicyOverride::set(None);
    lean_ctx::core::bm25_index::clear_admitted_views();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    write_brain(&root);
    let default = bm25(&root, "deploy rules");
    lean_ctx::core::bm25_index::clear_admitted_views();
    // The answer names its temp root; compare the ranked hits.
    assert_eq!(hits(&zero), hits(&default));
}
