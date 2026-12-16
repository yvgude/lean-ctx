// SPDX-License-Identifier: Apache-2.0
use std::cell::RefCell;
use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use super::client::{BATCH_MAX, encode_segment, normalize_base};
use super::cycle::{DocVault, SourceApi, SourceError, VaultPage, WriteOutcome, run_once};
use super::page;
use super::state::SourceState;
use super::wire::{Item, ItemRef, ItemsPage, Mirror, MirrorRef, MirrorResult};

#[derive(Default)]
struct FakeSource {
    items: RefCell<BTreeMap<String, Item>>,
    /// Ids reported as deleted in the next delta.
    deleted: RefCell<Vec<String>>,
    mirrors: RefCell<BTreeMap<String, Mirror>>,
    batches: RefCell<Vec<usize>>,
    singles: RefCell<usize>,
    /// Origins the source refuses mirrors from.
    refuse_origin: Option<String>,
    item_reads: RefCell<usize>,
}

impl FakeSource {
    fn put(&self, id: &str, rev: &str, body: &str) {
        self.items.borrow_mut().insert(
            id.into(),
            Item {
                id: id.into(),
                rev: rev.into(),
                kind: page::category_of(id).into(),
                title: format!("T {id}"),
                body: body.into(),
                meta: json!({"title": format!("T {id}"), "owner": "a@b.ch", "tags": ["x"]})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            },
        );
    }
    fn cursor(&self) -> String {
        let items = self.items.borrow();
        let set: Vec<String> = items
            .values()
            .map(|i| format!("{}={}", i.id, i.rev))
            .collect();
        format!("s1.{}", &page::sha256_hex(&set.join(","))[..12])
    }
}

impl SourceApi for FakeSource {
    fn items(&self, since: Option<&str>) -> Result<ItemsPage, SourceError> {
        let cursor = self.cursor();
        let mut refs: Vec<ItemRef> = self
            .items
            .borrow()
            .values()
            .map(|i| ItemRef {
                id: i.id.clone(),
                rev: i.rev.clone(),
                kind: i.kind.clone(),
                title: i.title.clone(),
                deleted: false,
            })
            .collect();
        refs.extend(self.deleted.borrow_mut().drain(..).map(|id| ItemRef {
            id,
            deleted: true,
            ..ItemRef::default()
        }));
        // Unchanged cursor: empty delta; anything else: the whole set.
        if since == Some(cursor.as_str()) {
            refs.retain(|r| r.deleted);
            return Ok(ItemsPage {
                cursor,
                full: false,
                items: refs,
            });
        }
        Ok(ItemsPage {
            cursor,
            full: true,
            items: refs,
        })
    }
    fn item(&self, id: &str) -> Result<Option<Item>, SourceError> {
        *self.item_reads.borrow_mut() += 1;
        Ok(self.items.borrow().get(id).cloned())
    }
    fn mirrors(&self) -> Result<Vec<MirrorRef>, SourceError> {
        Ok(self
            .mirrors
            .borrow()
            .values()
            .map(|m| MirrorRef {
                id: m.id.clone(),
                origin: m.origin.clone(),
                rev: m.rev.clone(),
            })
            .collect())
    }
    fn put_mirrors(&self, batch: &[Mirror]) -> Result<Vec<MirrorResult>, SourceError> {
        assert!(!batch.is_empty() && batch.len() <= BATCH_MAX);
        if batch
            .iter()
            .any(|m| Some(&m.origin) == self.refuse_origin.as_ref())
        {
            return Err(SourceError::Status {
                status: 403,
                code: "ORIGIN_NOT_ALLOWED".into(),
            });
        }
        self.batches.borrow_mut().push(batch.len());
        batch.iter().map(|m| self.apply(m)).collect()
    }
    fn put_mirror(&self, m: &Mirror) -> Result<MirrorResult, SourceError> {
        *self.singles.borrow_mut() += 1;
        if Some(&m.origin) == self.refuse_origin.as_ref() {
            return Err(SourceError::Status {
                status: 403,
                code: "ORIGIN_NOT_ALLOWED".into(),
            });
        }
        self.apply(m)
    }
}

impl FakeSource {
    fn apply(&self, m: &Mirror) -> Result<MirrorResult, SourceError> {
        assert!(
            m.id.starts_with(&format!("{}.", m.origin)),
            "origin prefixes id"
        );
        if m.deleted {
            self.mirrors.borrow_mut().remove(&m.id);
        } else {
            self.mirrors.borrow_mut().insert(m.id.clone(), m.clone());
        }
        Ok(MirrorResult {
            id: m.id.clone(),
            status: "written".into(),
        })
    }
}

#[derive(Default)]
struct FakeVault {
    pages: BTreeMap<String, String>,
    writes: usize,
    /// Content containing this text is refused by the vault's screening.
    refuse: Option<String>,
}

impl DocVault for FakeVault {
    fn pages(&mut self) -> Result<Vec<VaultPage>, SourceError> {
        Ok(self
            .pages
            .iter()
            .map(|(s, m)| VaultPage {
                slug: s.clone(),
                markdown: m.clone(),
            })
            .collect())
    }
    fn write(&mut self, slug: &str, markdown: &str) -> Result<WriteOutcome, SourceError> {
        if self.refuse.as_deref().is_some_and(|r| markdown.contains(r)) {
            return Ok(WriteOutcome::Refused("credential".into()));
        }
        self.writes += 1;
        self.pages.insert(slug.into(), markdown.into());
        Ok(WriteOutcome::Written)
    }
}

fn pass(_: &str) -> Result<(), String> {
    Ok(())
}

fn cycle(
    src: &FakeSource,
    vault: &mut FakeVault,
    st: &mut SourceState,
    full: bool,
) -> super::cycle::Report {
    run_once(src, vault, st, full, &mut pass).expect("cycle")
}

fn foreign_page(id: &str, body: &str) -> String {
    let instance = page::instance_of(id).unwrap_or_default();
    let item = Item {
        id: id.into(),
        rev: page::sha256_hex(body),
        kind: page::category_of(id).into(),
        title: format!("F {id}"),
        body: body.into(),
        meta: json!({"title": format!("F {id}"), "editor": "x", "contact": "mail me: p@q.ch"})
            .as_object()
            .cloned()
            .unwrap_or_default(),
    };
    page::render(&item, instance)
}

#[test]
fn page_round_trips_with_and_without_h1() {
    for body in ["# T z.k.a\n\nHello\n", "Plain body\n", ""] {
        let item = Item {
            id: "z.k.a".into(),
            rev: "abc1234".into(),
            kind: "k".into(),
            title: "T z.k.a".into(),
            body: body.into(),
            meta: Map::new(),
        };
        let md = page::render(&item, "z");
        let back = page::parse(&md).expect("parses");
        assert_eq!(back.body, body, "body of {md}");
        assert_eq!(back.title, "T z.k.a");
        assert_eq!(back.meta.version, "abc1234");
    }
}

#[test]
fn legacy_gts_pages_are_read() {
    let md = "# Alt\n\nText\n\n## GTS-Metadaten\n\n```gts-meta\n{\"v\":1,\"id\":\"bern.knowledge.alt\",\"instance\":\"bern\",\"category\":\"knowledge\",\"version\":\"abcdef1\"}\n```\n";
    let p = page::parse(md).expect("legacy");
    assert_eq!(p.meta.id, "bern.knowledge.alt");
    assert_eq!(p.body, "Text\n");
    // An id of another instance than the meta claims is not a source page.
    assert!(page::parse(&md.replace("\"instance\":\"bern\"", "\"instance\":\"zh\"")).is_none());
    assert!(page::parse("# Plain page\n\nno meta\n").is_none());
}

#[test]
fn slugs_are_valid_doc_slugs() {
    for id in [
        "zh.knowledge.foo",
        "zh.knowledge.Grüezi Welt!",
        "zh.a.b.c.d.e.f.g.h.i.j",
        &format!("zh.k.{}", "x".repeat(300)),
    ] {
        let slug = page::slug_for(id);
        assert!(lean_ctx_doc::model::valid_slug(&slug), "{slug}");
        assert!(slug.starts_with("source/zh"), "{slug}");
    }
    assert_eq!(
        page::slug_for("zh.knowledge.foo"),
        "source/zh/knowledge/foo"
    );
}

#[test]
fn person_data_never_leaves() {
    let meta: Map<String, Value> = json!({
        "title": "ok", "owner": "x", "allowed_users": ["u"], "contact": "write to a.b@c.ch",
        "nested": {"m": "z@y.org"}, "tags": ["a"], "handle": "@team"
    })
    .as_object()
    .cloned()
    .unwrap_or_default();
    let out = page::without_person_data(&meta);
    let keys: Vec<&str> = out.keys().map(String::as_str).collect();
    assert_eq!(keys, ["handle", "tags", "title"]);
}

#[test]
fn import_writes_updates_and_withdraws() {
    let src = FakeSource::default();
    src.put("zh.knowledge.a", "1111111", "A1");
    src.put("zh.knowledge.b", "2222222", "B1");
    // A mirror the source holds of another instance is never imported.
    src.put("bern.knowledge.m", "3333333", "M");
    let mut vault = FakeVault::default();
    let mut st = SourceState::new("https://gts.test", "zh");

    let r = cycle(&src, &mut vault, &mut st, false);
    assert_eq!(r.written, ["zh.knowledge.a", "zh.knowledge.b"]);
    assert!(vault.pages.contains_key("source/zh/knowledge/a"));
    assert!(!vault.pages.keys().any(|s| s.contains("bern")));

    // Nothing changed: no item read, no write.
    let reads = *src.item_reads.borrow();
    let r = cycle(&src, &mut vault, &mut st, false);
    assert!(r.is_empty(), "{r:?}");
    assert_eq!(*src.item_reads.borrow(), reads);

    // A new rev rewrites the same page.
    src.put("zh.knowledge.a", "1111112", "A2");
    let r = cycle(&src, &mut vault, &mut st, false);
    assert_eq!(r.written, ["zh.knowledge.a"]);
    let a = page::parse(&vault.pages["source/zh/knowledge/a"]).expect("a");
    assert_eq!(a.body, "A2\n");

    // Withdrawn in the delta → tombstone.
    src.items.borrow_mut().remove("zh.knowledge.b");
    src.deleted.borrow_mut().push("zh.knowledge.b".into());
    let r = cycle(&src, &mut vault, &mut st, false);
    assert_eq!(r.withdrawn, ["zh.knowledge.b"]);
    let b = page::parse(&vault.pages["source/zh/knowledge/b"]).expect("b");
    assert!(b.meta.deleted);

    // Reconcile: an item that vanished without a delete entry is withdrawn.
    src.items.borrow_mut().remove("zh.knowledge.a");
    let r = cycle(&src, &mut vault, &mut st, true);
    assert_eq!(r.withdrawn, ["zh.knowledge.a"]);
    // ... and only once.
    let r = cycle(&src, &mut vault, &mut st, true);
    assert!(r.withdrawn.is_empty(), "{r:?}");
}

#[test]
fn legacy_page_is_updated_in_place() {
    let src = FakeSource::default();
    src.put("zh.knowledge.a", "1111112", "new");
    let mut vault = FakeVault::default();
    let legacy = "# Old\n\nold\n\n## GTS-Metadaten\n\n```gts-meta\n{\"v\":1,\"id\":\"zh.knowledge.a\",\"instance\":\"zh\",\"category\":\"knowledge\",\"version\":\"1111111\"}\n```\n";
    vault
        .pages
        .insert("gts/zh/knowledge/a".into(), legacy.into());
    let mut st = SourceState::new("https://gts.test", "zh");
    cycle(&src, &mut vault, &mut st, false);
    assert_eq!(vault.pages.len(), 1, "{:?}", vault.pages.keys());
    let p = page::parse(&vault.pages["gts/zh/knowledge/a"]).expect("page");
    assert_eq!(p.meta.version, "1111112");
}

#[test]
fn refused_version_is_held_and_the_old_one_withdrawn() {
    let src = FakeSource::default();
    src.put("zh.knowledge.a", "1111111", "fine");
    let mut vault = FakeVault::default();
    let mut st = SourceState::new("https://gts.test", "zh");
    cycle(&src, &mut vault, &mut st, false);

    vault.refuse = Some("SECRET".into());
    src.put("zh.knowledge.a", "1111112", "SECRET token");
    let r = cycle(&src, &mut vault, &mut st, false);
    assert_eq!(r.held, ["zh.knowledge.a"]);
    let p = page::parse(&vault.pages["source/zh/knowledge/a"]).expect("page");
    assert!(p.meta.deleted, "old version must not stay shared");

    // Not retried while the rev stays, also not on reconcile.
    let writes = vault.writes;
    let r = cycle(&src, &mut vault, &mut st, true);
    assert!(r.held.is_empty() && r.withdrawn.is_empty(), "{r:?}");
    assert_eq!(vault.writes, writes);

    // A clean new rev is written again.
    src.put("zh.knowledge.a", "1111113", "clean");
    let r = cycle(&src, &mut vault, &mut st, false);
    assert_eq!(r.written, ["zh.knowledge.a"]);
}

#[test]
fn imported_pages_carry_no_person_metadata() {
    let src = FakeSource::default();
    src.put("zh.knowledge.a", "1111111", "fine");
    let mut vault = FakeVault::default();
    let mut st = SourceState::new("https://gts.test", "zh");
    let r = cycle(&src, &mut vault, &mut st, false);
    assert_eq!(r.written, ["zh.knowledge.a"]);
    let md = &vault.pages["source/zh/knowledge/a"];
    assert!(!md.contains("a@b.ch"), "{md}");
    let p = page::parse(md).expect("page");
    let fm = p.meta.frontmatter.expect("frontmatter");
    assert!(!fm.contains_key("owner"), "{fm:?}");
    assert_eq!(fm["tags"], json!(["x"]));
}

#[test]
fn a_hold_from_an_older_rendering_is_offered_again() {
    let src = FakeSource::default();
    src.put("zh.knowledge.a", "1111111", "fine");
    let mut vault = FakeVault::default();
    let mut st = SourceState::new("https://gts.test", "zh");
    vault.refuse = Some("fine".into());
    let r = cycle(&src, &mut vault, &mut st, false);
    assert_eq!(r.held, ["zh.knowledge.a"]);

    // A state written by an earlier rendering: the same rev is offered once
    // more, although the delta from the cursor does not list it.
    st.exported
        .get_mut("zh.knowledge.a")
        .expect("held")
        .held_under = 0;
    vault.refuse = None;
    let r = cycle(&src, &mut vault, &mut st, false);
    assert_eq!(r.written, ["zh.knowledge.a"]);
    assert!(!st.exported["zh.knowledge.a"].held);
}

#[test]
fn a_stale_hold_whose_page_is_current_is_cleared() {
    let src = FakeSource::default();
    src.put("zh.knowledge.a", "1111111", "fine");
    let mut vault = FakeVault::default();
    let mut st = SourceState::new("https://gts.test", "zh");
    let r = cycle(&src, &mut vault, &mut st, false);
    assert_eq!(r.written, ["zh.knowledge.a"]);

    // An older state still marks the rev held although its page is written.
    let e = st.exported.get_mut("zh.knowledge.a").expect("exported");
    e.held = true;
    e.held_under = 0;
    let reads = *src.item_reads.borrow();
    let r = cycle(&src, &mut vault, &mut st, false);
    assert!(r.written.is_empty(), "{r:?}");
    assert_eq!(
        *src.item_reads.borrow(),
        reads,
        "the current page is not fetched again"
    );
    assert!(!st.exported["zh.knowledge.a"].held);
}

#[test]
fn foreign_pages_are_mirrored_without_person_data() {
    let src = FakeSource::default();
    let mut vault = FakeVault::default();
    vault.pages.insert(
        "source/bern/knowledge/x".into(),
        foreign_page("bern.knowledge.x", "X1"),
    );
    let mut st = SourceState::new("https://gts.test", "zh");

    let r = cycle(&src, &mut vault, &mut st, false);
    assert_eq!(r.mirrored, ["bern.knowledge.x"]);
    let m = src.mirrors.borrow()["bern.knowledge.x"].clone();
    assert_eq!(m.origin, "bern");
    assert_eq!(m.kind, "knowledge");
    assert_eq!(m.body, "X1\n");
    assert!(m.meta.get("editor").is_none() && m.meta.get("contact").is_none());
    assert!((7..=64).contains(&m.rev.len()));

    // Unchanged: nothing sent, also not on reconcile.
    let r = cycle(&src, &mut vault, &mut st, true);
    assert!(r.mirrored.is_empty(), "{r:?}");
    assert_eq!(src.batches.borrow().len(), 1);

    // Tombstone → mirror deleted.
    vault.pages.insert(
        "source/bern/knowledge/x".into(),
        page::render_tombstone("bern.knowledge.x", "bern", ""),
    );
    let r = cycle(&src, &mut vault, &mut st, false);
    assert_eq!(r.unmirrored, ["bern.knowledge.x"]);
    assert!(src.mirrors.borrow().is_empty());
}

#[test]
fn reconcile_removes_mirrors_the_vault_no_longer_has() {
    let src = FakeSource::default();
    src.mirrors.borrow_mut().insert(
        "bern.knowledge.old".into(),
        Mirror::delete("bern.knowledge.old", "bern"),
    );
    let mut vault = FakeVault::default();
    let mut st = SourceState::new("https://gts.test", "zh");
    let r = cycle(&src, &mut vault, &mut st, false);
    assert!(
        r.unmirrored.is_empty(),
        "a delta cycle does not list the source"
    );
    let r = cycle(&src, &mut vault, &mut st, true);
    assert_eq!(r.unmirrored, ["bern.knowledge.old"]);
}

#[test]
fn screened_and_refused_mirrors_are_skipped_not_retried() {
    let src = FakeSource {
        refuse_origin: Some("evil".into()),
        ..FakeSource::default()
    };
    let mut vault = FakeVault::default();
    vault
        .pages
        .insert("a".into(), foreign_page("bern.knowledge.ok", "fine"));
    vault.pages.insert(
        "b".into(),
        foreign_page("bern.knowledge.pw", "password=hunter2"),
    );
    vault
        .pages
        .insert("c".into(), foreign_page("evil.knowledge.z", "z"));
    let mut st = SourceState::new("https://gts.test", "zh");
    let mut screen = |t: &str| {
        if t.contains("password=") {
            Err("credential".to_owned())
        } else {
            Ok(())
        }
    };
    let r = run_once(&src, &mut vault, &mut st, false, &mut screen).expect("cycle");
    assert_eq!(r.mirrored, ["bern.knowledge.ok"]);
    let skipped: Vec<&str> = r.skipped.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(skipped, ["bern.knowledge.pw", "evil.knowledge.z"]);
    assert!(!src.mirrors.borrow().contains_key("bern.knowledge.pw"));

    let singles = *src.singles.borrow();
    let r = run_once(&src, &mut vault, &mut st, false, &mut screen).expect("cycle");
    assert!(r.is_empty(), "{r:?}");
    assert_eq!(*src.singles.borrow(), singles);
}

#[test]
fn mirrors_go_in_batches_of_at_most_500() {
    let src = FakeSource::default();
    let mut vault = FakeVault::default();
    for n in 0..(BATCH_MAX + 7) {
        let id = format!("bern.knowledge.p{n}");
        vault
            .pages
            .insert(format!("s{n}"), foreign_page(&id, &format!("b{n}")));
    }
    let mut st = SourceState::new("https://gts.test", "zh");
    let r = cycle(&src, &mut vault, &mut st, false);
    assert_eq!(r.mirrored.len(), BATCH_MAX + 7);
    assert_eq!(*src.batches.borrow(), [BATCH_MAX, 7]);
}

#[test]
fn source_urls_and_segments() {
    assert_eq!(
        normalize_base("https://gts.example.ch/").as_deref(),
        Ok("https://gts.example.ch")
    );
    assert!(normalize_base("http://127.0.0.1:3000").is_ok());
    assert!(normalize_base("http://gts.example.ch").is_err());
    assert!(normalize_base("https://u:p@gts.example.ch").is_err());
    assert!(normalize_base("https://gts.example.ch/api").is_err());
    assert_eq!(encode_segment("zh.k.a b/c"), "zh.k.a%20b%2Fc");
}

#[test]
fn state_round_trips_privately_and_refuses_another_source() {
    let dir = tempfile::tempdir().expect("tmp");
    let path = SourceState::path(dir.path(), "https://gts.test", std::path::Path::new("/r"));
    let mut st = SourceState::new("https://gts.test", "zh");
    st.cursor = Some("s1.x".into());
    st.save(&path).expect("save");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    assert_eq!(
        SourceState::load(&path, "https://gts.test", "zh").expect("load"),
        st
    );
    assert!(SourceState::load(&path, "https://other.test", "zh").is_err());
}
