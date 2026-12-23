// SPDX-License-Identifier: Apache-2.0
//! The pause between a full index build that stopped early and the next try.
//!
//! An index whose build was stopped (memory pressure, time limit) is never
//! fresh, so every caller would start the build again, only for it to be
//! stopped again while the cause lasts. The stopped build therefore records a
//! pause that doubles with every further stop up to [`LONGEST`]; until it is
//! over the stored index answers, marked as incomplete. A build that reaches
//! its end clears the record. In memory only: a new process may try at once.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

const FIRST: Duration = Duration::from_secs(30);
const LONGEST: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum IndexKind {
    Bm25,
    /// Files whose read failed in the last keyword build (`FAILED_READS_PREFIX`).
    Bm25Reads,
    Graph,
}

struct Pause {
    length: Duration,
    until: Instant,
}

static PAUSES: Mutex<Option<HashMap<(IndexKind, PathBuf), Pause>>> = Mutex::new(None);

fn with_pauses<T>(run: impl FnOnce(&mut HashMap<(IndexKind, PathBuf), Pause>) -> T) -> T {
    let mut pauses = PAUSES.lock().unwrap_or_else(PoisonError::into_inner);
    run(pauses.get_or_insert_with(HashMap::new))
}

/// Whether the index of `root` may be built now, i.e. no pause is running.
pub(crate) fn may_build(kind: IndexKind, root: &Path) -> bool {
    with_pauses(|pauses| {
        pauses
            .get(&(kind, root.to_path_buf()))
            .is_none_or(|pause| Instant::now() >= pause.until)
    })
}

/// A build of `root` stopped before its end.
pub(crate) fn stopped(kind: IndexKind, root: &Path) {
    let now = Instant::now();
    with_pauses(|pauses| {
        let pause = pauses
            .entry((kind, root.to_path_buf()))
            .and_modify(|pause| pause.length = (pause.length * 2).min(LONGEST))
            .or_insert(Pause {
                length: FIRST,
                until: now,
            });
        pause.until = now + pause.length;
    });
}

/// A build of `root` reached its end.
pub(crate) fn completed(kind: IndexKind, root: &Path) {
    with_pauses(|pauses| {
        pauses.remove(&(kind, root.to_path_buf()));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pause_doubles_to_its_limit_and_ends_with_a_complete_build() {
        let root = Path::new("/build-backoff-test");
        let length = || {
            with_pauses(|pauses| {
                pauses
                    .get(&(IndexKind::Bm25, root.to_path_buf()))
                    .map(|p| p.length)
            })
        };
        assert!(may_build(IndexKind::Bm25, root));
        stopped(IndexKind::Bm25, root);
        assert!(!may_build(IndexKind::Bm25, root));
        assert!(
            may_build(IndexKind::Graph, root),
            "each index has its own pause"
        );
        assert_eq!(length(), Some(FIRST));
        for _ in 0..10 {
            stopped(IndexKind::Bm25, root);
        }
        assert_eq!(length(), Some(LONGEST), "retries never stop for good");
        completed(IndexKind::Bm25, root);
        assert!(may_build(IndexKind::Bm25, root));
    }
}
