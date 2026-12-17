// SPDX-License-Identifier: Apache-2.0
//! Bounded retention of the provenance store (GH #2334).
//!
//! Records are pruned only while the store is rewritten under its exclusive
//! lock: by age when a mutation changed the records anyway, and by size when
//! the store is over its ceiling. A no-op mutation below the ceiling never
//! causes a rewrite.
//!
//! **Closed groups, never single records.** Checkpoints and file touches
//! reference each other (`CheckpointRecord::provenance_ids`,
//! `ProvenanceRecord::checkpoint_id`). A checkpoint and every touch linked to
//! it, in either direction, form one group, and a group is kept or removed as
//! a whole, so no retained record ever names a removed one. A group's age is
//! the age of its newest record.
//!
//! **Protected**, whatever their age or the store's size:
//! - groups whose newest record is younger than the protected window
//!   ([`PROTECT_HOURS`], the receipt store's window);
//! - groups younger than the active policy pack's `audit_retention_days`:
//!   when a policy demands longer retention than `[provenance] retention_days`,
//!   the policy wins, for the size ceiling too;
//! - groups with a touch linked to a decision or a ledger event: other stores
//!   refer to those records by ID.
//!
//! When the policy cannot be established (no project root, a configured pack
//! that does not resolve), nothing is pruned. The policy is resolved only
//! when a group would actually be removed.

use std::collections::HashMap;
use std::path::PathBuf;

use lean_ctx::core::context_admission::receipt_store::retention::PROTECT_HOURS;

use super::store::StoredRecord;

/// Serialized size the store is brought under, oldest closed group first —
/// the per-scope ceiling of the other JSONL-style stores
/// (`core::a2a::dlq::MAX_STORE_BYTES`). Every mutation reads the whole file,
/// so this also bounds the cost of each write.
pub const MAX_STORE_BYTES: u64 = 8 * 1024 * 1024;

const SECONDS_PER_HOUR: i64 = 60 * 60;
const SECONDS_PER_DAY: i64 = 24 * SECONDS_PER_HOUR;

/// The bounds applied whenever the store is rewritten.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
    /// Groups older than this many days are removed; `None` keeps by age forever.
    pub max_age_days: Option<u64>,
    /// Groups younger than this many hours are never removed.
    pub protect_hours: u64,
    /// The serialized store is brought under this many bytes.
    pub max_bytes: u64,
}

impl Retention {
    /// `[provenance] retention_days`, where `0` keeps records by age forever.
    #[must_use]
    pub fn from_days(retention_days: u64) -> Self {
        Self {
            max_age_days: (retention_days > 0).then_some(retention_days),
            protect_hours: PROTECT_HOURS,
            max_bytes: MAX_STORE_BYTES,
        }
    }

    /// The bounds of the loaded configuration.
    #[must_use]
    pub fn configured() -> Self {
        Self::from_days(
            lean_ctx::core::config::Config::load()
                .provenance
                .retention_days,
        )
    }
}

impl Default for Retention {
    fn default() -> Self {
        Self::from_days(
            lean_ctx::core::config::provenance::ProvenanceConfig::default().retention_days,
        )
    }
}

/// Where the audit retention floor of the active policy pack comes from.
#[derive(Debug, Clone)]
pub(super) enum AuditFloor {
    /// No project root is known, so the policy cannot be checked: nothing is pruned.
    Unknown,
    /// The project whose active policy pack is resolved before anything is pruned.
    Project(PathBuf),
    /// A fixed `audit_retention_days`, for tests.
    #[cfg(test)]
    Fixed(Option<u32>),
}

impl AuditFloor {
    /// The policy's `audit_retention_days`; `Err` when it cannot be established.
    fn resolve(&self) -> Result<Option<u32>, String> {
        match self {
            Self::Unknown => Err("no project root to resolve the policy for".to_owned()),
            Self::Project(root) => lean_ctx::core::policy::runtime::for_project(root)
                .map(|policy| policy.and_then(|policy| policy.resolved.audit_retention_days)),
            #[cfg(test)]
            Self::Fixed(days) => Ok(*days),
        }
    }
}

/// One closed group: the indices of its records, its newest timestamp, and
/// whether a decision or ledger link pins it.
struct Group {
    members: Vec<usize>,
    newest: i64,
    pinned: bool,
}

/// Removes expired closed groups from `records`, keeping the order of the
/// rest. `by_age`: the mutation rewrites the store anyway, so groups past
/// `max_age_days` go; `serialized_len`: the store's current size. Returns
/// whether anything was removed.
pub(super) fn prune(
    records: &mut Vec<StoredRecord>,
    retention: &Retention,
    floor: &AuditFloor,
    now: i64,
    by_age: bool,
    serialized_len: u64,
) -> bool {
    let over_cap = serialized_len > retention.max_bytes;
    if !by_age && !over_cap {
        return false;
    }
    let protect = i64::try_from(retention.protect_hours)
        .unwrap_or(i64::MAX)
        .saturating_mul(SECONDS_PER_HOUR);
    let max_age = retention
        .max_age_days
        .filter(|_| by_age)
        .map(days_to_seconds);
    let mut candidates: Vec<Group> = groups(records)
        .into_iter()
        .filter(|group| !group.pinned && now.saturating_sub(group.newest) > protect)
        .collect();
    let expired_by_age = |group: &Group, min_age: i64| {
        max_age.is_some_and(|max_age| now.saturating_sub(group.newest) > max_age.max(min_age))
    };
    if candidates.is_empty() || (!over_cap && !candidates.iter().any(|g| expired_by_age(g, 0))) {
        return false;
    }

    let Ok(policy_days) = floor.resolve() else {
        return false;
    };
    let min_age = policy_days
        .map_or(0, |days| days_to_seconds(u64::from(days)))
        .max(protect);
    candidates.retain(|group| now.saturating_sub(group.newest) > min_age);
    // Oldest first; the first member's position breaks ties deterministically.
    candidates.sort_by_key(|group| (group.newest, group.members[0]));

    let mut remove = vec![false; records.len()];
    let mut size = serialized_len;
    let mut removed_any = false;
    for group in &candidates {
        let by_age_now = expired_by_age(group, min_age);
        if !by_age_now && size <= retention.max_bytes {
            continue;
        }
        for &index in &group.members {
            remove[index] = true;
            size = size.saturating_sub(line_len(&records[index]));
        }
        removed_any = true;
    }
    if removed_any {
        let mut index = 0;
        records.retain(|_| {
            let keep = !remove[index];
            index += 1;
            keep
        });
    }
    removed_any
}

fn days_to_seconds(days: u64) -> i64 {
    i64::try_from(days)
        .unwrap_or(i64::MAX)
        .saturating_mul(SECONDS_PER_DAY)
}

/// The serialized length of one store line, newline included.
fn line_len(record: &StoredRecord) -> u64 {
    serde_json::to_string(record).map_or(0, |line| line.len() as u64 + 1)
}

/// Partitions `records` into closed groups (union-find over the
/// checkpoint/touch references), in order of each group's first record.
fn groups(records: &[StoredRecord]) -> Vec<Group> {
    let mut parent: Vec<usize> = (0..records.len()).collect();
    let mut touches = HashMap::new();
    let mut checkpoints = HashMap::new();
    for (index, record) in records.iter().enumerate() {
        match record {
            StoredRecord::FileTouch(touch) => touches.entry(touch.id.as_str()).or_insert(index),
            StoredRecord::Checkpoint(checkpoint) => {
                checkpoints.entry(checkpoint.id.as_str()).or_insert(index)
            }
        };
    }
    for (index, record) in records.iter().enumerate() {
        match record {
            StoredRecord::FileTouch(touch) => {
                if let Some(&other) = touch
                    .checkpoint_id
                    .as_deref()
                    .and_then(|id| checkpoints.get(id))
                {
                    union(&mut parent, index, other);
                }
            }
            StoredRecord::Checkpoint(checkpoint) => {
                for id in &checkpoint.provenance_ids {
                    if let Some(&other) = touches.get(id.as_str()) {
                        union(&mut parent, index, other);
                    }
                }
            }
        }
    }

    let mut by_root: HashMap<usize, usize> = HashMap::new();
    let mut groups: Vec<Group> = Vec::new();
    for (index, record) in records.iter().enumerate() {
        let root = find(&mut parent, index);
        let slot = *by_root.entry(root).or_insert_with(|| {
            groups.push(Group {
                members: Vec::new(),
                newest: i64::MIN,
                pinned: false,
            });
            groups.len() - 1
        });
        let group = &mut groups[slot];
        group.members.push(index);
        let (observed_at, pinned) = match record {
            StoredRecord::FileTouch(touch) => (
                touch.observed_at,
                !touch.decision_ids.is_empty() || touch.ledger_event_id.is_some(),
            ),
            StoredRecord::Checkpoint(checkpoint) => (checkpoint.observed_at, false),
        };
        group.newest = group.newest.max(observed_at.timestamp());
        group.pinned |= pinned;
    }
    groups
}

fn find(parent: &mut [usize], mut index: usize) -> usize {
    while parent[index] != index {
        parent[index] = parent[parent[index]];
        index = parent[index];
    }
    index
}

fn union(parent: &mut [usize], left: usize, right: usize) {
    let (left, right) = (find(parent, left), find(parent, right));
    if left != right {
        parent[left.max(right)] = left.min(right);
    }
}
