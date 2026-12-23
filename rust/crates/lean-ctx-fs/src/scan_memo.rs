// SPDX-License-Identifier: Apache-2.0
//! One source scan, one view of the jail's fixed inputs.
//!
//! A fresh search scan admits every source through the PathJail. Per file the
//! jail resolved the same inputs again: the configuration (two file reads and
//! a hash), the project root, the allow-list, the state directory, the
//! read-only roots, the harness memory directories and `$HOME`, each through a
//! bounded canonicalize. At 500 pages that was most of a search (#2063 keeps
//! the scan fresh on purpose; this only stops repeating its constant part).
//!
//! While a [`ScanScope`] is open on this thread, those fixed inputs are resolved
//! once and reused, as the scan already uses one gateway snapshot. The
//! candidate path, its existing ancestor and the post-reconstruction escape
//! re-check are never memoized: they are what the jail checks. They are
//! resolved on the scan's own thread instead of through the bounded pool
//! (`pathutil::canonicalize_bounded_in`): the scan opens and reads each source
//! with direct syscalls anyway, so the pool's timeout guards nothing there.

use std::any::Any;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Default)]
struct Memo {
    canonical: HashMap<PathBuf, PathBuf>,
    // Type-erased: this crate does not know the engine's configuration type.
    config: Option<Arc<dyn Any + Send + Sync>>,
}

thread_local! {
    static MEMO: RefCell<Option<Memo>> = const { RefCell::new(None) };
}

/// Open while one scan runs on this thread; dropping it forgets everything.
/// A scope opened inside another one is a no-op, so the outer scan owns it.
#[must_use = "the memo lasts only while the scope is held"]
pub struct ScanScope {
    owner: bool,
}

/// Opens a scan scope on this thread.
pub fn enter() -> ScanScope {
    MEMO.with(|memo| {
        let mut memo = memo.borrow_mut();
        if memo.is_some() {
            ScanScope { owner: false }
        } else {
            *memo = Some(Memo::default());
            ScanScope { owner: true }
        }
    })
}

impl Drop for ScanScope {
    fn drop(&mut self) {
        if self.owner {
            MEMO.with(|memo| *memo.borrow_mut() = None);
        }
    }
}

/// Whether a scan scope is open on this thread.
pub fn active() -> bool {
    MEMO.with(|memo| memo.borrow().is_some())
}

/// `resolve(path)`, once per path while a scope is open. Only for the jail's
/// fixed inputs (roots, allow-list entries, home), never for a candidate.
pub fn canonical_fixed(path: &Path, resolve: fn(&Path) -> PathBuf) -> PathBuf {
    let hit = MEMO.with(|memo| {
        memo.borrow()
            .as_ref()
            .and_then(|memo| memo.canonical.get(path).cloned())
    });
    if let Some(hit) = hit {
        return hit;
    }
    let resolved = resolve(path);
    MEMO.with(|memo| {
        if let Some(memo) = memo.borrow_mut().as_mut() {
            memo.canonical.insert(path.to_path_buf(), resolved.clone());
        }
    });
    resolved
}

/// The configuration the open scope uses, loaded once; `None` without a scope.
/// The engine has one configuration type; asking for another one loads it anew.
pub fn config<T: Any + Send + Sync>(load: impl FnOnce() -> Arc<T>) -> Option<Arc<T>> {
    let hit = MEMO.with(|memo| memo.borrow().as_ref().map(|memo| memo.config.clone()))?;
    if let Some(config) = hit.and_then(|config| config.downcast::<T>().ok()) {
        return Some(config);
    }
    let loaded = load();
    MEMO.with(|memo| {
        if let Some(memo) = memo.borrow_mut().as_mut() {
            memo.config = Some(Arc::clone(&loaded) as Arc<dyn Any + Send + Sync>);
        }
    });
    Some(loaded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static CALLS: AtomicUsize = AtomicUsize::new(0);

    fn counting(path: &Path) -> PathBuf {
        CALLS.fetch_add(1, Ordering::SeqCst);
        path.join("resolved")
    }

    #[test]
    fn fixed_inputs_resolve_once_per_scope_and_are_forgotten_after_it() {
        CALLS.store(0, Ordering::SeqCst);
        let path = Path::new("/scan-memo-root");
        // Without a scope every call resolves.
        canonical_fixed(path, counting);
        canonical_fixed(path, counting);
        assert_eq!(CALLS.load(Ordering::SeqCst), 2);
        {
            let _scope = enter();
            assert!(active());
            let first = canonical_fixed(path, counting);
            {
                // A nested scope shares the outer memo and does not end it.
                let _inner = enter();
                assert_eq!(canonical_fixed(path, counting), first);
            }
            assert!(active());
            assert_eq!(canonical_fixed(path, counting), first);
            assert_eq!(CALLS.load(Ordering::SeqCst), 3);
        }
        assert!(!active());
        canonical_fixed(path, counting);
        assert_eq!(CALLS.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn the_configuration_loads_once_per_scope_only() {
        let loads = AtomicUsize::new(0);
        let load = || {
            loads.fetch_add(1, Ordering::SeqCst);
            Arc::new(String::from("configuration"))
        };
        assert!(config(load).is_none());
        assert_eq!(loads.load(Ordering::SeqCst), 0);
        let _scope = enter();
        let first = config(load).unwrap();
        let second = config(load).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(loads.load(Ordering::SeqCst), 1);
    }
}
