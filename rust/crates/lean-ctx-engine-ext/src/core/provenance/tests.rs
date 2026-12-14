// SPDX-License-Identifier: Apache-2.0
use std::thread;

use lean_ctx_time::UtcDateTime;
use tempfile::tempdir;

use super::{
    CheckpointLinkState, CheckpointRecord, ObservationConfidence, ProvenanceRecord,
    ProvenanceStore, ProvenanceTracker,
};

/// A store keyed by the SHA-256 of the raw path (releases up to 3.12.0) is
/// moved to the `hash_project_root` key and keeps its records.
#[test]
fn tracker_adopts_a_store_under_the_legacy_path_hash() {
    use sha2::{Digest, Sha256};
    let data = tempdir().expect("data dir");
    let project = tempdir().expect("project dir");
    let root = project.path().to_string_lossy().into_owned();
    let legacy_key = hex::encode(Sha256::digest(root.as_bytes()));
    let legacy = ProvenanceStore::with_data_dir(data.path(), &legacy_key).expect("legacy store");
    legacy
        .record_file_touch(record("src/old.rs", "session-1", "op-legacy"))
        .expect("legacy record");

    let tracker = ProvenanceTracker::open_in(data.path(), project.path()).expect("tracker");
    assert_eq!(
        tracker.store().project_hash(),
        crate::core::project_hash::hash_project_root(&root)
    );
    assert_eq!(tracker.store().query_by_path("src/old.rs").len(), 1);
    assert!(!data.path().join("provenance").join(&legacy_key).exists());
}

fn store() -> (tempfile::TempDir, ProvenanceStore) {
    let directory = tempdir().expect("create temporary provenance directory");
    let store = ProvenanceStore::with_data_dir(directory.path(), "test-project")
        .expect("create provenance store");
    (directory, store)
}

fn record(path: &str, session_id: &str, operation_id: &str) -> ProvenanceRecord {
    ProvenanceRecord {
        project_hash: "test-project".to_owned(),
        session_id: session_id.to_owned(),
        agent_id: "agent-1".to_owned(),
        operation_id: operation_id.to_owned(),
        path: path.to_owned(),
        tool: "ctx_patch".to_owned(),
        observed_at: UtcDateTime::now(),
        before_sha256: Some("before".to_owned()),
        after_sha256: Some("after".to_owned()),
        lines_added: 3,
        lines_removed: 1,
        confidence: ObservationConfidence::Verified,
        ..ProvenanceRecord::default()
    }
}

#[test]
fn test_record_and_query_file_touch() {
    let (_directory, store) = store();
    let id = store
        .record_file_touch(record("src/lib.rs", "session-1", "operation-1"))
        .expect("record file touch");

    let records = store.query_by_path("src/lib.rs");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].id, id);
    assert_eq!(records[0].confidence, ObservationConfidence::Verified);
}

#[test]
fn test_record_checkpoint() {
    let (_directory, store) = store();
    let id = store
        .record_checkpoint(CheckpointRecord {
            session_id: "session-1".to_owned(),
            commit_sha: "abc123".to_owned(),
            link_state: CheckpointLinkState::Orphaned,
            observed_at: UtcDateTime::now(),
            files_touched: 2,
            insertions: 4,
            deletions: 1,
            ..CheckpointRecord::default()
        })
        .expect("record checkpoint");

    let records = store.query_checkpoints(Some("session-1"));
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].id, id);
    assert_eq!(records[0].commit_sha, "abc123");
}

#[test]
fn test_query_by_path_filters_correctly() {
    let (_directory, store) = store();
    store
        .record_file_touch(record("src/a.rs", "session-1", "operation-1"))
        .expect("record first touch");
    store
        .record_file_touch(record("src/b.rs", "session-1", "operation-2"))
        .expect("record second touch");

    let records = store.query_by_path("src/a.rs");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].path, "src/a.rs");
}

#[test]
fn test_query_by_session() {
    let (_directory, store) = store();
    store
        .record_file_touch(record("src/a.rs", "session-1", "operation-1"))
        .expect("record first touch");
    store
        .record_file_touch(record("src/a.rs", "session-2", "operation-2"))
        .expect("record second touch");

    let records = store.query_by_session("session-2");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].session_id, "session-2");
}

#[test]
fn test_observe_edit_creates_record() {
    let (directory, store) = store();
    let tracker = ProvenanceTracker::with_store(store.clone(), directory.path());

    let id = tracker
        .observe_edit(
            "src/lib.rs",
            "ctx_patch",
            "before",
            "after",
            4,
            2,
            "session-1",
            "agent-1",
        )
        .expect("observe edit");

    let records = store.query_by_path("src/lib.rs");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].id, id);
    assert_eq!(records[0].lines_added, 4);
}

#[test]
fn test_link_decisions() {
    let (directory, store) = store();
    let tracker = ProvenanceTracker::with_store(store.clone(), directory.path());
    let id = tracker
        .observe_edit(
            "src/lib.rs",
            "ctx_patch",
            "before",
            "after",
            1,
            0,
            "session-1",
            "agent-1",
        )
        .expect("observe edit");

    tracker
        .link_decisions(&id, vec!["decision-1".to_owned(), "decision-2".to_owned()])
        .expect("link decisions");

    assert_eq!(
        store.query_by_path("src/lib.rs")[0].decision_ids,
        vec!["decision-1", "decision-2"]
    );
}

#[test]
fn test_provenance_id_format() {
    let (_directory, store) = store();
    let id = store
        .record_file_touch(record("src/lib.rs", "session-1", "operation-1"))
        .expect("record file touch");

    assert!(id.starts_with("prov-"));
    assert_eq!(id.len(), 37);
    assert!(id[5..].bytes().all(|byte| byte.is_ascii_hexdigit()));
}

#[test]
fn test_serde_roundtrip() {
    let mut original = record("src/lib.rs", "session-1", "operation-1");
    original.decision_ids = vec!["decision-1".to_owned()];
    original.checkpoint_id = Some("ckpt-1".to_owned());

    let serialized = serde_json::to_string(&original).expect("serialize provenance record");
    let restored: ProvenanceRecord =
        serde_json::from_str(&serialized).expect("deserialize provenance record");
    assert_eq!(restored, original);
}

#[test]
fn test_concurrent_writes() {
    let (_directory, store) = store();
    let handles = (0..8)
        .map(|number| {
            let store = store.clone();
            thread::spawn(move || {
                store
                    .record_file_touch(record(
                        &format!("src/{number}.rs"),
                        "session-1",
                        &format!("operation-{number}"),
                    ))
                    .expect("concurrent write")
            })
        })
        .collect::<Vec<_>>();

    for handle in handles {
        handle.join().expect("writer thread completes");
    }
    assert_eq!(store.query_by_session("session-1").len(), 8);
}

fn writer_temporaries(store: &ProvenanceStore) -> Vec<String> {
    let parent = store.storage_path().parent().expect("store parent");
    let mut names = std::fs::read_dir(parent)
        .expect("read store directory")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| {
            name.starts_with(".provenance.jsonl.")
                && std::path::Path::new(name)
                    .extension()
                    .is_some_and(|ext| ext == "tmp")
        })
        .collect::<Vec<_>>();
    names.sort();
    names
}

/// #2334: a writer killed between creating its temporary and the rename
/// leaves `.provenance.jsonl.<hex>.tmp`; the next writer reclaims it under
/// the lock and leaves files that only look similar alone.
#[test]
fn writer_reclaims_temporaries_left_by_a_dead_writer() {
    let (_directory, store) = store();
    store
        .record_file_touch(record("src/a.rs", "session-1", "op-1"))
        .expect("first record");
    let parent = store.storage_path().parent().expect("store parent");
    let orphan = parent.join(".provenance.jsonl.0123456789abcdef0123456789abcdef.tmp");
    std::fs::write(&orphan, "{\"record_type\":\"file_touch\",\"rec").expect("plant orphan");
    let lookalikes = [
        parent.join(".provenance.jsonl.notes.tmp"),
        parent.join(".provenance.jsonl.backup"),
        parent.join("other.tmp"),
    ];
    for path in &lookalikes {
        std::fs::write(path, "keep").expect("plant lookalike");
    }

    store
        .record_file_touch(record("src/b.rs", "session-1", "op-2"))
        .expect("second record");

    assert!(!orphan.exists(), "dead writer temporary must be reclaimed");
    assert_eq!(
        writer_temporaries(&store),
        vec![".provenance.jsonl.notes.tmp".to_owned()],
        "a lookalike without a hex token stays"
    );
    for path in &lookalikes {
        assert!(path.exists(), "{} must stay", path.display());
    }
    assert_eq!(store.query_by_session("session-1").len(), 2);
}

/// The reclaim runs only under the exclusive lock: while another holder owns
/// it, a writer neither touches temporaries nor the store.
#[test]
fn temporaries_are_reclaimed_only_while_holding_the_lock() {
    let (_directory, store) = store();
    store
        .record_file_touch(record("src/a.rs", "session-1", "op-1"))
        .expect("first record");
    let parent = store
        .storage_path()
        .parent()
        .expect("store parent")
        .to_path_buf();
    let orphan = parent.join(".provenance.jsonl.fedcba9876543210fedcba9876543210.tmp");
    std::fs::write(&orphan, "partial").expect("plant orphan");

    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(parent.join(".provenance.lock"))
        .expect("open lock");
    let guard = lean_ctx::core::file_lock::FlockGuard::exclusive(lock_file).expect("hold lock");

    let writer = {
        let store = store.clone();
        thread::spawn(move || store.record_file_touch(record("src/b.rs", "session-1", "op-2")))
    };
    thread::sleep(std::time::Duration::from_millis(200));
    assert!(orphan.exists(), "no reclaim without the lock");
    assert_eq!(store.query_by_session("session-1").len(), 1);

    drop(guard);
    writer
        .join()
        .expect("writer thread")
        .expect("second record");
    assert!(!orphan.exists());
    assert!(writer_temporaries(&store).is_empty());
    assert_eq!(store.query_by_session("session-1").len(), 2);
}

#[cfg(unix)]
fn inode(path: &std::path::Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).expect("store metadata").ino()
}

/// #2334: a mutation that changes nothing (duplicate `operation_id`, an
/// update setting the same values) does not rewrite the store file.
#[test]
fn unchanged_mutations_do_not_rewrite_the_store() {
    let (_directory, store) = store();
    let id = store
        .record_file_touch(record("src/a.rs", "session-1", "op-1"))
        .expect("first record");
    let path = store.storage_path().to_path_buf();
    let before = std::fs::read(&path).expect("store bytes");
    #[cfg(unix)]
    let before_inode = inode(&path);

    let duplicate = store
        .record_file_touch(record("src/a.rs", "session-1", "op-1"))
        .expect("duplicate record");
    assert_eq!(duplicate, id);
    store
        .update_file_touch(&id, |record| record.lines_added = 3)
        .expect("same-value update");

    assert_eq!(std::fs::read(&path).expect("store bytes"), before);
    #[cfg(unix)]
    assert_eq!(inode(&path), before_inode, "no atomic replace happened");
    assert!(writer_temporaries(&store).is_empty());

    store
        .update_file_touch(&id, |record| record.lines_added = 4)
        .expect("real update");
    assert_ne!(std::fs::read(&path).expect("store bytes"), before);
    #[cfg(unix)]
    assert_ne!(
        inode(&path),
        before_inode,
        "a real change is replaced atomically"
    );
    assert_eq!(store.query_by_path("src/a.rs")[0].lines_added, 4);
}
