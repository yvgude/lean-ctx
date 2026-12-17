// SPDX-License-Identifier: Apache-2.0
//! Per-process throttles for the registry writes that every tool call and
//! most `ctx_agent` actions would otherwise make, kept beside `registry.rs`.
//!
//! Ten or more agents on one machine share one `registry.json` under one
//! file lock. A heartbeat per tool call per agent, each a full
//! read-modify-write of the file, serialized all of them on that lock. The
//! heartbeat of an agent is now persisted at most once per coalescing window
//! (at most 15 s, and at most an eighth of the worker lease, so the lease is
//! renewed long before it runs out), and the stale-presence sweep runs at
//! most once per [`CLEANUP_INTERVAL`] per registry.

use super::{AgentRegistry, active_worker_lease_seconds, agents_dir, mutate_persistent};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Upper bound of the heartbeat coalescing window.
const MAX_HEARTBEAT_COALESCE_SECS: i64 = 15;
/// How often `ctx_agent` actions sweep stale presences, per registry.
pub(crate) const CLEANUP_INTERVAL: Duration = Duration::from_secs(30);

/// Seconds within which a repeated heartbeat changes nothing: an eighth of
/// the worker lease, at most 15 s (0 below an 8 s lease: no coalescing).
pub(crate) fn heartbeat_coalesce_secs() -> i64 {
    (active_worker_lease_seconds() / 8).clamp(0, MAX_HEARTBEAT_COALESCE_SECS)
}

fn heartbeat_coalesce() -> Duration {
    Duration::from_secs(u64::try_from(heartbeat_coalesce_secs()).unwrap_or(0))
}

/// When this process last persisted a heartbeat, by registry directory and
/// agent id. Held only to look up, prune and insert; no I/O, no other lock.
static HEARTBEATS: LazyLock<Mutex<HashMap<(PathBuf, String), Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// When this process last swept stale presences, by registry directory.
/// Held only to look up and insert; no I/O, no other lock.
static CLEANED: LazyLock<Mutex<HashMap<PathBuf, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The heartbeats of one tool call that are due, claimed for this process so
/// concurrent calls of the same session do not persist them again.
#[derive(Debug)]
pub struct DueHeartbeat {
    dir: PathBuf,
    presence: Option<String>,
    worker: Option<String>,
}

/// What [`DueHeartbeat::persist`] did; `None` for a part that was not due.
#[derive(Debug, Default)]
pub struct HeartbeatOutcome {
    /// The transport presence heartbeat ([`AgentRegistry::heartbeat_persistent`]).
    pub presence: Option<Result<(), String>>,
    /// The worker lease renewal ([`AgentRegistry::renew_worker_persistent`]);
    /// `Ok(true)` when an expired lease was revived.
    pub worker: Option<Result<bool, String>>,
}

impl AgentRegistry {
    /// The heartbeats a tool call should persist for the transport presence
    /// `presence` and the registered worker `worker`, claimed for this
    /// process; `None` when both were persisted within the coalescing
    /// window. Call [`DueHeartbeat::persist`] off the async runtime.
    pub fn due_tool_call_heartbeat(
        presence: Option<&str>,
        worker: Option<&str>,
    ) -> Option<DueHeartbeat> {
        let worker = worker.filter(|worker| presence != Some(*worker));
        if presence.is_none() && worker.is_none() {
            return None;
        }
        let dir = agents_dir().ok()?;
        let window = heartbeat_coalesce();
        let now = Instant::now();
        let mut seen = HEARTBEATS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        seen.retain(|_, at| now.duration_since(*at) < window);
        let mut claim = |agent: Option<&str>| {
            let agent = agent?;
            let key = (dir.clone(), agent.to_string());
            if seen.contains_key(&key) {
                return None;
            }
            seen.insert(key, now);
            Some(agent.to_string())
        };
        let presence = claim(presence);
        let worker = claim(worker);
        drop(seen);
        (presence.is_some() || worker.is_some()).then_some(DueHeartbeat {
            dir,
            presence,
            worker,
        })
    }

    /// [`Self::cleanup_stale`] at most once per [`CLEANUP_INTERVAL`] per
    /// registry and process; the first call of a process always sweeps.
    /// `true` when it swept. The background reaper sweeps regardless.
    pub fn cleanup_stale_throttled(&mut self, max_age_hours: u64) -> bool {
        let Ok(dir) = agents_dir() else {
            self.cleanup_stale(max_age_hours);
            return true;
        };
        let now = Instant::now();
        {
            let mut cleaned = CLEANED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cleaned
                .get(&dir)
                .is_some_and(|at| now.duration_since(*at) < CLEANUP_INTERVAL)
            {
                return false;
            }
            cleaned.insert(dir, now);
        }
        self.cleanup_stale(max_age_hours);
        true
    }
}

impl DueHeartbeat {
    /// The transport presence this heartbeat refreshes, when due.
    pub fn presence(&self) -> Option<&str> {
        self.presence.as_deref()
    }

    /// The registered worker whose lease this heartbeat renews, when due.
    pub fn worker(&self) -> Option<&str> {
        self.worker.as_deref()
    }

    /// Persist the due heartbeats in one registry write (blocking: it takes
    /// the registry file lock). A part that failed is released, so the next
    /// tool call tries it again.
    pub fn persist(self) -> HeartbeatOutcome {
        let presence = self.presence.as_deref();
        let worker = self.worker.as_deref();
        let outcome = match mutate_persistent(|registry| HeartbeatOutcome {
            presence: presence.map(|agent| registry.update_transport_heartbeat(agent)),
            worker: worker.map(|agent| registry.renew_worker(agent)),
        }) {
            Ok(outcome) => outcome,
            Err(error) => HeartbeatOutcome {
                presence: presence.map(|_| Err(error.clone())),
                worker: worker.map(|_| Err(error)),
            },
        };
        let failed = [
            presence.filter(|_| matches!(outcome.presence, Some(Err(_)))),
            worker.filter(|_| matches!(outcome.worker, Some(Err(_)))),
        ];
        if failed.iter().any(Option::is_some) {
            let mut seen = HEARTBEATS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for agent in failed.into_iter().flatten() {
                seen.remove(&(self.dir.clone(), agent.to_string()));
            }
        }
        outcome
    }
}
