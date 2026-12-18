// SPDX-License-Identifier: Apache-2.0
//! Latency probe of `ctx_search action=semantic` on a markdown brain of 521
//! small pages, the shape GTS calls over a persistent MCP process. Ignored by
//! default; run with
//! `cargo test -p lean-ctx-server --lib semantic_latency -- --ignored --nocapture`.

use std::path::Path;
use std::time::{Duration, Instant};

use lean_ctx::core::bm25_index::BM25Index;
use lean_ctx::core::policy::runtime::{TestPolicyOverride, with_project_source_view};

const PAGES: usize = 521;
const ROUNDS: usize = 8;

fn rounds() -> usize {
    std::env::var("LEAN_CTX_PERF_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(ROUNDS)
}

const TOPICS: &[&str] = &[
    "Urlaub",
    "Ferien",
    "Spesen",
    "Lohn",
    "Kunde",
    "Projekt",
    "Vertrag",
    "Rechnung",
    "Server",
    "Backup",
    "Onboarding",
    "Offerte",
    "Mahnung",
    "Zeiterfassung",
    "Pikett",
    "Lizenz",
];

pub(super) fn write_brain(root: &Path, pages: usize) {
    for i in 0..pages {
        let topic = TOPICS[i % TOPICS.len()];
        let other = TOPICS[(i * 7 + 3) % TOPICS.len()];
        let dir = root.join(format!("cat{}", i % 12));
        std::fs::create_dir_all(&dir).unwrap();
        let body = format!(
            "---\ntitle: {topic} Regel {i}\ndescription: Wie {topic} und {other} \
             zusammenhaengen, Fall {i}\n---\n# {topic} Regel {i}\n\n\
             Diese Seite beschreibt {topic} im Zusammenhang mit {other}. Fall {i} \
             nennt die Ausnahmen, Fristen und Zustaendigkeiten.\n\n\
             ## Ablauf\n\n- Antrag stellen fuer {topic}\n- Pruefung durch das Team\n\
             - Freigabe und Ablage im Archiv {i}\n\n## Hinweise\n\n\
             Bei Fragen zu {other} hilft die Stelle {i}. Siehe auch {topic}.\n"
        );
        std::fs::write(dir.join(format!("page-{i:04}.md")), body).unwrap();
    }
}

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

#[test]
#[ignore = "latency probe; run explicitly with --ignored --nocapture"]
fn semantic_latency_bm25_on_a_521_page_brain() {
    let _data = lean_ctx::core::data_dir::isolated_data_dir();
    let _policy = TestPolicyOverride::set(None);
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    write_brain(&root, PAGES);
    // A persisted index exists, as after `lean-ctx index build`.
    BM25Index::build_from_directory(&root).save(&root).unwrap();
    let path = root.to_string_lossy().into_owned();
    let filter = super::SearchFilter::new(None, None).unwrap();

    let mut stages: Vec<(&str, Vec<Duration>)> = vec![
        ("tool call mode=bm25 (end to end)", Vec::new()),
        ("  fresh admitted view", Vec::new()),
        ("  persisted index load", Vec::new()),
        ("  glossary expansion", Vec::new()),
        ("  bm25 ranking", Vec::new()),
        ("  walk+chunk+build, raw reads (no gate)", Vec::new()),
    ];
    let mut last = String::new();
    for _ in 0..rounds() {
        let started = Instant::now();
        last = super::handle_for_tool(
            "ctx_search",
            "Urlaub Fristen Ausnahmen",
            &path,
            10,
            crate::tools::CrpMode::Off,
            None,
            None,
            Some("bm25"),
            None,
            None,
        );
        stages[0].1.push(started.elapsed());

        with_project_source_view(&path, || {
            let started = Instant::now();
            let index = super::admitted::fresh_index(&root, &filter, "ctx_search").unwrap();
            stages[1].1.push(started.elapsed());
            let started = Instant::now();
            let _ = BM25Index::load(&root);
            stages[2].1.push(started.elapsed());
            let started = Instant::now();
            let _ = lean_ctx::core::providers::vault_pages::glossary::expand_query_with_local(
                &index,
                &root,
                "Urlaub Fristen Ausnahmen",
            );
            stages[3].1.push(started.elapsed());
            let started = Instant::now();
            let _ = index.search("Urlaub Fristen Ausnahmen", 10);
            stages[4].1.push(started.elapsed());
            let started = Instant::now();
            let _ = BM25Index::build_from_admitted_sources(&root, None, &|_| true, |rel| {
                Ok(std::fs::read_to_string(root.join(rel)).ok())
            });
            stages[5].1.push(started.elapsed());
        })
        .unwrap();
    }
    assert!(last.contains("page-"), "{last}");
    eprintln!(
        "semantic latency, {PAGES} pages, median of {} rounds:",
        rounds()
    );
    for (name, samples) in stages {
        eprintln!("{name:<40} {:>8.1} ms", ms(median(samples)));
    }
}
