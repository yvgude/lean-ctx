// SPDX-License-Identifier: Apache-2.0
//! What a scan that stopped before its end (memory pressure, time limit) may
//! do to the stored graph: it never replaces a complete one, and a partial
//! graph is stored with a marker so it is not taken for a fresh one.

use std::path::PathBuf;

use super::ProjectIndex;
use crate::core::build_backoff::{self, IndexKind};

/// Lies beside `graph.db` while the stored graph covers part of the project.
pub(super) const INCOMPLETE_MARKER: &str = "graph.incomplete";

fn marker_path(project_root: &str) -> Option<PathBuf> {
    ProjectIndex::index_dir(project_root).map(|dir| dir.join(INCOMPLETE_MARKER))
}

/// Whether the stored graph comes from a scan that stopped early.
pub(crate) fn is_incomplete(project_root: &str) -> bool {
    marker_path(project_root).is_some_and(|path| path.exists())
}

/// Store the result of a scan and return the index to answer with. `existing`
/// is the graph from before the scan; another process may have stored one since.
pub(super) fn store_scan(
    index: ProjectIndex,
    existing: Option<ProjectIndex>,
    stopped: bool,
) -> ProjectIndex {
    let root = index.project_root.clone();
    if stopped {
        build_backoff::stopped(IndexKind::Graph, root.as_ref());
        let better = |stored: &ProjectIndex| {
            !stored.files.is_empty()
                && (!is_incomplete(&root) || stored.files.len() > index.files.len())
        };
        if let Some(existing) = existing
            .filter(better)
            .or_else(|| ProjectIndex::load(&root).filter(better))
        {
            tracing::warn!(
                "[graph_index: scan of {root} stopped after {} files; keeping the stored graph with {}]",
                index.files.len(),
                existing.files.len()
            );
            return existing;
        }
        // The marker first: a partial graph without it would pass as complete.
        if let Err(e) = mark_incomplete(&root) {
            tracing::warn!("could not mark the partial graph index, not saving it: {e}");
            return index;
        }
    }
    match index.save() {
        Ok(()) if !stopped => {
            build_backoff::completed(IndexKind::Graph, root.as_ref());
            if let Some(marker) = marker_path(&root) {
                let _ = std::fs::remove_file(marker);
            }
        }
        Ok(()) => {}
        Err(e) => tracing::warn!("could not save graph index: {e}"),
    }
    index
}

fn mark_incomplete(project_root: &str) -> std::io::Result<()> {
    let marker = marker_path(project_root)
        .ok_or_else(|| std::io::Error::other("no index directory for this project"))?;
    if let Some(dir) = marker.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(marker, b"")
}
