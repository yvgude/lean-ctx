// SPDX-License-Identifier: Apache-2.0
use std::path::{Path, PathBuf};

use super::index::{PassReport, index_snapshot};
use super::*;
use crate::core::bm25_index::{BM25Index, SearchResult};

const VAULT: &str = "pl_test_vault";

/// A page as the GTS bridge renders it (`renderPage`/`renderTombstone`)
/// and the replica returns it (`# title\n` + section bodies).
fn gts_page(id: &str, title: &str, version: &str, body: &str, deleted: bool) -> VaultPage {
    let instance = id.split('.').next().unwrap();
    let mut meta = serde_json::json!({
        "v": 1,
        "id": id,
        "instance": instance,
        "category": "slow",
        "version": version,
        "frontmatter": {"title": title, "owner": "zirkonblau"},
        "body_sha256": blake3::hash(body.as_bytes()).to_hex().to_string(),
    });
    if deleted {
        meta["deleted"] = serde_json::Value::Bool(true);
    }
    let slug = format!("gts/{}", id.replace('.', "/"));
    VaultPage {
        slug,
        title: title.to_owned(),
        markdown: format!("# {title}\n\n{body}\n\n## GTS-Metadaten\n\n```gts-meta\n{meta}\n```\n"),
    }
}

fn snapshot(pages: Vec<VaultPage>) -> Option<VaultSnapshot> {
    Some(VaultSnapshot {
        vault: VAULT.into(),
        pages,
    })
}

struct Project {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("project");
        let root = dir.path().canonicalize().expect("canonical root");
        Self { _dir: dir, root }
    }

    fn text(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }

    fn pass(&self, snapshot: Option<VaultSnapshot>) -> PassReport {
        index_snapshot(&self.text(), snapshot).expect("pass ran")
    }

    /// What `ctx_semantic_search` (bm25) serves: the request view built
    /// from the files, plus the stored external chunks the gate admits now.
    fn search(&self, query: &str) -> Vec<SearchResult> {
        let stored = BM25Index::load(&self.root)
            .unwrap_or_else(|| BM25Index::build_from_directory(&self.root));
        BM25Index::build_from_directory(&self.root)
            .with_served_external_from(&stored, &self.root)
            .search(query, 10)
    }

    fn stored_vault_chunks(&self) -> Vec<(String, String)> {
        BM25Index::load(&self.root)
            .map(|index| {
                index
                    .chunks
                    .iter()
                    .filter(|c| c.file_path.starts_with("vault://"))
                    .map(|c| (c.file_path.clone(), c.content.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn hits_page(hits: &[SearchResult], slug: &str) -> bool {
    hits.iter()
        .any(|h| h.file_path.contains(&format!("/pages/{slug}#L")))
}

const DEPLOY_BODY: &str = "Vor jedem Deploy die Quarzlampe pruefen.\nDanach den Kanal informieren.\n\n## Rollback\n\nBei Fehlern sofort auf die vorige Version zurueck.";

#[test]
fn a_body_passage_is_found_with_slug_citation_and_lines_and_the_meta_block_is_not_indexed() {
    let _data = crate::core::data_dir::isolated_data_dir();
    let _community = crate::core::policy::runtime::TestPolicyOverride::set(None);
    let project = Project::new();
    let page = gts_page(
        "kuble.slow.deploy-regeln",
        "Deploy-Regeln",
        "v1",
        DEPLOY_BODY,
        false,
    );
    let report = project.pass(snapshot(vec![page]));
    assert_eq!(report.indexed, vec!["gts/kuble/slow/deploy-regeln"]);

    let hits = project.search("quarzlampe");
    let hit = hits
        .iter()
        .find(|h| h.file_path.starts_with("vault://"))
        .unwrap_or_else(|| panic!("body passage not found: {hits:?}"));
    // Lines of the page markdown: 1 is `# Deploy-Regeln`, the body starts at 3.
    assert!(
        hit.file_path
            .ends_with("/pages/gts/kuble/slow/deploy-regeln#L3-4"),
        "{}",
        hit.file_path
    );
    assert!(
        hit.symbol_name.contains("kuble.slow.deploy-regeln")
            && hit.symbol_name.contains("lines 3-4"),
        "citation by meta.id with the line range: {}",
        hit.symbol_name
    );
    let rollback = project.search("vorige version zurueck");
    assert!(
        rollback
            .iter()
            .any(|h| h.file_path.ends_with("deploy-regeln#L6-8")
                && h.symbol_name.contains("Rollback")),
        "{rollback:?}"
    );

    // Nothing of the metadata section is indexed or found.
    assert!(
        project
            .search("zirkonblau")
            .iter()
            .all(|h| !h.file_path.starts_with("vault://"))
    );
    let stored = project.stored_vault_chunks();
    assert!(!stored.is_empty());
    for (path, content) in &stored {
        assert!(
            !content.contains("GTS-Metadaten")
                && !content.contains("gts-meta")
                && !content.contains("body_sha256"),
            "{path} carries the meta block: {content}"
        );
    }
}

#[test]
fn a_withdrawn_page_is_never_found_and_leaves_the_index_it_was_in() {
    let _data = crate::core::data_dir::isolated_data_dir();
    let _community = crate::core::policy::runtime::TestPolicyOverride::set(None);
    let project = Project::new();
    let slug = "gts/kuble/slow/deploy-regeln";
    let live = gts_page(
        "kuble.slow.deploy-regeln",
        "Deploy-Regeln",
        "v1",
        DEPLOY_BODY,
        false,
    );
    project.pass(snapshot(vec![live]));
    assert!(hits_page(&project.search("quarzlampe"), slug));

    // The bridge withdraws the brain: a tombstone with `deleted: true`.
    let tombstone = gts_page(
        "kuble.slow.deploy-regeln",
        "Zurückgezogen: kuble.slow.deploy-regeln",
        "v2",
        "Dieses Brain ist in GTS nicht mehr geteilt. Quarzlampe.",
        true,
    );
    let report = project.pass(snapshot(vec![tombstone.clone()]));
    assert_eq!(report.removed, vec![slug]);
    assert!(report.indexed.is_empty());
    assert!(!hits_page(&project.search("quarzlampe"), slug));
    assert!(project.stored_vault_chunks().is_empty());

    // A tombstone seen first is never indexed either.
    let fresh = Project::new();
    let report = fresh.pass(snapshot(vec![tombstone]));
    assert!(report.indexed.is_empty());
    assert!(fresh.stored_vault_chunks().is_empty());
}

#[test]
fn an_unchanged_version_is_not_indexed_again() {
    let _data = crate::core::data_dir::isolated_data_dir();
    let _community = crate::core::policy::runtime::TestPolicyOverride::set(None);
    let project = Project::new();
    let slug = "gts/kuble/slow/deploy-regeln";
    let page = gts_page(
        "kuble.slow.deploy-regeln",
        "Deploy-Regeln",
        "v1",
        DEPLOY_BODY,
        false,
    );
    let first = project.pass(snapshot(vec![page.clone()]));
    assert_eq!(first.indexed, vec![slug]);

    let again = project.pass(snapshot(vec![page.clone()]));
    assert_eq!(
        again,
        PassReport {
            unchanged: 1,
            ..PassReport::default()
        }
    );

    // Same version and body_sha256 with other text: the revision decides,
    // so the stored passage stays as it was.
    let mut same_revision = page.clone();
    same_revision.markdown = same_revision.markdown.replace("Quarzlampe", "Saphirlampe");
    let report = project.pass(snapshot(vec![same_revision]));
    assert!(report.indexed.is_empty());
    assert!(hits_page(&project.search("quarzlampe"), slug));
    assert!(!hits_page(&project.search("saphirlampe"), slug));

    // A new version is indexed again and replaces its passages.
    let body = DEPLOY_BODY.replace("Quarzlampe", "Saphirlampe");
    let next = gts_page(
        "kuble.slow.deploy-regeln",
        "Deploy-Regeln",
        "v2",
        &body,
        false,
    );
    let report = project.pass(snapshot(vec![next]));
    assert_eq!(report.indexed, vec![slug]);
    assert!(hits_page(&project.search("saphirlampe"), slug));
    assert!(!hits_page(&project.search("quarzlampe"), slug));
}

#[test]
fn a_page_dropped_from_the_replica_leaves_the_index_and_unlinking_forgets_all() {
    let _data = crate::core::data_dir::isolated_data_dir();
    let _community = crate::core::policy::runtime::TestPolicyOverride::set(None);
    let project = Project::new();
    let deploy = gts_page(
        "kuble.slow.deploy-regeln",
        "Deploy-Regeln",
        "v1",
        DEPLOY_BODY,
        false,
    );
    let other = gts_page(
        "kuble.slow.backup",
        "Backup",
        "v1",
        "Das Backup laeuft nachts um zwei Uhr auf Basaltspeicher.",
        false,
    );
    project.pass(snapshot(vec![deploy.clone(), other.clone()]));
    assert!(hits_page(
        &project.search("basaltspeicher"),
        "gts/kuble/slow/backup"
    ));

    let report = project.pass(snapshot(vec![deploy]));
    assert_eq!(report.removed, vec!["gts/kuble/slow/backup"]);
    assert_eq!(report.unchanged, 1);
    assert!(!hits_page(
        &project.search("basaltspeicher"),
        "gts/kuble/slow/backup"
    ));
    assert!(hits_page(
        &project.search("quarzlampe"),
        "gts/kuble/slow/deploy-regeln"
    ));

    // The checkout is unlinked: every vault passage goes.
    let report = project.pass(None);
    assert_eq!(report.removed, vec!["gts/kuble/slow/deploy-regeln"]);
    assert!(project.stored_vault_chunks().is_empty());
    // Nothing left to forget: no store write at all.
    assert_eq!(project.pass(None), PassReport::default());
}

#[test]
fn passages_follow_sections_skip_fenced_hashes_and_cut_long_sections() {
    let mut text = String::from("# T\n\nIntro\n```\n# not a heading\n```\n## A\nalpha\n\n");
    for i in 0..45 {
        text.push_str(&format!("line {i}\n"));
    }
    let got = passages(&text, None);
    let spans: Vec<(usize, usize, Option<&str>)> = got
        .iter()
        .map(|p| (p.first, p.last, p.heading.as_deref()))
        .collect();
    assert_eq!(
        spans,
        vec![(3, 6, None), (7, 46, Some("A")), (47, 54, Some("A"))]
    );
    assert_eq!(got[0].text, "Intro\n```\n# not a heading\n```");
    // The bridge's "no content" body is no passage.
    assert!(passages("# T\n\n(ohne Inhalt)\n", Some("(ohne Inhalt)")).is_empty());
}

#[test]
fn a_plain_page_is_indexed_whole_cited_by_slug_and_revised_by_its_text() {
    let page = VaultPage {
        slug: "runbooks/deploy".into(),
        title: "Deploy".into(),
        markdown: "# Deploy\n\nStep one.\n".into(),
    };
    let entry = page_entry(&page);
    assert!(!entry.deleted);
    assert!(entry.revision.starts_with("md:"));
    assert_eq!(entry.items.len(), 1);
    assert_eq!(entry.items[0].id, "runbooks/deploy#L3-3");
    assert_eq!(entry.items[0].labels, vec!["runbooks/deploy"]);
    assert_eq!(slug_of_item(&entry.items[0].id), "runbooks/deploy");

    // A GTS section whose meta does not parse is still never indexed.
    let broken = VaultPage {
        markdown: "# Deploy\n\nStep one.\n\n## GTS-Metadaten\n\n```gts-meta\n{oops\n```\n".into(),
        ..page
    };
    let entry = page_entry(&broken);
    assert!(
        entry
            .items
            .iter()
            .all(|i| !i.body.as_deref().unwrap_or("").contains("gts-meta"))
    );
    assert_eq!(entry.items.len(), 1);
}

#[test]
fn the_binding_is_per_checkout_and_vault_and_reacquisition_needs_the_replica() {
    let a = binding(Path::new("/tmp/a"), VAULT);
    assert_eq!(a.len(), 64);
    assert_ne!(a, binding(Path::new("/tmp/b"), VAULT));
    assert_ne!(a, binding(Path::new("/tmp/a"), "pl_other"));
    let page = gts_page("kuble.slow.x", "X", "v1", "Body.", false);
    let provider =
        VaultPagesProvider::with_snapshot(Path::new("/tmp/a"), snapshot(vec![page]).unwrap());
    assert_eq!(
        provider.reuse_binding(PAGES, &ProviderParams::default()),
        Some(a)
    );
    assert_eq!(
        provider.reuse_binding("other", &ProviderParams::default()),
        None
    );
    let listed = provider.execute(PAGES, &ProviderParams::default()).unwrap();
    assert_eq!(listed.items.len(), 1);
    // A re-authorization never answers from the acquired snapshot.
    if reader().is_none() {
        assert!(
            provider
                .reacquire_item(PAGES, &ProviderParams::default(), &listed.items[0].id)
                .is_err()
        );
    }
}

/// What `lean-ctx index build-semantic` does to the stored index: every
/// persisted chunk, the vault passages included, gets a vector (constant
/// ones here: no model in unit tests).
#[cfg(feature = "embeddings")]
fn build_semantic(project: &Project) -> crate::core::embedding_index::EmbeddingIndex {
    let stored = BM25Index::load(&project.root).expect("stored index");
    let mut idx = crate::core::embedding_index::EmbeddingIndex::new(4);
    let vectors: Vec<(usize, Vec<f32>)> = (0..stored.chunks.len())
        .map(|i| (i, vec![0.5; 4]))
        .collect();
    let mut files: Vec<String> = stored.chunks.iter().map(|c| c.file_path.clone()).collect();
    files.sort();
    files.dedup();
    idx.update(&stored.chunks, &vectors, &files, None);
    idx.save(&project.root).expect("save vectors");
    idx
}

#[cfg(feature = "embeddings")]
fn stored_vectors(project: &Project) -> Vec<String> {
    crate::core::embedding_index::EmbeddingIndex::load(&project.root)
        .map(|idx| idx.entries.into_iter().map(|e| e.file_path).collect())
        .unwrap_or_default()
}

#[cfg(feature = "embeddings")]
#[test]
fn vault_passages_are_embedded_and_served_by_hybrid_after_a_semantic_build() {
    let _data = crate::core::data_dir::isolated_data_dir();
    let _community = crate::core::policy::runtime::TestPolicyOverride::set(None);
    let project = Project::new();
    let page = gts_page(
        "kuble.slow.deploy-regeln",
        "Deploy-Regeln",
        "v1",
        DEPLOY_BODY,
        false,
    );
    project.pass(snapshot(vec![page]));
    let embedded = build_semantic(&project);

    // The persisted index the hybrid mode loads holds the passages, and the
    // vectors cover every one: no inline embed, aligned dense ranking.
    let stored = BM25Index::load(&project.root).expect("stored index");
    assert!(
        stored
            .chunks
            .iter()
            .any(|c| c.file_path.starts_with("vault://"))
    );
    assert!(embedded.covers(&stored.chunks));
    assert_eq!(embedded.pending_chunk_count(&stored.chunks), 0);
    let flat = embedded
        .get_aligned_flat(&stored.chunks)
        .expect("vectors aligned with the stored index");

    // The hybrid ranking serves the passage through its serve-time gate.
    let hits = crate::core::hybrid_search::hybrid_search(
        "quarzlampe",
        &stored,
        None,
        Some(&flat),
        10,
        &crate::core::hybrid_search::HybridConfig::default(),
        None,
    );
    assert!(
        hits.iter().any(|h| h
            .file_path
            .contains("/pages/gts/kuble/slow/deploy-regeln#L")),
        "{hits:?}"
    );
}

#[cfg(feature = "embeddings")]
#[test]
fn a_pruned_page_takes_its_vectors_with_it() {
    let _data = crate::core::data_dir::isolated_data_dir();
    let _community = crate::core::policy::runtime::TestPolicyOverride::set(None);
    let project = Project::new();
    let deploy = gts_page(
        "kuble.slow.deploy-regeln",
        "Deploy-Regeln",
        "v1",
        DEPLOY_BODY,
        false,
    );
    let backup = gts_page(
        "kuble.slow.backup",
        "Backup",
        "v1",
        "Das Backup laeuft nachts um zwei Uhr auf Basaltspeicher.",
        false,
    );
    project.pass(snapshot(vec![deploy.clone(), backup]));
    build_semantic(&project);
    let has = |paths: &[String], slug: &str| {
        paths
            .iter()
            .any(|p| p.contains(&format!("/pages/{slug}#L")))
    };
    let vectors = stored_vectors(&project);
    assert!(has(&vectors, "gts/kuble/slow/backup"), "{vectors:?}");
    assert!(has(&vectors, "gts/kuble/slow/deploy-regeln"), "{vectors:?}");

    // The page left the replica: its vectors and file hashes go too.
    project.pass(snapshot(vec![deploy]));
    let vectors = stored_vectors(&project);
    assert!(!has(&vectors, "gts/kuble/slow/backup"), "{vectors:?}");
    assert!(has(&vectors, "gts/kuble/slow/deploy-regeln"), "{vectors:?}");
    let idx = crate::core::embedding_index::EmbeddingIndex::load(&project.root).expect("vectors");
    assert!(idx.file_hashes.keys().all(|p| !p.contains("/backup#")));

    // A tombstone withdraws the other one.
    let tombstone = gts_page(
        "kuble.slow.deploy-regeln",
        "Zurückgezogen: kuble.slow.deploy-regeln",
        "v2",
        "Dieses Brain ist in GTS nicht mehr geteilt.",
        true,
    );
    project.pass(snapshot(vec![tombstone]));
    assert!(stored_vectors(&project).is_empty());
}

#[test]
fn a_glossary_page_lets_urlaub_find_the_ferien_passage() {
    let _data = crate::core::data_dir::isolated_data_dir();
    let _community = crate::core::policy::runtime::TestPolicyOverride::set(None);
    let project = Project::new();
    let glossary = gts_page(
        "kuble.glossar.begriffe",
        "Glossar",
        "v1",
        "| Begriff | Synonyme |\n|---|---|\n| Urlaub | Ferien, Freitage |\n| Notebook | Laptop |",
        false,
    );
    let ferien = gts_page(
        "kuble.hr.abwesenheiten",
        "Abwesenheiten",
        "v1",
        "Pro Jahr stehen jeder Person 25 Tage Ferien zu.",
        false,
    );
    project.pass(snapshot(vec![glossary, ferien]));
    let stored = BM25Index::load(&project.root).expect("stored index");
    let view = BM25Index::build_from_directory(&project.root)
        .with_served_external_from(&stored, &project.root);
    let query = "Wie lange kann ich Urlaub machen?";
    let slug = "gts/kuble/hr/abwesenheiten";
    assert!(!hits_page(&view.search(query, 10), slug));

    let expanded = super::glossary::expand_query(&view, query).expect("glossary expands");
    assert_eq!(expanded, format!("{query} ferien freitage"));
    assert_eq!(
        super::glossary::expand_query(&view, query),
        Some(expanded.clone())
    );
    assert!(hits_page(&view.search(&expanded, 10), slug));

    // A withdrawn glossary expands nothing any more.
    let tombstone = gts_page(
        "kuble.glossar.begriffe",
        "Zurückgezogen: kuble.glossar.begriffe",
        "v2",
        "Dieses Brain ist in GTS nicht mehr geteilt.",
        true,
    );
    project.pass(snapshot(vec![tombstone]));
    let stored = BM25Index::load(&project.root).expect("stored index");
    let view = BM25Index::build_from_directory(&project.root)
        .with_served_external_from(&stored, &project.root);
    assert_eq!(super::glossary::expand_query(&view, query), None);
}

/// A glossary whose last entries stand past the 10-line display snippet the
/// index keeps of an ordinary passage (the GTS bench glossary has 34).
fn long_glossary() -> String {
    let mut body = String::from(
        "Wörter, die bei uns dasselbe meinen. Die Suche des Assistenten ergänzt Fragen damit.\n",
    );
    for i in 0..20 {
        body.push_str(&format!("\n- wort{i}: begriff{i}"));
    }
    body.push_str("\n- kurs: weiterbildung\n- zugticket: zugfahrten, auslagen");
    body
}

fn stored_glossary(project: &Project) -> Vec<String> {
    project
        .stored_vault_chunks()
        .into_iter()
        .filter(|(path, _)| path.contains("/pages/gts/kuble/slow/glossar#"))
        .map(|(_, content)| content)
        .collect()
}

#[test]
fn a_glossary_passage_keeps_its_whole_body_and_expands_with_its_last_entry() {
    let _data = crate::core::data_dir::isolated_data_dir();
    let _community = crate::core::policy::runtime::TestPolicyOverride::set(None);
    let project = Project::new();
    let ordinary = (0..20)
        .map(|i| format!("Zeile {i} der Hausordnung."))
        .collect::<Vec<_>>()
        .join("\n");
    project.pass(snapshot(vec![
        gts_page(
            "kuble.slow.glossar",
            "Glossar",
            "v1",
            &long_glossary(),
            false,
        ),
        gts_page(
            "kuble.slow.hausordnung",
            "Hausordnung",
            "v1",
            &ordinary,
            false,
        ),
    ]));

    let glossary = stored_glossary(&project);
    assert!(
        glossary.iter().any(|c| c.contains("- kurs: weiterbildung")),
        "the stored glossary passage is whole: {glossary:?}"
    );
    let hausordnung = project
        .stored_vault_chunks()
        .into_iter()
        .find(|(path, _)| path.contains("/hausordnung#"))
        .map(|(_, content)| content)
        .expect("ordinary page stored");
    assert!(
        hausordnung.lines().count() <= 10,
        "an ordinary passage keeps the display snippet: {hausordnung}"
    );

    let mut index = BM25Index::load(&project.root).expect("stored index");
    let expanded =
        |index: &BM25Index| super::glossary::expand_query(index, "Zahlt die Firma einen Kurs?");
    assert_eq!(
        expanded(&index).as_deref(),
        Some("Zahlt die Firma einen Kurs? weiterbildung")
    );
    // The resident index shrinks to 5-line snippets after a dense run; the
    // glossary still expands.
    index.shrink_resident_content_to_snippet(5);
    assert_eq!(
        expanded(&index).as_deref(),
        Some("Zahlt die Firma einen Kurs? weiterbildung")
    );
}

#[test]
fn a_pass_state_of_the_earlier_layout_reindexes_every_page_once() {
    let _data = crate::core::data_dir::isolated_data_dir();
    let _community = crate::core::policy::runtime::TestPolicyOverride::set(None);
    let project = Project::new();
    let pages = || {
        snapshot(vec![gts_page(
            "kuble.slow.glossar",
            "Glossar",
            "v1",
            &long_glossary(),
            false,
        )])
    };
    project.pass(pages());

    // A state written before the layout field: its passages are snippets.
    let state =
        crate::core::property_graph::graph_dir(&project.text()).join("vault-pages-index.json");
    let mut written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&state).expect("state")).expect("json");
    written.as_object_mut().expect("object").remove("layout");
    std::fs::write(&state, serde_json::to_vec(&written).expect("json")).expect("write");

    let report = project.pass(pages());
    assert_eq!(report.indexed, vec!["gts/kuble/slow/glossar"]);
    assert!(
        stored_glossary(&project)
            .iter()
            .any(|c| c.contains("- kurs: weiterbildung"))
    );
    let again = project.pass(pages());
    assert!(
        again.indexed.is_empty() && again.unchanged == 1,
        "{again:?}"
    );
}
