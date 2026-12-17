// SPDX-License-Identifier: Apache-2.0
//! Bounded retention of the provenance store (GH #2334).
use lean_ctx_time::UtcDateTime;
use tempfile::tempdir;

use super::{
    CheckpointLinkState, CheckpointRecord, ProvenanceRecord, ProvenanceStore, ProvenanceTracker,
    Retention,
};

const DAY: i64 = 24 * 60 * 60;

fn days_ago(days: i64) -> UtcDateTime {
    UtcDateTime::from_timestamp(UtcDateTime::now().timestamp() - days * DAY, 0).expect("timestamp")
}

fn touch(id: &str, age_days: i64) -> ProvenanceRecord {
    ProvenanceRecord {
        id: id.to_owned(),
        session_id: "session-1".to_owned(),
        operation_id: format!("op-{id}"),
        path: format!("src/{id}.rs"),
        tool: "ctx_patch".to_owned(),
        observed_at: days_ago(age_days),
        ..ProvenanceRecord::default()
    }
}

fn checkpoint(id: &str, age_days: i64, provenance_ids: &[&str]) -> CheckpointRecord {
    CheckpointRecord {
        id: id.to_owned(),
        session_id: "session-1".to_owned(),
        commit_sha: format!("sha-{id}"),
        link_state: CheckpointLinkState::Linked,
        provenance_ids: provenance_ids.iter().map(|id| (*id).to_owned()).collect(),
        observed_at: days_ago(age_days),
        ..CheckpointRecord::default()
    }
}

/// A store whose policy floor is `policy_days`, seeded through a handle that
/// keeps everything, so the seeded ages survive the seeding writes.
fn seeded(
    directory: &tempfile::TempDir,
    retention: Retention,
    policy_days: Option<u32>,
    touches: &[ProvenanceRecord],
    checkpoints: &[CheckpointRecord],
) -> ProvenanceStore {
    let open = || ProvenanceStore::with_data_dir(directory.path(), "test-project").expect("store");
    let seeder = open()
        .with_retention(Retention {
            max_age_days: None,
            protect_hours: 0,
            max_bytes: u64::MAX,
        })
        .with_fixed_audit_floor(None);
    for record in touches {
        seeder
            .record_file_touch(record.clone())
            .expect("seed touch");
    }
    for record in checkpoints {
        seeder
            .record_checkpoint(record.clone())
            .expect("seed checkpoint");
    }
    open()
        .with_retention(retention)
        .with_fixed_audit_floor(policy_days)
}

fn touch_ids(store: &ProvenanceStore) -> Vec<String> {
    let mut ids: Vec<String> = store
        .query_by_session("session-1")
        .into_iter()
        .map(|record| record.id)
        .collect();
    ids.sort();
    ids
}

fn checkpoint_ids(store: &ProvenanceStore) -> Vec<String> {
    let mut ids: Vec<String> = store
        .query_checkpoints(None)
        .into_iter()
        .map(|record| record.id)
        .collect();
    ids.sort();
    ids
}

/// A changing write removes records past `retention_days` and keeps young
/// ones, including those inside the protected window.
#[test]
fn a_changing_write_prunes_old_records_and_keeps_young_ones() {
    let directory = tempdir().expect("tempdir");
    let store = seeded(
        &directory,
        Retention::from_days(30),
        None,
        &[touch("old", 40), touch("young", 10), touch("fresh", 0)],
        &[],
    );
    store.record_file_touch(touch("new", 0)).expect("write");
    assert_eq!(touch_ids(&store), ["fresh", "new", "young"]);
}

/// `retention_days = 0` keeps records by age forever.
#[test]
fn zero_retention_days_keeps_records_by_age() {
    assert_eq!(Retention::from_days(0).max_age_days, None);
    let directory = tempdir().expect("tempdir");
    let store = seeded(
        &directory,
        Retention::from_days(0),
        None,
        &[touch("ancient", 4000)],
        &[],
    );
    store.record_file_touch(touch("new", 0)).expect("write");
    assert_eq!(touch_ids(&store), ["ancient", "new"]);
}

/// Checkpoints and touches go as closed groups: an old touch a young
/// checkpoint references stays, an old checkpoint goes with its old touches,
/// and no retained record names a removed one.
#[test]
fn linked_records_are_pruned_only_as_whole_groups() {
    let directory = tempdir().expect("tempdir");
    let mut old_linked = touch("old-linked", 40);
    old_linked.checkpoint_id = Some("ckpt-young".to_owned());
    let mut old_closed = touch("old-closed", 50);
    old_closed.checkpoint_id = Some("ckpt-old".to_owned());
    let store = seeded(
        &directory,
        Retention::from_days(30),
        None,
        &[old_linked, old_closed, touch("old-back-ref", 45)],
        &[
            checkpoint("ckpt-young", 1, &["old-linked"]),
            checkpoint("ckpt-old", 35, &["old-closed", "old-back-ref"]),
        ],
    );
    store.record_file_touch(touch("new", 0)).expect("write");

    assert_eq!(touch_ids(&store), ["new", "old-linked"]);
    assert_eq!(checkpoint_ids(&store), ["ckpt-young"]);
    let kept: Vec<String> = touch_ids(&store);
    for record in store.query_checkpoints(None) {
        for id in &record.provenance_ids {
            assert!(kept.contains(id), "dangling provenance id {id}");
        }
    }
}

/// A touch linked to a decision or a ledger event is never pruned.
#[test]
fn decision_and_ledger_links_pin_records() {
    let directory = tempdir().expect("tempdir");
    let mut decided = touch("decided", 400);
    decided.decision_ids = vec!["decision-1".to_owned()];
    let mut ledgered = touch("ledgered", 400);
    ledgered.ledger_event_id = Some("event-1".to_owned());
    let store = seeded(
        &directory,
        Retention {
            max_bytes: 1,
            ..Retention::from_days(30)
        },
        None,
        &[decided, ledgered, touch("plain", 400)],
        &[],
    );
    store.record_file_touch(touch("new", 0)).expect("write");
    assert_eq!(touch_ids(&store), ["decided", "ledgered", "new"]);
}

/// Over the size ceiling even a no-op mutation prunes, oldest group first,
/// down to the ceiling; groups inside the protected window stay although the
/// store remains over it.
#[test]
fn the_size_ceiling_is_enforced_oldest_first() {
    let directory = tempdir().expect("tempdir");
    let touches: Vec<ProvenanceRecord> = (0..10)
        .map(|n| touch(&format!("t{n:02}"), 20 - n))
        .chain([touch("protected", 0)])
        .collect();
    let unbounded = Retention {
        max_age_days: None,
        protect_hours: 24,
        max_bytes: u64::MAX,
    };
    let seeder = seeded(&directory, unbounded, None, &touches, &[]);
    // Exactly the last four lines (`t07`..`t09`, `protected`) fit.
    let content = std::fs::read_to_string(seeder.storage_path()).expect("content");
    let last_four: usize = content.lines().rev().take(4).map(|l| l.len() + 1).sum();
    let retention = Retention {
        max_bytes: last_four as u64,
        ..unbounded
    };
    let store = seeder.with_retention(retention);

    // A duplicate operation: the mutation itself changes nothing.
    store
        .record_file_touch(touch("t09", 11))
        .expect("duplicate write");
    let size = std::fs::metadata(store.storage_path()).expect("size").len();
    assert!(
        size <= retention.max_bytes,
        "{size} > {}",
        retention.max_bytes
    );
    assert_eq!(touch_ids(&store), ["protected", "t07", "t08", "t09"]);

    let tiny = ProvenanceStore::with_data_dir(directory.path(), "test-project")
        .expect("store")
        .with_retention(Retention {
            max_bytes: 1,
            ..retention
        })
        .with_fixed_audit_floor(None);
    tiny.record_file_touch(touch("new", 0)).expect("write");
    assert_eq!(touch_ids(&tiny), ["new", "protected"]);
}

/// A policy's `audit_retention_days` wins over `retention_days` and over the
/// size ceiling: nothing younger than it is pruned.
#[test]
fn policy_audit_retention_wins() {
    let directory = tempdir().expect("tempdir");
    let store = seeded(
        &directory,
        Retention {
            max_bytes: 1,
            ..Retention::from_days(30)
        },
        Some(365),
        &[
            touch("forty", 40),
            touch("three-hundred", 300),
            touch("ancient", 400),
        ],
        &[],
    );
    store.record_file_touch(touch("new", 0)).expect("write");
    assert_eq!(touch_ids(&store), ["forty", "new", "three-hundred"]);
}

/// Without a project root the policy cannot be checked, so nothing is pruned.
#[test]
fn an_unknown_policy_prunes_nothing() {
    let directory = tempdir().expect("tempdir");
    let seeded = seeded(
        &directory,
        Retention::from_days(30),
        None,
        &[touch("old", 40)],
        &[],
    );
    drop(seeded);
    let store = ProvenanceStore::with_data_dir(directory.path(), "test-project")
        .expect("store")
        .with_retention(Retention {
            max_bytes: 1,
            ..Retention::from_days(30)
        });
    store.record_file_touch(touch("new", 0)).expect("write");
    assert_eq!(touch_ids(&store), ["new", "old"]);
}

/// The tracker reads the floor from the project's real policy pack.
#[test]
fn the_tracker_honors_the_project_policy_pack() {
    let _lock = crate::core::data_dir::test_env_lock();
    let data = tempdir().expect("data dir");
    crate::test_env::set_var(
        "LEAN_CTX_DATA_DIR",
        data.path().to_string_lossy().to_string(),
    );
    let project = tempdir().expect("project dir");
    std::fs::create_dir_all(project.path().join(".lean-ctx")).expect("pack dir");
    std::fs::write(
        project.path().join(".lean-ctx/policy.toml"),
        "name = \"retention-test\"\nversion = \"1.0.0\"\ndescription = \"t\"\n\n\
         [context]\naudit_retention_days = 365\n",
    )
    .expect("pack");

    let tracker = ProvenanceTracker::open_in(data.path(), project.path()).expect("tracker");
    let open = || tracker.store().clone();
    let seeder = open().with_retention(Retention {
        max_age_days: None,
        protect_hours: 0,
        max_bytes: u64::MAX,
    });
    for record in [touch("forty", 40), touch("ancient", 400)] {
        seeder.record_file_touch(record).expect("seed");
    }
    // 30 days alone would remove `forty`; the pack's 365 days keep it.
    let store = open().with_retention(Retention::from_days(30));
    store.record_file_touch(touch("new", 0)).expect("write");
    let ids = touch_ids(&store);
    crate::test_env::remove_var("LEAN_CTX_DATA_DIR");
    assert_eq!(ids, ["forty", "new"]);
}

/// Below the ceiling, a no-op mutation does not rewrite the store even when
/// expired records are on disk.
#[test]
fn a_no_op_mutation_does_not_rewrite_to_prune() {
    let directory = tempdir().expect("tempdir");
    let store = seeded(
        &directory,
        Retention::from_days(30),
        None,
        &[touch("old", 40), touch("young", 1)],
        &[],
    );
    let path = store.storage_path().to_path_buf();
    let before = std::fs::read(&path).expect("store bytes");

    store
        .record_file_touch(touch("young", 1))
        .expect("duplicate write");
    store
        .update_file_touch("young", |record| record.lines_added = 0)
        .expect("same-value update");

    assert_eq!(std::fs::read(&path).expect("store bytes"), before);
    assert_eq!(touch_ids(&store), ["old", "young"]);
}

/// A pruning rewrite stays atomic: it reclaims a dead writer's temporary,
/// leaves none of its own, and the store holds whole, parseable lines.
#[test]
fn a_pruning_rewrite_keeps_the_crash_safety_invariants() {
    let directory = tempdir().expect("tempdir");
    let store = seeded(
        &directory,
        Retention::from_days(30),
        None,
        &[touch("old", 40), touch("young", 1)],
        &[],
    );
    let parent = store.storage_path().parent().expect("parent").to_path_buf();
    let orphan = parent.join(".provenance.jsonl.00ff.tmp");
    std::fs::write(&orphan, b"partial").expect("orphan");

    store.record_file_touch(touch("new", 0)).expect("write");

    assert!(!orphan.exists(), "dead writer's temporary reclaimed");
    let leftovers: Vec<_> = std::fs::read_dir(&parent)
        .expect("dir")
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    let content = std::fs::read_to_string(store.storage_path()).expect("content");
    assert!(content.ends_with('\n'));
    for line in content.lines() {
        serde_json::from_str::<serde_json::Value>(line).expect("whole line");
    }
    assert_eq!(touch_ids(&store), ["new", "young"]);
}
