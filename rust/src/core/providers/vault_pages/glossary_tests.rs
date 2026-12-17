// SPDX-License-Identifier: Apache-2.0
use super::*;
use crate::core::bm25_index::{BM25Index, ChunkKind};
use crate::core::context_admission::origin::InputOrigin;

fn chunk(path: &str, content: &str) -> CodeChunk {
    CodeChunk {
        file_path: path.to_owned(),
        symbol_name: String::new(),
        kind: ChunkKind::Other,
        start_line: 1,
        end_line: 1,
        content: content.to_owned(),
        tokens: Vec::new(),
        token_count: 0,
        input_origin: Some(InputOrigin::new(InputKind::Wiki, "vault:pages/test")),
    }
}

const GLOSSARY: &str = "## Begriffe\n\n\
    | Begriff | Synonyme |\n\
    |---|---|\n\
    | Urlaub | Ferien, Freitage |\n\
    | Homeoffice | Remote-Arbeit / von zuhause |\n\n\
    - **Weiterbildung**: Kurs, Schulung\n\
    - Backup -> Datensicherung\n\
    - Notebook ↔ Laptop\n\
    - Gehalt: Die monatliche Vergütung für geleistete Arbeit im Unternehmen\n\n\
    ## Spesen\n\n\
    Synonyme: Auslagen, Rückerstattung\n\
    Mehr unter https://example.invalid/spesen\n";

#[test]
fn glossary_pages_are_found_by_a_slug_segment() {
    for path in [
        "vault://pl_v/pages/gts/kuble/glossar/begriffe#L1-9",
        "vault://pl_v/pages/gts/kuble/slow/glossary#L3-4",
        "vault://pl_v/pages/Glossare/hr#L1-2",
    ] {
        assert!(is_glossary_chunk(&chunk(path, "")), "{path}");
    }
    for path in [
        "vault://pl_v/pages/gts/kuble/slow/ferien#L1-2",
        "src/glossar.rs",
        "github://issues/glossar",
        "vault://pl_v/pages/gts/kuble/slow/ferien#glossar",
    ] {
        assert!(!is_glossary_chunk(&chunk(path, "")), "{path}");
    }
}

#[test]
fn synonym_lines_tables_and_heading_synonyms_are_read_and_definitions_skipped() {
    let groups = synonym_groups(GLOSSARY);
    let has = |terms: &[&str]| {
        let want: Vec<String> = {
            let mut t: Vec<String> = terms.iter().map(|s| (*s).to_owned()).collect();
            t.sort();
            t
        };
        groups.contains(&want)
    };
    assert!(has(&["ferien", "freitage", "urlaub"]), "{groups:?}");
    assert!(
        has(&["homeoffice", "remote-arbeit", "von zuhause"]),
        "{groups:?}"
    );
    assert!(has(&["kurs", "schulung", "weiterbildung"]), "{groups:?}");
    assert!(has(&["backup", "datensicherung"]), "{groups:?}");
    assert!(has(&["laptop", "notebook"]), "{groups:?}");
    assert!(has(&["auslagen", "rückerstattung", "spesen"]), "{groups:?}");
    // The header row, the definition and the link are no synonyms.
    let all: Vec<&String> = groups.iter().flatten().collect();
    assert!(
        !all.iter().any(|t| *t == "begriff" || *t == "synonyme"),
        "{groups:?}"
    );
    assert!(!all.iter().any(|t| t.contains("gehalt")), "{groups:?}");
    assert!(!all.iter().any(|t| t.contains("example")), "{groups:?}");
}

#[test]
fn expansion_is_bounded_deterministic_and_skips_words_the_query_has() {
    let groups = synonym_groups(GLOSSARY);
    let added = expansion(&groups, "Wie lange kann ich Urlaub machen?");
    assert_eq!(added, vec!["ferien", "freitage"]);
    assert_eq!(
        added,
        expansion(&groups, "Wie lange kann ich Urlaub machen?")
    );
    // A word already asked is not added again.
    assert_eq!(expansion(&groups, "Urlaub oder Ferien"), vec!["freitage"]);
    assert!(expansion(&groups, "Wann ist das Deploy?").is_empty());

    // A glossary of many synonyms adds at most MAX_ADDED_TERMS.
    let many: String = (0..40)
        .map(|i| format!("wort{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let big = synonym_groups(&format!("Urlaub = {many}\nFerien = {many}"));
    let added = expansion(&big, "Urlaub und Ferien");
    assert_eq!(added.len(), MAX_ADDED_TERMS);
    assert_eq!(added, expansion(&big, "Urlaub und Ferien"));
    assert!(!added.iter().any(|t| t == "urlaub" || t == "ferien"));
}

#[test]
fn only_glossary_pages_expand_and_the_order_of_the_index_does_not_matter() {
    let glossary = chunk("vault://pl_v/pages/gts/kuble/glossar/hr#L1-9", GLOSSARY);
    let other = chunk(
        "vault://pl_v/pages/gts/kuble/slow/notes#L1-2",
        "Urlaub = Sabbatical",
    );
    let mut index = BM25Index::new();
    index.chunks = vec![other.clone(), glossary.clone()];
    let forward = expand_query(&index, "Urlaub planen");
    index.chunks = vec![glossary, other];
    assert_eq!(forward, expand_query(&index, "Urlaub planen"));
    assert_eq!(forward.as_deref(), Some("Urlaub planen ferien freitage"));
    assert_eq!(expand_query(&index, "Deploy planen"), None);

    // A passage without the wiki origin of store admission is not read.
    for chunk in &mut index.chunks {
        chunk.input_origin = None;
    }
    assert_eq!(expand_query(&index, "Urlaub planen"), None);
}

// ─── local glossary file ─────────────────────────────────────────────────────

#[test]
fn the_environment_wins_over_the_configured_glossary() {
    let configured = Some("brains/glossar.md".to_owned());
    assert_eq!(
        local_glossary_setting(Some("gl.md".into()), configured.clone()).as_deref(),
        Some("gl.md")
    );
    assert_eq!(
        local_glossary_setting(None, configured.clone()).as_deref(),
        Some("brains/glossar.md")
    );
    assert_eq!(local_glossary_setting(Some("  ".into()), configured), None);
    assert_eq!(local_glossary_setting(None, None), None);
}

#[test]
fn a_local_glossary_file_reads_as_synonym_groups() {
    let dir = tempfile::tempdir().expect("project");
    let root = dir.path().canonicalize().expect("canonical root");
    std::fs::create_dir_all(root.join("brains")).expect("brains");
    std::fs::write(root.join("brains/glossar.md"), GLOSSARY).expect("glossary");
    let groups = local_groups(&root, "brains/glossar.md");
    assert_eq!(groups, synonym_groups(GLOSSARY));
    assert!(groups.contains(&vec![
        "ferien".to_owned(),
        "freitage".into(),
        "urlaub".into()
    ]));
    assert_eq!(
        expansion(&groups, "Wann ist Urlaub?"),
        vec!["ferien".to_owned(), "freitage".into()]
    );
}

#[test]
fn a_local_glossary_outside_the_root_or_missing_gives_nothing() {
    let dir = tempfile::tempdir().expect("parent");
    let parent = dir.path().canonicalize().expect("canonical parent");
    std::fs::write(parent.join("glossar.md"), GLOSSARY).expect("outside glossary");
    let root = parent.join("project");
    std::fs::create_dir_all(&root).expect("root");
    let outside = parent.join("glossar.md");
    for relative in [
        "../glossar.md",
        outside.to_str().expect("utf-8 path"),
        "missing.md",
        "",
    ] {
        assert!(local_groups(&root, relative).is_empty(), "{relative:?}");
    }
}

#[test]
fn the_local_cap_matches_the_vault_cap() {
    let text = (0..20)
        .map(|i| format!("- alpha = term{i}\n"))
        .collect::<Vec<_>>()
        .concat();
    let groups = synonym_groups(&text);
    assert_eq!(expansion(&groups, "alpha").len(), MAX_ADDED_TERMS);
}
