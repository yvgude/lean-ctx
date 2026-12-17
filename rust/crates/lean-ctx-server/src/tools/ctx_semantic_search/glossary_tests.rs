// SPDX-License-Identifier: Apache-2.0
//! A GTS glossary page expands `ctx_search(action=semantic)` end to end:
//! the vault pass indexes the page as the bridge renders it, and the
//! search finds the passage that uses the glossary's word, in the explicit
//! `bm25` and `hybrid` modes and on the default-hybrid path.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use lean_ctx::core::providers::vault_pages::{VaultPage, VaultReader, VaultSnapshot};

use super::*;

const VAULT: &str = "pl_glossary_vault";

/// The glossary as the GTS bridge renders it (slug gts/kuble/slow/glossar).
const GLOSSARY: &str = "Wörter, die bei uns dasselbe meinen. Die Suche des Assistenten ergänzt Fragen damit.\n\n- urlaub: ferien\n- kurs: weiterbildung\n- zugticket: zugfahrten, auslagen\n- rückerstattet: auslagen, spesen";

/// The glossary of the GTS bench instance: `kurs` and `zugticket` stand past
/// the 10-line display snippet the index keeps of an ordinary passage.
const LONG_GLOSSARY: &str = "Wörter, die bei uns dasselbe meinen. Die Suche des Assistenten ergänzt Fragen damit.\n\n- schaffen: arbeiten\n- büez: arbeit\n- znüni: pause\n- velo: fahrrad\n- urlaub: ferien\n- gehalt: lohn\n- gehaltserhöhung: lohn\n- salär: lohn\n- consulting: beratung\n- beratung: consulting\n- notebook: laptop\n- laptop: notebook\n- zugticket: zugfahrten, auslagen\n- ticket: auslagen\n- rückerstattet: auslagen, spesen\n- spesen: auslagen\n- auslagen: spesen\n- down: ausfall, störung\n- ausfall: störung\n- kurs: weiterbildung\n- kurse: weiterbildung\n- schulung: weiterbildung\n- live schalten: veröffentlichen, release\n- deployen: veröffentlichen, release\n- pikett: bereitschaft\n- bereitschaft: pikett\n- besprechungen: sitzungen\n- meeting: sitzung\n- homeoffice: remote, ausserhalb des büros\n- zuhause: ausserhalb des büros\n- sichern: backups\n- sicherung: backups\n- offerte: angebot\n- angebot: offerte";

const KURS: &str = "Zahlt die Firma mir einen Kurs?";
const ZUGTICKET: &str = "Wie bekomme ich mein Zugticket zurückerstattet?";

const WEITERBILDUNG: &str = "/pages/gts/kuble/slow/weiterbildung#L";
const SPESEN: &str = "/pages/gts/kuble/slow/spesen#L";
const ABWESENHEIT: &str = "/pages/gts/kuble/slow/abwesenheit#L";

fn snapshots() -> &'static Mutex<HashMap<String, VaultSnapshot>> {
    static SNAPSHOTS: OnceLock<Mutex<HashMap<String, VaultSnapshot>>> = OnceLock::new();
    SNAPSHOTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn linked(root: &str) -> Option<VaultSnapshot> {
    snapshots()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(root)
        .cloned()
}

fn install_reader() {
    lean_ctx::core::providers::vault_pages::register_reader(VaultReader {
        vault_of: |root| Ok(linked(root).map(|s| s.vault)),
        read: |root| Ok(linked(root)),
    });
}

/// A page as the bridge renders it (`renderPage`) and the replica returns it.
fn gts_page(id: &str, title: &str, body: &str) -> VaultPage {
    let instance = id.split('.').next().unwrap_or_default();
    let meta = serde_json::json!({
        "v": 1,
        "id": id,
        "instance": instance,
        "category": "slow",
        "version": "v1",
        "frontmatter": {"title": title, "owner": "zirkonblau"},
        "body_sha256": blake3::hash(body.as_bytes()).to_hex().to_string(),
    });
    VaultPage {
        slug: format!("gts/{}", id.replace('.', "/")),
        title: title.to_owned(),
        markdown: format!("# {title}\n\n{body}\n\n## GTS-Metadaten\n\n```gts-meta\n{meta}\n```\n"),
    }
}

struct Linked {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

/// A checkout linked to a vault holding `glossary` (when given) and three
/// answers, none of which shares a word with the questions asked here.
fn linked_checkout(glossary: Option<&str>) -> Linked {
    let dir = tempfile::tempdir().expect("project");
    let root = dir.path().canonicalize().expect("canonical root");
    std::fs::create_dir_all(root.join(".git")).expect("git dir");
    std::fs::write(root.join("main.rs"), "fn main() {}\n").expect("source");
    let mut pages = vec![
        gts_page(
            "kuble.slow.weiterbildung",
            "Weiterbildung",
            "Für Weiterbildung zahlen wir bis 2000 Franken im Jahr.",
        ),
        gts_page(
            "kuble.slow.spesen",
            "Spesen",
            "Zugfahrten und andere Auslagen reichst du mit dem Formular ein.",
        ),
        gts_page(
            "kuble.slow.abwesenheit",
            "Abwesenheit",
            "Urlaub beantragst du zwei Wochen im Voraus.",
        ),
    ];
    if let Some(glossary) = glossary {
        pages.push(gts_page("kuble.slow.glossar", "Glossar", glossary));
    }
    let text = root.to_string_lossy().into_owned();
    snapshots()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            text.clone(),
            VaultSnapshot {
                vault: VAULT.into(),
                pages,
            },
        );
    install_reader();
    lean_ctx::core::providers::vault_pages::index::index_now(&text).expect("vault pass");
    Linked { _dir: dir, root }
}

/// Community developer mode with dense ranking off: `hybrid` then ranks
/// with BM25 and the graph, as it does before `build-semantic` ran.
fn community_without_dense() -> (
    lean_ctx::core::data_dir::IsolatedDataDir,
    lean_ctx::core::policy::runtime::TestPolicyOverride,
) {
    let data = lean_ctx::core::data_dir::isolated_data_dir_with(|dir| {
        std::fs::write(dir.join("config.toml"), "[search]\ndense_enabled = false\n")
            .expect("config");
    });
    (
        data,
        lean_ctx::core::policy::runtime::TestPolicyOverride::set(None),
    )
}

fn search(root: &Path, query: &str, mode: Option<&str>) -> String {
    handle(
        query,
        &root.to_string_lossy(),
        10,
        CrpMode::Off,
        None,
        None,
        mode,
        None,
        None,
    )
}

/// Builds `root`'s BM25 index and waits until it is on disk. Every mode
/// answers "being built" while a root has no persisted index and any build of
/// the process runs (`index_orchestrator::is_building` is global; with all
/// features parallel tests keep builds going), so the tests search only once
/// their own index is persisted, as an agent would retry.
fn index_persisted(root: &Path) {
    let text = root.to_string_lossy().into_owned();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while lean_ctx::core::index_orchestrator::try_load_bm25_index(&text).is_none() {
        lean_ctx::core::index_orchestrator::ensure_all_background(&text);
        assert!(
            std::time::Instant::now() < deadline,
            "the index of {text} is persisted"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// The default-hybrid path (`mode` omitted with a built dense index).
///
/// `default_hybrid` answers `None` while it has no persisted index for this
/// root and any background index build of the process runs
/// (`index_orchestrator::is_building` is global, and with all features
/// parallel tests keep graph/dense builds going without pause). So build this
/// root's index first and wait until it is on disk: a persisted index answers
/// whatever other projects are building.
fn search_default_hybrid(root: &Path, query: &str) -> String {
    let filter = SearchFilter::new(None, None).expect("no filter");
    index_persisted(root);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        if let Some(out) = default_hybrid(query, root, 10, false, &filter) {
            return out;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "default hybrid answers once background builds settle"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Every path a semantic search can take, by name.
fn every_path(root: &Path, query: &str) -> Vec<(&'static str, String)> {
    index_persisted(root);
    vec![
        ("default", search(root, query, None)),
        ("bm25", search(root, query, Some("bm25"))),
        ("hybrid", search(root, query, Some("hybrid"))),
        ("default-hybrid", search_default_hybrid(root, query)),
    ]
}

fn assert_finds(root: &Path, query: &str, page: &str) {
    let first = every_path(root, query);
    for (path, out) in &first {
        assert!(out.contains(page), "{path}: {query} finds {page}:\n{out}");
        let head = out.lines().next().unwrap_or_default();
        assert!(
            head.contains(&format!("\"{query}\"")),
            "{path}: the header echoes the question as asked:\n{out}"
        );
    }
    assert_eq!(first, every_path(root, query), "deterministic (#498)");
}

#[test]
fn the_gts_glossary_expands_both_questions_on_every_search_path() {
    let (_data, _community) = community_without_dense();
    let project = linked_checkout(Some(GLOSSARY));
    assert_finds(&project.root, KURS, WEITERBILDUNG);
    assert_finds(&project.root, ZUGTICKET, SPESEN);
}

#[test]
fn without_the_glossary_neither_question_finds_its_answer() {
    let (_data, _community) = community_without_dense();
    let project = linked_checkout(None);
    for (query, page) in [(KURS, WEITERBILDUNG), (ZUGTICKET, SPESEN)] {
        for (path, out) in every_path(&project.root, query) {
            assert!(
                !out.contains(page),
                "{path}: {query} alone finds no {page}:\n{out}"
            );
        }
    }
}

#[test]
fn entries_past_the_display_snippet_expand_a_question() {
    let (_data, _community) = community_without_dense();
    let project = linked_checkout(Some(LONG_GLOSSARY));
    assert_finds(&project.root, KURS, WEITERBILDUNG);
    assert_finds(&project.root, ZUGTICKET, SPESEN);
}

#[test]
fn a_value_expands_to_its_key_case_insensitively() {
    let (_data, _community) = community_without_dense();
    let project = linked_checkout(Some(GLOSSARY));
    // `ferien` is the value of `urlaub: ferien`; the answer says "Urlaub".
    assert_finds(&project.root, "Wann darf ich in die FERIEN?", ABWESENHEIT);
}

// ─── local glossary file (`[search] glossary`) ───────────────────────────────

const LOCAL_ANSWER: &str = "brains/weiterbildung.md";

/// Community mode with dense off and `[search] glossary = <setting>`.
fn community_with_glossary(
    setting: &str,
) -> (
    lean_ctx::core::data_dir::IsolatedDataDir,
    lean_ctx::core::policy::runtime::TestPolicyOverride,
) {
    let config = format!("[search]\ndense_enabled = false\nglossary = \"{setting}\"\n");
    let data = lean_ctx::core::data_dir::isolated_data_dir_with(|dir| {
        std::fs::write(dir.join("config.toml"), &config).expect("config");
    });
    (
        data,
        lean_ctx::core::policy::runtime::TestPolicyOverride::set(None),
    )
}

/// A checkout with no vault: the answer and a local glossary file. The
/// same glossary also lies next to the checkout, outside its root.
fn local_checkout() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("project");
    let outside = dir.path().canonicalize().expect("canonical parent");
    std::fs::write(
        outside.join("glossar.md"),
        "| Kurs | Weiterbildung, Schulung |\n",
    )
    .expect("outside glossary");
    let root = outside.join("project");
    std::fs::create_dir_all(root.join(".git")).expect("git dir");
    std::fs::create_dir_all(root.join("brains")).expect("brains");
    std::fs::write(
        root.join(LOCAL_ANSWER),
        "# Weiterbildung\n\nFür Weiterbildung zahlen wir bis 2000 Franken im Jahr.\n",
    )
    .expect("answer");
    std::fs::write(
        root.join("brains/glossar.md"),
        "# Glossar\n\n| Begriff | Synonyme |\n|---|---|\n| Kurs | Weiterbildung, Schulung |\n",
    )
    .expect("glossary");
    (dir, root)
}

fn local_paths(root: &Path, query: &str) -> Vec<(&'static str, String)> {
    index_persisted(root);
    vec![
        ("bm25", search(root, query, Some("bm25"))),
        ("hybrid", search(root, query, Some("hybrid"))),
        ("default-hybrid", search_default_hybrid(root, query)),
    ]
}

/// [`local_paths`] with `/` separators: results name files with the
/// platform's separator.
fn local_paths_slashed(root: &Path, query: &str) -> Vec<(&'static str, String)> {
    local_paths(root, query)
        .into_iter()
        .map(|(path, out)| (path, out.replace('\\', "/")))
        .collect()
}

#[test]
fn a_local_glossary_file_expands_every_search_path() {
    let (_data, _community) = community_with_glossary("brains/glossar.md");
    let (_dir, root) = local_checkout();
    let first = local_paths_slashed(&root, KURS);
    for (path, out) in &first {
        assert!(
            out.contains(LOCAL_ANSWER),
            "{path}: {KURS} finds the answer:\n{out}"
        );
        let head = out.lines().next().unwrap_or_default();
        assert!(
            head.contains(&format!("\"{KURS}\"")),
            "{path}: asked query shown:\n{out}"
        );
    }
    assert_eq!(
        first,
        local_paths_slashed(&root, KURS),
        "deterministic (#498)"
    );
}

#[test]
fn a_missing_or_escaping_local_glossary_expands_nothing() {
    for setting in ["brains/missing.md", "../glossar.md", "/etc/hosts", ""] {
        let (_data, _community) = community_with_glossary(setting);
        let (_dir, root) = local_checkout();
        for (path, out) in local_paths(&root, KURS) {
            assert!(
                !out.contains(LOCAL_ANSWER),
                "{setting:?} {path}: no expansion, no answer:\n{out}"
            );
        }
    }
}
