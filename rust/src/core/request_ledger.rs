// SPDX-License-Identifier: Apache-2.0
//! Request ledger of a serving process (#2197).
//!
//! A worker that stops answering looks the same from outside whether it is
//! idle, saturated, or stuck in one handler. The ledger tells them apart
//! without touching the request queue: it counts every admitted request and
//! exactly one outcome per request, keeps the oldest pending request's method
//! and stage, and remembers the last `tools/call` completion separately from
//! the last `initialize`.
//!
//! Privacy: only method names (`tools/call:ctx_read`, never arguments, paths
//! or content) are kept, truncated, and the pending set is bounded.
//!
//! A serving process publishes its snapshot to `<data_dir>/requests/<pid>.json`
//! from a dedicated thread, so `lean-ctx doctor` can read it even when every
//! request worker is busy. In-process, the HTTP `/v1/health` route serves the
//! same snapshot.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Pending requests whose method and stage are tracked; beyond that a request
/// is still counted, but its stage is reported as unknown.
const MAX_TRACKED_PENDING: usize = 4_096;
/// Longest method name kept (bytes, cut at a character boundary).
const MAX_METHOD_BYTES: usize = 64;
/// How often the publisher thread looks for a change.
const PUBLISH_INTERVAL: Duration = Duration::from_secs(2);
/// A live publisher rewrites its snapshot at least this often, so a reader
/// can tell a running process from a file a dead one left behind.
pub const HEARTBEAT: Duration = Duration::from_secs(10);
/// Snapshots older than this belong to a process that is gone.
pub const STALE_AFTER: Duration = Duration::from_secs(120);

/// Where a pending request is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Admitted, not yet handed to the tool handler.
    PreDispatch,
    /// Inside the tool handler.
    Handler,
    /// The handler returned; the response is being finalized.
    Finalizing,
}

impl Stage {
    pub fn label(self) -> &'static str {
        match self {
            Self::PreDispatch => "pre-dispatch",
            Self::Handler => "handler",
            Self::Finalizing => "finalizing",
        }
    }
}

/// How a request ended. Each admitted request ends exactly once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    Errored,
    /// The client cancelled or disconnected before a response.
    Abandoned,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRequest {
    pub method: String,
    pub stage: Stage,
    pub admitted_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionRecord {
    pub method: String,
    pub outcome: Outcome,
    pub finished_at_ms: u64,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseRecord {
    pub name: String,
    pub running_ms: u64,
}

/// One point-in-time view of the ledger. `None` fields are unknown or did not
/// happen yet; renderers spell them out instead of guessing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RequestLedgerSnapshot {
    pub pid: u32,
    /// `mcp-stdio`, `http` or `daemon`.
    pub kind: String,
    /// The process's producer identity, distinct per start.
    pub generation: String,
    pub started_at_ms: u64,
    pub snapshot_at_ms: u64,
    pub admitted: u64,
    pub completed: u64,
    pub errored: u64,
    pub refused: u64,
    pub abandoned: u64,
    pub pending: u64,
    /// Pending requests beyond the tracked bound (their stage is unknown).
    pub untracked_pending: u64,
    pub oldest_pending: Option<PendingRequest>,
    pub last_tool_completion: Option<CompletionRecord>,
    pub last_initialize: Option<CompletionRecord>,
    pub current_phase: Option<PhaseRecord>,
    pub observations: crate::core::events::DetachedObservationStats,
    /// #2279: handler threads still running after their request stopped
    /// waiting for them (watchdog fired, or the request was dropped). Such a
    /// thread holds a blocking-pool slot that no pending request shows.
    #[serde(default)]
    pub orphaned_handlers: u64,
    /// The longest-orphaned of those threads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_orphaned_handler: Option<OrphanedHandler>,
}

/// A handler thread whose request no longer waits for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrphanedHandler {
    pub method: String,
    /// When its handler started.
    pub started_at_ms: u64,
    /// When its request stopped waiting.
    pub orphaned_at_ms: u64,
}

struct Tracked {
    method: String,
    stage: Stage,
    admitted_at_ms: u64,
}

struct Ledger {
    pending: BTreeMap<u64, Tracked>,
    last_tool_completion: Option<CompletionRecord>,
    last_initialize: Option<CompletionRecord>,
}

static LEDGER: Mutex<Ledger> = Mutex::new(Ledger {
    pending: BTreeMap::new(),
    last_tool_completion: None,
    last_initialize: None,
});
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static ADMITTED: AtomicU64 = AtomicU64::new(0);
static COMPLETED: AtomicU64 = AtomicU64::new(0);
static ERRORED: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);
static ABANDONED: AtomicU64 = AtomicU64::new(0);
/// Orphaned handler threads by id (ids in orphaning order).
static ORPHANS: Mutex<BTreeMap<u64, OrphanedHandler>> = Mutex::new(BTreeMap::new());
static NEXT_ORPHAN_ID: AtomicU64 = AtomicU64::new(1);
static STARTED_AT_MS: AtomicU64 = AtomicU64::new(0);
static SERVING: AtomicBool = AtomicBool::new(false);
static FINISHED: AtomicBool = AtomicBool::new(false);
static DIRTY: AtomicBool = AtomicBool::new(false);
static KIND: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

fn ledger() -> std::sync::MutexGuard<'static, Ledger> {
    LEDGER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// Method names as the ledger keeps them: printable ASCII only, bounded.
fn sanitize_method(method: &str) -> String {
    method
        .chars()
        .filter(char::is_ascii_graphic)
        .take(MAX_METHOD_BYTES)
        .collect()
}

/// Mark this process as serving requests of `kind`: observations no longer
/// block dispatch (#2196) and the snapshot publisher starts. Idempotent.
pub fn start_serving(kind: &'static str) {
    crate::core::events::enable_detached_observations();
    if SERVING.swap(true, Ordering::AcqRel) {
        return;
    }
    let _ = KIND.set(kind);
    STARTED_AT_MS.store(now_ms(), Ordering::Relaxed);
    DIRTY.store(true, Ordering::Release);
    if let Some(dir) = snapshot_dir() {
        let _ = std::thread::Builder::new()
            .name("lean-ctx-request-ledger".to_string())
            .spawn(move || publish_loop(&dir));
    }
}

pub fn serving() -> bool {
    SERVING.load(Ordering::Acquire)
}

/// Shutdown of a serving process: persist the observations still queued for
/// the detached writer (bounded by `timeout`) and withdraw this process's
/// published snapshot, so `lean-ctx doctor` does not list a stopped server.
/// Runs once; later calls return at once. Blocking — call it from a plain
/// thread or `spawn_blocking`, never directly on an async worker.
pub fn finish_serving(timeout: Duration) {
    if FINISHED.swap(true, Ordering::AcqRel) {
        return;
    }
    crate::core::events::flush_detached_observations(timeout);
    if SERVING.load(Ordering::Acquire)
        && let Some(dir) = snapshot_dir()
    {
        let _ = std::fs::remove_file(dir.join(format!("{}.json", std::process::id())));
    }
}

/// Count a request turned away before admission (rate or concurrency limit).
pub fn refused() {
    REFUSED.fetch_add(1, Ordering::Relaxed);
    DIRTY.store(true, Ordering::Release);
}

/// Admit one request. The returned guard records exactly one outcome: the
/// one passed to [`RequestGuard::finish`], or `Abandoned` when it is dropped
/// unfinished (the request future was cancelled or the client went away).
#[must_use = "the request is abandoned when the guard drops unfinished"]
pub fn begin(method: &str) -> RequestGuard {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let admitted_at_ms = now_ms();
    let method = sanitize_method(method);
    ADMITTED.fetch_add(1, Ordering::Relaxed);
    {
        let mut ledger = ledger();
        if ledger.pending.len() < MAX_TRACKED_PENDING {
            ledger.pending.insert(
                id,
                Tracked {
                    method: method.clone(),
                    stage: Stage::PreDispatch,
                    admitted_at_ms,
                },
            );
        }
    }
    DIRTY.store(true, Ordering::Release);
    RequestGuard {
        id,
        method,
        admitted_at_ms,
        finished: false,
    }
}

pub struct RequestGuard {
    id: u64,
    method: String,
    admitted_at_ms: u64,
    finished: bool,
}

impl RequestGuard {
    pub fn stage(&self, stage: Stage) {
        if let Some(tracked) = ledger().pending.get_mut(&self.id) {
            tracked.stage = stage;
        }
        DIRTY.store(true, Ordering::Release);
    }

    pub fn finish(mut self, outcome: Outcome) {
        self.record(outcome);
    }

    fn record(&mut self, outcome: Outcome) {
        if std::mem::replace(&mut self.finished, true) {
            return;
        }
        match outcome {
            Outcome::Completed => &COMPLETED,
            Outcome::Errored => &ERRORED,
            Outcome::Abandoned => &ABANDONED,
        }
        .fetch_add(1, Ordering::Relaxed);
        let finished_at_ms = now_ms();
        let record = CompletionRecord {
            method: std::mem::take(&mut self.method),
            outcome,
            finished_at_ms,
            duration_ms: finished_at_ms.saturating_sub(self.admitted_at_ms),
            age_ms: None,
        };
        {
            let mut ledger = ledger();
            ledger.pending.remove(&self.id);
            if record.method == "initialize" {
                ledger.last_initialize = Some(record);
            } else if record.method.starts_with("tools/call") {
                ledger.last_tool_completion = Some(record);
            }
        }
        DIRTY.store(true, Ordering::Release);
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.record(Outcome::Abandoned);
    }
}

fn orphans() -> std::sync::MutexGuard<'static, BTreeMap<u64, OrphanedHandler>> {
    ORPHANS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

enum HandlerState {
    Running,
    Orphaned(u64),
    Done,
}

/// Pair of guards around one handler thread (#2279): [`HandlerRun`] lives
/// on the thread, [`HandlerWait`] on the side that awaits it. When the
/// waiting side lets go first, the still-running thread is listed as
/// orphaned until it ends.
pub fn watch_handler(method: &str) -> (HandlerWait, HandlerRun) {
    let state = std::sync::Arc::new(Mutex::new(HandlerState::Running));
    (
        HandlerWait {
            state: state.clone(),
            method: sanitize_method(method),
            started_at_ms: now_ms(),
        },
        HandlerRun { state },
    )
}

/// The awaiting side's guard. Drop it once the wait is over, however it
/// ended.
pub struct HandlerWait {
    state: std::sync::Arc<Mutex<HandlerState>>,
    method: String,
    started_at_ms: u64,
}

impl Drop for HandlerWait {
    fn drop(&mut self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(*state, HandlerState::Running) {
            let id = NEXT_ORPHAN_ID.fetch_add(1, Ordering::Relaxed);
            orphans().insert(
                id,
                OrphanedHandler {
                    method: std::mem::take(&mut self.method),
                    started_at_ms: self.started_at_ms,
                    orphaned_at_ms: now_ms(),
                },
            );
            *state = HandlerState::Orphaned(id);
            DIRTY.store(true, Ordering::Release);
        }
    }
}

/// The handler thread's guard. It drops when the handler ends, also by
/// unwinding.
pub struct HandlerRun {
    state: std::sync::Arc<Mutex<HandlerState>>,
}

impl Drop for HandlerRun {
    fn drop(&mut self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let HandlerState::Orphaned(id) = *state {
            orphans().remove(&id);
            DIRTY.store(true, Ordering::Release);
        }
        *state = HandlerState::Done;
    }
}

/// The ledger now, without ages (a snapshot is a cacheable fact; ages are
/// the reader's arithmetic, see [`RequestLedgerSnapshot::with_ages`]).
pub fn snapshot() -> RequestLedgerSnapshot {
    let (oldest_pending, tracked, last_tool_completion, last_initialize) = {
        let ledger = ledger();
        // Ids are handed out in admission order, so the first key is the
        // oldest pending request.
        let oldest = ledger
            .pending
            .first_key_value()
            .map(|(_, t)| PendingRequest {
                method: t.method.clone(),
                stage: t.stage,
                admitted_at_ms: t.admitted_at_ms,
                age_ms: None,
            });
        (
            oldest,
            ledger.pending.len() as u64,
            ledger.last_tool_completion.clone(),
            ledger.last_initialize.clone(),
        )
    };
    // Outcome counters are read after the admitted counter would race; read
    // admitted last so `pending` never underflows.
    let completed = COMPLETED.load(Ordering::Relaxed);
    let errored = ERRORED.load(Ordering::Relaxed);
    let abandoned = ABANDONED.load(Ordering::Relaxed);
    let admitted = ADMITTED.load(Ordering::Relaxed);
    let pending = admitted.saturating_sub(completed + errored + abandoned);
    let (orphaned_handlers, oldest_orphaned_handler) = {
        let orphans = orphans();
        (
            orphans.len() as u64,
            orphans.first_key_value().map(|(_, o)| o.clone()),
        )
    };
    RequestLedgerSnapshot {
        pid: std::process::id(),
        kind: KIND.get().copied().unwrap_or("unknown").to_string(),
        generation: crate::core::context_os::observation::producer_instance().to_string(),
        started_at_ms: STARTED_AT_MS.load(Ordering::Relaxed),
        snapshot_at_ms: now_ms(),
        admitted,
        completed,
        errored,
        refused: REFUSED.load(Ordering::Relaxed),
        abandoned,
        pending,
        // A request stops being tracked only when the map is full. Below that
        // bound a gap between the counters and the map is a request admitted
        // between the two reads, not an untracked one.
        untracked_pending: if tracked < MAX_TRACKED_PENDING as u64 {
            0
        } else {
            pending.saturating_sub(tracked)
        },
        oldest_pending,
        last_tool_completion,
        last_initialize,
        current_phase: crate::core::phase_timing::current().map(|(name, running)| PhaseRecord {
            name: name.to_string(),
            running_ms: u64::try_from(running.as_millis()).unwrap_or(u64::MAX),
        }),
        observations: crate::core::events::detached_observation_stats(),
        orphaned_handlers,
        oldest_orphaned_handler,
    }
}

impl RequestLedgerSnapshot {
    /// Fill the `age_ms` fields relative to `now_ms`.
    #[must_use]
    pub fn with_ages(mut self, now_ms: u64) -> Self {
        if let Some(pending) = self.oldest_pending.as_mut() {
            pending.age_ms = Some(now_ms.saturating_sub(pending.admitted_at_ms));
        }
        for record in [
            self.last_tool_completion.as_mut(),
            self.last_initialize.as_mut(),
        ]
        .into_iter()
        .flatten()
        {
            record.age_ms = Some(now_ms.saturating_sub(record.finished_at_ms));
        }
        self
    }

    /// One human line for `lean-ctx doctor`.
    pub fn render(&self, now_ms: u64) -> String {
        let age = |at: u64| format_age(now_ms.saturating_sub(at));
        let oldest = if self.pending == 0 {
            "none".to_string()
        } else {
            match &self.oldest_pending {
                Some(p) => format!(
                    "{} {} in {}",
                    p.method,
                    age(p.admitted_at_ms),
                    p.stage.label()
                ),
                None if self.untracked_pending > 0 => "unknown (untracked)".to_string(),
                None => "none".to_string(),
            }
        };
        let last = |record: &Option<CompletionRecord>| match record {
            Some(r) => format!(
                "{} ago ({}, {}ms)",
                age(r.finished_at_ms),
                outcome_label(r.outcome),
                r.duration_ms
            ),
            None => "none yet".to_string(),
        };
        let mut line = format!(
            "pid {} ({}), up {}: admitted {} · completed {} · errored {} · refused {} · abandoned {} · pending {}; oldest pending {}; last tool completion {}; last initialize {}",
            self.pid,
            self.kind,
            age(self.started_at_ms),
            self.admitted,
            self.completed,
            self.errored,
            self.refused,
            self.abandoned,
            self.pending,
            oldest,
            last(&self.last_tool_completion),
            last(&self.last_initialize),
        );
        if let Some(phase) = &self.current_phase {
            line.push_str(&format!(
                "; phase {} {}",
                phase.name,
                format_age(phase.running_ms)
            ));
        }
        if self.orphaned_handlers > 0 {
            let oldest = self.oldest_orphaned_handler.as_ref().map_or_else(
                || "unknown".to_string(),
                |o| format!("{} {} since abandoned", o.method, age(o.orphaned_at_ms)),
            );
            line.push_str(&format!(
                "; orphaned handlers {} (oldest {oldest})",
                self.orphaned_handlers
            ));
        }
        if self.observations.dropped > 0 || self.observations.failed > 0 {
            line.push_str(&format!(
                "; observations dropped {} · failed {}",
                self.observations.dropped, self.observations.failed
            ));
        }
        let snapshot_age = now_ms.saturating_sub(self.snapshot_at_ms);
        if snapshot_age > HEARTBEAT.as_millis() as u64 * 2 {
            line.push_str(&format!("; snapshot {} old", format_age(snapshot_age)));
        }
        line
    }

    /// Age of the oldest pending request at `now_ms`, if one is tracked.
    pub fn oldest_pending_age(&self, now_ms: u64) -> Option<Duration> {
        self.oldest_pending
            .as_ref()
            .map(|p| Duration::from_millis(now_ms.saturating_sub(p.admitted_at_ms)))
    }
}

fn outcome_label(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Completed => "completed",
        Outcome::Errored => "errored",
        Outcome::Abandoned => "abandoned",
    }
}

fn format_age(ms: u64) -> String {
    match ms {
        0..1_000 => format!("{ms}ms"),
        1_000..120_000 => format!("{}s", ms / 1_000),
        120_000..7_200_000 => format!("{}m", ms / 60_000),
        _ => format!("{}h", ms / 3_600_000),
    }
}

/// Milliseconds since the Unix epoch, the clock snapshots are stamped with.
pub fn epoch_ms() -> u64 {
    now_ms()
}

fn snapshot_dir() -> Option<std::path::PathBuf> {
    crate::core::data_dir::lean_ctx_data_dir()
        .ok()
        .map(|dir| dir.join("requests"))
}

fn publish_loop(dir: &std::path::Path) {
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    sweep_stale(dir, now_ms());
    let path = dir.join(format!("{}.json", std::process::id()));
    let mut last_write_ms = 0u64;
    loop {
        // Shutdown withdrew the snapshot; never write it back.
        if FINISHED.load(Ordering::Acquire) {
            return;
        }
        let now = now_ms();
        let heartbeat_due = now.saturating_sub(last_write_ms) >= HEARTBEAT.as_millis() as u64;
        if DIRTY.swap(false, Ordering::AcqRel) || heartbeat_due {
            if let Ok(bytes) = serde_json::to_vec(&snapshot()) {
                let _ = crate::core::atomic_fs::try_atomic_write(&path, &bytes, None);
            }
            // Shutdown may have withdrawn the snapshot while this write was
            // in flight: withdraw it again, after the write.
            if FINISHED.load(Ordering::Acquire) {
                let _ = std::fs::remove_file(&path);
                return;
            }
            last_write_ms = now;
        }
        std::thread::sleep(PUBLISH_INTERVAL);
    }
}

/// Remove snapshots whose publisher stopped long ago (its process is gone:
/// a live publisher rewrites its file every [`HEARTBEAT`]).
fn sweep_stale(dir: &std::path::Path, now: u64) {
    for snapshot in read_dir_snapshots(dir) {
        if now.saturating_sub(snapshot.1.snapshot_at_ms) > STALE_AFTER.as_millis() as u64 * 5 {
            let _ = std::fs::remove_file(&snapshot.0);
        }
    }
}

fn read_dir_snapshots(dir: &std::path::Path) -> Vec<(std::path::PathBuf, RequestLedgerSnapshot)> {
    const MAX_BYTES: u64 = 64 * 1024;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut snapshots: Vec<_> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter(|path| std::fs::metadata(path).is_ok_and(|m| m.len() <= MAX_BYTES))
        .filter_map(|path| {
            let text = std::fs::read_to_string(&path).ok()?;
            let snapshot = serde_json::from_str(&text).ok()?;
            Some((path, snapshot))
        })
        .collect();
    snapshots.sort_by_key(|(_, s): &(_, RequestLedgerSnapshot)| s.pid);
    snapshots
}

/// Snapshots published by serving processes that are still running, by pid.
pub fn published_snapshots() -> Vec<RequestLedgerSnapshot> {
    let Some(dir) = snapshot_dir() else {
        return Vec::new();
    };
    let now = now_ms();
    read_dir_snapshots(&dir)
        .into_iter()
        .map(|(_, snapshot)| snapshot)
        .filter(|s| now.saturating_sub(s.snapshot_at_ms) <= STALE_AFTER.as_millis() as u64)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn orphaned(method: &str) -> usize {
        orphans().values().filter(|o| o.method == method).count()
    }

    /// #2279: a handler whose request stopped waiting is listed as orphaned
    /// until its thread ends; one that ends first is never listed.
    #[test]
    fn handler_left_running_is_orphaned_until_it_ends() {
        let (wait, run) = watch_handler("tools/call:orphan_test_done");
        drop(run);
        drop(wait);
        assert_eq!(orphaned("tools/call:orphan_test_done"), 0);

        let (wait, run) = watch_handler("tools/call:orphan_test_left");
        drop(wait);
        assert_eq!(orphaned("tools/call:orphan_test_left"), 1);
        let snap = snapshot();
        assert!(snap.orphaned_handlers >= 1);
        assert!(snap.oldest_orphaned_handler.is_some());
        let thread = std::thread::spawn(move || drop(run));
        thread.join().unwrap();
        assert_eq!(orphaned("tools/call:orphan_test_left"), 0);
    }

    /// The snapshot written by an older build has no orphan fields.
    #[test]
    fn snapshot_without_orphan_fields_still_parses() {
        let mut value = serde_json::to_value(snapshot()).unwrap();
        let object = value.as_object_mut().unwrap();
        object.remove("orphaned_handlers");
        object.remove("oldest_orphaned_handler");
        let parsed: RequestLedgerSnapshot = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.orphaned_handlers, 0);
        assert!(parsed.oldest_orphaned_handler.is_none());
    }

    fn counts() -> (u64, u64, u64, u64) {
        (
            ADMITTED.load(Ordering::Relaxed),
            COMPLETED.load(Ordering::Relaxed),
            ERRORED.load(Ordering::Relaxed),
            ABANDONED.load(Ordering::Relaxed),
        )
    }

    /// Acceptance of #2197: completion, error and disconnect each update
    /// their own counter exactly once, the oldest pending request shows its
    /// method and stage, and the last tool completion is kept apart from the
    /// last initialize.
    #[test]
    fn each_request_path_counts_its_outcome_exactly_once() {
        if crate::test_env::run_in_own_process(
            "core::request_ledger::tests::each_request_path_counts_its_outcome_exactly_once",
            &[],
        ) {
            return;
        }
        let init = begin("initialize");
        init.finish(Outcome::Completed);

        let stuck = begin("tools/call:ctx_read");
        stuck.stage(Stage::Handler);
        std::thread::sleep(Duration::from_millis(5));
        let completed = begin("tools/call:ctx_search");
        completed.stage(Stage::Handler);
        completed.stage(Stage::Finalizing);
        completed.finish(Outcome::Completed);
        begin("tools/call:ctx_shell").finish(Outcome::Errored);
        // A cancelled request future drops its guard without finishing.
        drop(begin("tools/call:ctx_tree"));
        refused();

        assert_eq!(counts(), (5, 2, 1, 1));
        let snap = snapshot();
        assert_eq!(snap.pending, 1);
        assert_eq!(snap.refused, 1);
        assert_eq!(snap.untracked_pending, 0);
        let oldest = snap.oldest_pending.clone().expect("pending tracked");
        assert_eq!(
            (oldest.method.as_str(), oldest.stage),
            ("tools/call:ctx_read", Stage::Handler)
        );
        let tool = snap.last_tool_completion.clone().expect("tool completion");
        // The abandoned call is the most recent tools/call outcome.
        assert_eq!(tool.method, "tools/call:ctx_tree");
        assert_eq!(tool.outcome, Outcome::Abandoned);
        assert_eq!(
            snap.last_initialize.as_ref().map(|r| r.outcome),
            Some(Outcome::Completed)
        );

        let now = oldest.admitted_at_ms + 74_000;
        let line = snap.clone().render(now);
        assert!(
            line.contains("oldest pending tools/call:ctx_read 74s in handler"),
            "{line}"
        );
        assert!(
            line.contains(
                "admitted 5 · completed 2 · errored 1 · refused 1 · abandoned 1 · pending 1"
            ),
            "{line}"
        );
        assert_eq!(
            snap.with_ages(now).oldest_pending.and_then(|p| p.age_ms),
            Some(74_000)
        );

        stuck.finish(Outcome::Completed);
        assert_eq!(counts(), (5, 3, 1, 1));
        assert_eq!(snapshot().pending, 0);
    }

    /// A stopped server withdraws its snapshot and the publisher never
    /// writes it back, so `lean-ctx doctor` does not list it (#2197).
    #[test]
    fn finish_serving_withdraws_the_published_snapshot() {
        let data = tempfile::tempdir().expect("tempdir");
        let data_dir = data.path().to_str().expect("utf-8 temp path");
        if crate::test_env::run_in_own_process(
            "core::request_ledger::tests::finish_serving_withdraws_the_published_snapshot",
            &[("LEAN_CTX_DATA_DIR", data_dir)],
        ) {
            return;
        }
        let path = snapshot_dir()
            .expect("data dir")
            .join(format!("{}.json", std::process::id()));
        start_serving("test");
        let deadline = std::time::Instant::now() + PUBLISH_INTERVAL * 3;
        while !path.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(path.exists(), "snapshot published at {}", path.display());

        finish_serving(Duration::from_secs(5));
        assert!(!path.exists(), "snapshot withdrawn");
        refused();
        std::thread::sleep(PUBLISH_INTERVAL * 2);
        assert!(!path.exists(), "publisher wrote the snapshot back");
    }

    #[test]
    fn method_names_are_bounded_printable_identifiers() {
        let long = format!("tools/call:{}\n{}", "x".repeat(200), "secret path");
        let kept = sanitize_method(&long);
        assert!(kept.len() <= MAX_METHOD_BYTES);
        assert!(kept.chars().all(|c| c.is_ascii_graphic()));
    }
}
