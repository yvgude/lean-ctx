// SPDX-License-Identifier: Apache-2.0
//! The incremental index pass of vault pages: read the local replica,
//! index the passages of new and changed pages, and remove those of pages
//! withdrawn (`deleted: true`) or dropped from the replica. A page whose
//! revision (GTS: `version` and `body_sha256`) is unchanged is not read
//! into the index again.
//!
//! The pass state (`{scope, slug → revision}`) sits beside the project's
//! graph, so it goes when the graph goes. Chunks reach the stores only
//! through `consolidation` (admission at the store boundary) with a
//! provider origin each, so every serve re-admits them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{PAGES, PROVIDER_ID, VaultPagesProvider, VaultSnapshot, entries, reader, slug_of_item};
use crate::core::providers::provenance::BoundResult;
use crate::core::providers::{ProviderParams, ProviderResult};

const STATE_FILE: &str = "vault-pages-index.json";
const LOCK_FILE: &str = "vault-pages-index.lock";
/// How often a project's replica is compared with the index.
const CHECK_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PassState {
    /// The source scope of the indexed chunk URIs (`vault://{scope}/…`).
    scope: String,
    /// Indexed pages: slug → revision.
    pages: BTreeMap<String, String>,
    /// The layout the indexed passages were written in ([`PASS_LAYOUT`]). A
    /// state of another layout (absent: 0) re-indexes every page once.
    #[serde(default)]
    layout: u32,
}

/// Passage layout of the index. 1: glossary passages keep their whole body
/// (earlier passes stored the 10-line display snippet, so glossary entries
/// past it never expanded a query).
const PASS_LAYOUT: u32 = 1;

/// What one pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PassReport {
    /// Pages (re)indexed, by slug.
    pub indexed: Vec<String>,
    /// Pages whose passages left the index (withdrawn, dropped or changed
    /// vault), by slug.
    pub removed: Vec<String>,
    /// Live pages left as they were.
    pub unchanged: usize,
}

fn scope_of(binding: &str) -> String {
    blake3::hash(binding.as_bytes()).to_hex()[..12].to_owned()
}

fn page_prefix(scope: &str, slug: &str) -> String {
    format!("{PROVIDER_ID}://{scope}/{PAGES}/{slug}#")
}

fn every_vault_chunk() -> String {
    format!("{PROVIDER_ID}://")
}

/// Keep `project_root`'s vault pages indexed in the background: at most
/// once per `CHECK_INTERVAL` a detached pass compares the replica with
/// the index. Returns immediately; does nothing without the Cloud
/// connector, and respects `providers.enabled` and `providers.auto_index`.
pub fn refresh_index_if_due(project_root: &str) {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CHECKED: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    if project_root.is_empty() || reader().is_none() {
        return;
    }
    let due = {
        let mut checked = CHECKED
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let at = checked.get(project_root);
        let due = at.is_none_or(|at| at.elapsed() >= CHECK_INTERVAL);
        if due {
            // Claimed before the thread starts, so concurrent calls spawn one pass.
            checked.insert(project_root.to_owned(), Instant::now());
        }
        due
    };
    if !due {
        return;
    }
    let cfg = crate::core::config::Config::load();
    if !cfg.providers.enabled || !cfg.providers.auto_index {
        return;
    }
    let root = project_root.to_owned();
    crate::core::policy::runtime::spawn_for_project(root.clone(), move || {
        index_now(&root);
    });
}

/// One pass now: read the replica and bring the index in step. A replica
/// that cannot be read leaves the index as it is; an unlinked checkout
/// loses the vault passages it had.
pub fn index_now(project_root: &str) -> Option<PassReport> {
    let reader = reader()?;
    match (reader.read)(project_root) {
        Ok(snapshot) => index_snapshot(project_root, snapshot),
        Err(error) => {
            tracing::debug!("[vault-pages] index pass skipped: {error}");
            None
        }
    }
}

/// The pass over `snapshot` (`None`: not linked). `None` when another
/// process holds the pass or the source could not be bound.
pub(crate) fn index_snapshot(
    project_root: &str,
    snapshot: Option<VaultSnapshot>,
) -> Option<PassReport> {
    let dir = crate::core::property_graph::graph_dir(project_root);
    let Some(_lock) = index_lock_in(&dir) else {
        tracing::debug!("[vault-pages] another process is indexing {project_root}");
        return None;
    };
    let prior = read_state(&dir);
    let Some(snapshot) = snapshot else {
        return Some(forget_all(project_root, &dir, prior));
    };
    // Admission before any page is cut into passages or indexed.
    let snapshot = super::admit(snapshot);
    let provider = VaultPagesProvider::with_snapshot(Path::new(project_root), snapshot.clone());
    let bound = match BoundResult::execute(&provider, PAGES, &ProviderParams::default()) {
        Ok(bound) => bound,
        Err(error) => {
            tracing::debug!("[vault-pages] index pass skipped: {error}");
            return None;
        }
    };
    let binding = super::binding(Path::new(project_root), &snapshot.vault);
    let scope = scope_of(&binding);
    // Another vault or checkout behind the same project: nothing indexed
    // before is this source's.
    let same_source = prior
        .as_ref()
        .is_some_and(|p| p.scope == scope && p.layout == PASS_LAYOUT);
    let indexed_before = prior
        .map(|p| p.pages)
        .filter(|_| same_source)
        .unwrap_or_default();

    let mut next = PassState {
        scope: scope.clone(),
        pages: BTreeMap::new(),
        layout: PASS_LAYOUT,
    };
    let mut report = PassReport::default();
    let mut changed = BTreeSet::new();
    for entry in entries(&snapshot) {
        if entry.deleted {
            continue;
        }
        if indexed_before.get(&entry.slug) == Some(&entry.revision) {
            report.unchanged += 1;
        } else {
            changed.insert(entry.slug.clone());
        }
        next.pages.insert(entry.slug, entry.revision);
    }
    report.removed = indexed_before
        .keys()
        .filter(|slug| !next.pages.contains_key(*slug))
        .cloned()
        .collect();
    report.indexed = changed.iter().cloned().collect();
    if same_source && changed.is_empty() && report.removed.is_empty() {
        return Some(report);
    }

    let projection = ProviderResult {
        items: bound
            .result
            .items
            .iter()
            .filter(|item| changed.contains(slug_of_item(&item.id)))
            .cloned()
            .collect(),
        ..bound.result.clone()
    };
    let mut chunks = bound.chunks(&projection);
    if !crate::core::workspace_trust::is_trusted(Path::new(project_root)) {
        // The strict screen `ctx_provider` applies in an untrusted workspace.
        chunks
            .retain(|chunk| crate::core::immune_detector::screen_strict(&chunk.content).is_none());
    }
    let artifacts = crate::core::consolidation::consolidate(&chunks);
    let uri_prefixes: Vec<String> = changed
        .iter()
        .chain(&report.removed)
        .map(|slug| page_prefix(&scope, slug))
        .collect();
    let prune = crate::core::consolidation::PrunePrior {
        bm25_prefix: (!same_source).then(every_vault_chunk),
        edge_uri_prefix: (!same_source).then(every_vault_chunk),
        uri_prefixes,
        ..crate::core::consolidation::PrunePrior::default()
    };
    crate::core::consolidation::apply_artifacts_to_stores(&artifacts, project_root, &prune);
    write_state(&dir, &next);
    tracing::debug!(
        "[vault-pages] indexed {} page(s), removed {}, unchanged {}",
        report.indexed.len(),
        report.removed.len(),
        report.unchanged
    );
    Some(report)
}

/// Not linked (any more): the vault passages leave the index, once.
fn forget_all(project_root: &str, dir: &Path, prior: Option<PassState>) -> PassReport {
    let Some(prior) = prior else {
        return PassReport::default();
    };
    let prune = crate::core::consolidation::PrunePrior {
        bm25_prefix: Some(every_vault_chunk()),
        edge_uri_prefix: Some(every_vault_chunk()),
        ..crate::core::consolidation::PrunePrior::default()
    };
    crate::core::consolidation::apply_artifacts_to_stores(
        &crate::core::consolidation::ConsolidationArtifacts::default(),
        project_root,
        &prune,
    );
    let _ = std::fs::remove_file(dir.join(STATE_FILE));
    PassReport {
        removed: prior.pages.into_keys().collect(),
        ..PassReport::default()
    }
}

fn read_state(dir: &Path) -> Option<PassState> {
    let bytes = std::fs::read(dir.join(STATE_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_state(dir: &Path, state: &PassState) {
    if let Ok(bytes) = serde_json::to_vec(state) {
        let _ = crate::core::atomic_fs::try_atomic_write(&dir.join(STATE_FILE), &bytes, None);
    }
}

/// At most one pass per project at a time, across every lean-ctx process
/// that serves it. A pass that finds the lock taken leaves the work to the
/// holder.
fn index_lock_in(dir: &Path) -> Option<crate::core::file_lock::FlockGuard> {
    std::fs::create_dir_all(dir).ok()?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK_FILE))
        .ok()?;
    crate::core::file_lock::FlockGuard::try_exclusive(file)
        .ok()
        .flatten()
}
