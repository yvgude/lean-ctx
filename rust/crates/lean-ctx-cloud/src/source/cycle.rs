// SPDX-License-Identifier: Apache-2.0
//! One exchange between a source and a vault, independent of HTTP and of
//! the replica (both behind traits), so it is tested with fakes.
//!
//! Import never writes a page for an id of another instance (a mirror the
//! source holds would otherwise come back as its own item), and mirror
//! never sends a page of this instance. Every state change is recorded only
//! after the write it describes succeeded; the caller saves the state even
//! when the cycle fails half-way.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use super::client::BATCH_MAX;
use super::page::{self, SourcePage};
use super::state::{Exported, Imported, SourceState};
use super::wire::{Item, ItemsPage, Mirror, MirrorRef, MirrorResult};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceError {
    Config(String),
    Offline(String),
    Status { status: u16, code: String },
    Protocol(String),
    Vault(String),
}

impl SourceError {
    /// A refusal of this one request (4xx except auth and rate limits):
    /// retrying the same content would fail again.
    pub fn is_refusal(&self) -> bool {
        matches!(self, Self::Status { status, .. } if (400..500).contains(status) && !matches!(status, 401 | 408 | 429))
    }
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(why) => write!(f, "configuration: {why}"),
            Self::Offline(why) => write!(f, "source not reachable ({why})"),
            Self::Status { status, code } if code.is_empty() => {
                write!(f, "source answered {status}")
            }
            Self::Status { status, code } => write!(f, "source answered {status} {code}"),
            Self::Protocol(why) => write!(f, "source protocol: {why}"),
            Self::Vault(why) => write!(f, "vault: {why}"),
        }
    }
}

impl std::error::Error for SourceError {}

/// The source side of the contract.
pub trait SourceApi {
    fn items(&self, since: Option<&str>) -> Result<ItemsPage, SourceError>;
    /// `None`: not visible (404), i.e. withdrawn.
    fn item(&self, id: &str) -> Result<Option<Item>, SourceError>;
    fn mirrors(&self) -> Result<Vec<MirrorRef>, SourceError>;
    /// All-or-nothing; at most [`BATCH_MAX`] entries.
    fn put_mirrors(&self, batch: &[Mirror]) -> Result<Vec<MirrorResult>, SourceError>;
    fn put_mirror(&self, mirror: &Mirror) -> Result<MirrorResult, SourceError>;
}

/// A doc page of the vault.
#[derive(Debug, Clone, PartialEq)]
pub struct VaultPage {
    pub slug: String,
    pub markdown: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WriteOutcome {
    Written,
    /// The vault's screening refused the content; nothing was queued.
    Refused(String),
}

/// The vault side: its doc pages, and whole-page writes.
pub trait DocVault {
    fn pages(&mut self) -> Result<Vec<VaultPage>, SourceError>;
    fn write(&mut self, slug: &str, markdown: &str) -> Result<WriteOutcome, SourceError>;
}

/// What one cycle did, by id.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    pub written: Vec<String>,
    pub withdrawn: Vec<String>,
    pub held: Vec<String>,
    pub mirrored: Vec<String>,
    pub unmirrored: Vec<String>,
    pub skipped: Vec<(String, String)>,
}

impl Report {
    pub fn is_empty(&self) -> bool {
        self.written.is_empty()
            && self.withdrawn.is_empty()
            && self.held.is_empty()
            && self.mirrored.is_empty()
            && self.unmirrored.is_empty()
            && self.skipped.is_empty()
    }

    pub fn summary(&self) -> String {
        format!(
            "{} page(s) written, {} withdrawn, {} held; {} mirror(s) sent, {} removed, {} skipped",
            self.written.len(),
            self.withdrawn.len(),
            self.held.len(),
            self.mirrored.len(),
            self.unmirrored.len(),
            self.skipped.len()
        )
    }
}

/// Source pages of the vault by id: this instance's and the others'.
#[derive(Debug, Default)]
pub struct Index {
    pub own: BTreeMap<String, (String, SourcePage)>,
    pub foreign: BTreeMap<String, (String, SourcePage)>,
}

impl Index {
    pub fn build(pages: &[VaultPage], instance: &str) -> Self {
        let mut sorted: Vec<&VaultPage> = pages.iter().collect();
        sorted.sort_by(|a, b| a.slug.cmp(&b.slug));
        let mut out = Self::default();
        for p in sorted {
            let Some(parsed) = page::parse(&p.markdown) else {
                continue;
            };
            let side = if parsed.meta.instance == instance {
                &mut out.own
            } else {
                &mut out.foreign
            };
            side.entry(parsed.meta.id.clone())
                .or_insert_with(|| (p.slug.clone(), parsed));
        }
        out
    }
}

fn owned_by(id: &str, instance: &str) -> bool {
    page::instance_of(id) == Some(instance)
}

/// One full exchange: import, then mirror. `full` compares both sides in
/// whole (reconcile); otherwise import follows the delta from the saved
/// cursor and mirror sends what changed since the saved state.
pub fn run_once(
    api: &impl SourceApi,
    vault: &mut impl DocVault,
    state: &mut SourceState,
    full: bool,
    screen: &mut dyn FnMut(&str) -> Result<(), String>,
) -> Result<Report, SourceError> {
    let mut report = Report::default();
    let pages = vault.pages()?;
    let index = Index::build(&pages, &state.instance);
    import(api, vault, state, &index, full, &mut report)?;
    mirror(api, state, &index, full, screen, &mut report)?;
    Ok(report)
}

/// Source items → vault pages.
pub fn import(
    api: &impl SourceApi,
    vault: &mut impl DocVault,
    state: &mut SourceState,
    index: &Index,
    full: bool,
    report: &mut Report,
) -> Result<(), SourceError> {
    // A rev held under an older rendering is offered again; the delta from
    // the cursor would not list it, so this pass compares in whole.
    let stale_hold = state
        .exported
        .values()
        .any(|e| e.held && e.held_under != page::RENDER_VERSION);
    let since = if full || stale_hold {
        None
    } else {
        state.cursor.clone()
    };
    let delta = api.items(since.as_deref())?;
    let full = delta.full || since.is_none();
    let instance = state.instance.clone();
    // Listed (live) or already withdrawn in this pass: never withdrawn by
    // the full comparison below, so an id is withdrawn at most once.
    let mut handled = BTreeSet::new();
    for r in delta.items.iter().filter(|r| owned_by(&r.id, &instance)) {
        if r.deleted {
            withdraw(vault, state, index, &r.id, report)?;
            handled.insert(r.id.clone());
            continue;
        }
        handled.insert(r.id.clone());
        let known = state.exported.get(&r.id);
        let on_page = index
            .own
            .get(&r.id)
            .filter(|(_, p)| !p.meta.deleted)
            .map(|(_, p)| p.meta.version.as_str());
        let current = known.is_some_and(|e| {
            e.rev == r.rev
                && !e.deleted
                && ((e.held && e.held_under == page::RENDER_VERSION)
                    || on_page == Some(r.rev.as_str()))
        });
        if current {
            // The page already shows this rev: a hold from an older rendering
            // is over, so it no longer forces a whole listing on every pass.
            if let Some(e) = state.exported.get_mut(&r.id)
                && e.held
                && e.held_under != page::RENDER_VERSION
            {
                e.held = false;
                e.held_under = 0;
            }
            continue;
        }
        match api.item(&r.id)? {
            None => {
                withdraw(vault, state, index, &r.id, report)?;
                handled.insert(r.id.clone());
            }
            Some(item) if item.id == r.id => write_item(vault, state, index, &item, report)?,
            Some(_) => {
                return Err(SourceError::Protocol(format!(
                    "/items/{} answered another id",
                    r.id
                )));
            }
        }
    }
    if full {
        let gone: Vec<String> = state
            .exported
            .iter()
            .filter(|(_, e)| !e.deleted)
            .map(|(id, _)| id.clone())
            .chain(
                index
                    .own
                    .iter()
                    .filter(|(_, (_, p))| !p.meta.deleted)
                    .map(|(id, _)| id.clone()),
            )
            .filter(|id| !handled.contains(id))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        for id in gone {
            withdraw(vault, state, index, &id, report)?;
        }
    }
    state.cursor = Some(delta.cursor);
    Ok(())
}

fn slug_of(state: &SourceState, index: &Index, id: &str) -> String {
    index
        .own
        .get(id)
        .map(|(slug, _)| slug.clone())
        .or_else(|| state.exported.get(id).map(|e| e.slug.clone()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| page::slug_for(id))
}

fn write_item(
    vault: &mut impl DocVault,
    state: &mut SourceState,
    index: &Index,
    item: &Item,
    report: &mut Report,
) -> Result<(), SourceError> {
    let slug = slug_of(state, index, &item.id);
    let markdown = page::render(item, &state.instance);
    match vault.write(&slug, &markdown)? {
        WriteOutcome::Written => {
            report.written.push(item.id.clone());
            state.exported.insert(
                item.id.clone(),
                Exported {
                    rev: item.rev.clone(),
                    slug,
                    deleted: false,
                    held: false,
                    held_under: 0,
                },
            );
        }
        WriteOutcome::Refused(why) => {
            // The earlier version must not stay shared in place of the
            // refused one.
            let live = index
                .own
                .get(&item.id)
                .is_some_and(|(_, p)| !p.meta.deleted);
            if live {
                let tomb = page::render_tombstone(&item.id, &state.instance, &item.rev);
                if let WriteOutcome::Refused(w) = vault.write(&slug, &tomb)? {
                    return Err(SourceError::Vault(format!(
                        "{}: refused, and its tombstone too ({w})",
                        item.id
                    )));
                }
            }
            report.held.push(item.id.clone());
            report.skipped.push((item.id.clone(), why));
            state.exported.insert(
                item.id.clone(),
                Exported {
                    rev: item.rev.clone(),
                    slug,
                    deleted: false,
                    held: true,
                    held_under: page::RENDER_VERSION,
                },
            );
        }
    }
    Ok(())
}

fn withdraw(
    vault: &mut impl DocVault,
    state: &mut SourceState,
    index: &Index,
    id: &str,
    report: &mut Report,
) -> Result<(), SourceError> {
    let live_page = index.own.get(id).is_some_and(|(_, p)| !p.meta.deleted);
    let known = state.exported.get(id);
    let live_state = known.is_some_and(|e| !e.deleted);
    if !live_page && !live_state {
        return Ok(());
    }
    let slug = slug_of(state, index, id);
    let version = known.map(|e| e.rev.clone()).unwrap_or_default();
    let tomb = page::render_tombstone(id, &state.instance, &version);
    if let WriteOutcome::Refused(why) = vault.write(&slug, &tomb)? {
        return Err(SourceError::Vault(format!(
            "{id}: tombstone refused ({why})"
        )));
    }
    report.withdrawn.push(id.to_owned());
    state.exported.insert(
        id.to_owned(),
        Exported {
            rev: String::new(),
            slug,
            deleted: true,
            held: false,
            held_under: 0,
        },
    );
    Ok(())
}

fn mirror_meta(p: &SourcePage) -> Map<String, Value> {
    let fm = p.meta.frontmatter.clone().unwrap_or_else(|| {
        let mut m = Map::new();
        m.insert("title".into(), Value::from(p.title.clone()));
        m
    });
    page::without_person_data(&fm)
}

/// Pages of other instances → source mirrors.
pub fn mirror(
    api: &impl SourceApi,
    state: &mut SourceState,
    index: &Index,
    full: bool,
    screen: &mut dyn FnMut(&str) -> Result<(), String>,
    report: &mut Report,
) -> Result<(), SourceError> {
    let instance = state.instance.clone();
    let remote: Option<BTreeMap<String, MirrorRef>> = if full {
        Some(
            api.mirrors()?
                .into_iter()
                .filter(|m| !owned_by(&m.id, &instance))
                .map(|m| (m.id.clone(), m))
                .collect(),
        )
    } else {
        None
    };
    let mut out: Vec<Mirror> = Vec::new();
    let mut live = BTreeSet::new();
    for (id, (_, p)) in &index.foreign {
        if owned_by(id, &instance) {
            continue;
        }
        let prev = state.imported.get(id);
        if p.meta.deleted {
            let known = prev.is_some_and(|i| !i.deleted)
                || remote.as_ref().is_some_and(|r| r.contains_key(id));
            if known {
                out.push(Mirror::delete(id, &p.meta.instance));
            }
            continue;
        }
        live.insert(id.clone());
        let meta = mirror_meta(p);
        let rev = page::mirror_rev(p, &meta);
        if prev.is_some_and(|i| i.skipped && i.rev == rev) {
            continue;
        }
        let sent = prev.is_some_and(|i| i.rev == rev && !i.deleted && !i.skipped);
        match remote
            .as_ref()
            .map(|r| r.get(id).is_some_and(|m| m.rev == rev))
        {
            // The source already holds this rev (e.g. after a lost state).
            Some(true) => {
                state.imported.insert(
                    id.clone(),
                    Imported {
                        rev,
                        deleted: false,
                        skipped: false,
                    },
                );
                continue;
            }
            None if sent => continue,
            _ => {}
        }
        let text = format!(
            "{}\n{}\n{}",
            p.title,
            p.body,
            serde_json::to_string(&meta).unwrap_or_default()
        );
        if let Err(why) = screen(&text) {
            report
                .skipped
                .push((id.clone(), format!("screened: {why}")));
            state.imported.insert(
                id.clone(),
                Imported {
                    rev,
                    deleted: false,
                    skipped: true,
                },
            );
            continue;
        }
        let kind = if p.meta.category.is_empty() {
            page::category_of(id).to_owned()
        } else {
            p.meta.category.clone()
        };
        out.push(Mirror {
            id: id.clone(),
            origin: p.meta.instance.clone(),
            rev,
            kind,
            title: p.title.clone(),
            body: p.body.clone(),
            meta,
            deleted: false,
        });
    }
    // Mirrors whose page is gone from the vault (not even a tombstone).
    let listed: BTreeSet<&String> = index.foreign.keys().collect();
    let mut orphans: BTreeMap<String, String> = state
        .imported
        .iter()
        .filter(|(id, i)| !i.deleted && !listed.contains(id))
        .filter_map(|(id, _)| page::instance_of(id).map(|o| (id.clone(), o.to_owned())))
        .collect();
    if let Some(r) = &remote {
        for (id, m) in r {
            if !live.contains(id) && !listed.contains(id) {
                let origin = if m.origin.is_empty() {
                    page::instance_of(id).unwrap_or_default().to_owned()
                } else {
                    m.origin.clone()
                };
                orphans.insert(id.clone(), origin);
            }
        }
    }
    out.extend(
        orphans
            .into_iter()
            .filter(|(_, o)| !o.is_empty())
            .map(|(id, o)| Mirror::delete(&id, &o)),
    );
    for chunk in out.chunks(BATCH_MAX) {
        match api.put_mirrors(chunk) {
            Ok(_) => chunk.iter().for_each(|m| record(state, m, report)),
            Err(e) if e.is_refusal() => {
                // One bad entry rejects the whole batch: send one by one so
                // the others still go, and remember the refused rev.
                for m in chunk {
                    match api.put_mirror(m) {
                        Ok(_) => record(state, m, report),
                        Err(e) if e.is_refusal() => {
                            report.skipped.push((m.id.clone(), e.to_string()));
                            state.imported.insert(
                                m.id.clone(),
                                Imported {
                                    rev: m.rev.clone(),
                                    deleted: m.deleted,
                                    skipped: true,
                                },
                            );
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn record(state: &mut SourceState, m: &Mirror, report: &mut Report) {
    if m.deleted {
        report.unmirrored.push(m.id.clone());
    } else {
        report.mirrored.push(m.id.clone());
    }
    state.imported.insert(
        m.id.clone(),
        Imported {
            rev: m.rev.clone(),
            deleted: m.deleted,
            skipped: false,
        },
    );
}
