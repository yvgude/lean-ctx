use super::AgentRegistry;
use crate::ipc::process::ProcessIdentity;
use std::collections::HashMap;
use std::path::PathBuf;

/// Compatibility store for process identities.
///
/// Older MCP processes deserialize and re-serialize `registry.json` with an
/// older `AgentEntry` schema. Serde then drops fields they do not know about.
/// Keeping the PID-reuse proof in its own file makes a rolling upgrade safe:
/// an old process can still update its legacy registry record without erasing
/// the immutable identity captured by a new binary.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ProcessIdentityIndex {
    #[serde(default)]
    identities: HashMap<String, ProcessIdentity>,
}

impl ProcessIdentityIndex {
    pub fn load() -> Self {
        let Ok(path) = identity_index_path() else {
            return Self::default();
        };
        std::fs::read_to_string(path)
            .ok()
            .and_then(|content| serde_json::from_str(&content).ok())
            .unwrap_or_default()
    }

    pub fn get(&self, agent_id: &str) -> Option<&ProcessIdentity> {
        self.identities.get(agent_id)
    }

    pub(crate) fn insert(&mut self, agent_id: &str, identity: &ProcessIdentity) -> bool {
        self.identities
            .insert(agent_id.to_string(), identity.clone())
            .as_ref()
            != Some(identity)
    }

    pub(crate) fn retain_agents(&mut self, agents: &AgentRegistry) -> bool {
        let before = self.identities.len();
        self.identities.retain(|agent_id, _| {
            agents
                .agents
                .iter()
                .any(|agent| agent.agent_id == *agent_id)
        });
        self.identities.len() != before
    }

    pub(crate) fn save(&self) -> Result<(), String> {
        let path = identity_index_path()?;
        let json = serde_json::to_string_pretty(self).map_err(|error| error.to_string())?;
        crate::config_io::write_atomic(&path, &json)
            .map_err(|error| format!("persist process identity index {}: {error}", path.display()))
    }
}

pub(super) fn agents_dir() -> Result<PathBuf, String> {
    let dir = crate::core::data_dir::lean_ctx_data_dir()?;
    Ok(dir.join("agents"))
}

fn identity_index_path() -> Result<PathBuf, String> {
    Ok(agents_dir()?.join("process-identities.json"))
}

/// Create the agent-registry directory, naming the path and the operation on
/// failure (#1619). A bare `File exists (os error 17)` or `Operation not
/// permitted` tells a user nothing they can act on; sandboxes and filesystem
/// policies deny exactly one path, and that path is the whole diagnosis.
pub(super) fn create_agents_dir(dir: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("create agent registry directory {}: {error}", dir.display()))
}

pub(super) fn mutate_persistent<T>(
    mutate: impl FnOnce(&mut AgentRegistry) -> T,
) -> Result<T, String> {
    let dir = agents_dir()?;
    create_agents_dir(&dir)?;
    let _lock = FileLock::acquire(&dir.join("registry.lock"))?;
    let path = dir.join("registry.json");
    let mut registry = load_registry_file(&path)?.unwrap_or_default();
    let snapshot = Snapshot::of(&registry)?;
    let result = mutate(&mut registry);
    snapshot.save_if_changed(&path, &mut registry)?;
    Ok(result)
}

/// The registry as loaded under the lock, to tell a mutation that changed
/// nothing from one that must be written. Many agents on one machine call
/// `read` and send heartbeats far more often than anything changes; each
/// rewrite of the whole file holds the lock every other agent waits for.
pub(super) struct Snapshot {
    json: String,
    updated_at: lean_ctx_time::UtcDateTime,
}

impl Snapshot {
    pub(super) fn of(registry: &AgentRegistry) -> Result<Self, String> {
        Ok(Self {
            json: serde_json::to_string_pretty(registry).map_err(|error| error.to_string())?,
            updated_at: registry.updated_at,
        })
    }

    /// Write `registry` unless it equals the snapshot apart from its
    /// `updated_at` stamp, which every mutation bumps. An unchanged registry
    /// keeps the loaded stamp, so the caller sees what is on disk. `true`
    /// when it was written.
    pub(super) fn save_if_changed(
        &self,
        path: &std::path::Path,
        registry: &mut AgentRegistry,
    ) -> Result<bool, String> {
        let mutated_at = registry.updated_at;
        registry.updated_at = self.updated_at;
        let json = serde_json::to_string_pretty(registry).map_err(|error| error.to_string())?;
        if json == self.json {
            return Ok(false);
        }
        registry.updated_at = mutated_at;
        save_registry_file(path, registry)?;
        Ok(true)
    }
}

/// A missing registry is the normal first-run case. A malformed registry is a
/// data-integrity failure, not an empty bus: callers that mutate must fail
/// closed instead of overwriting messages and presence with a blank snapshot.
pub(super) fn load_registry_file(path: &std::path::Path) -> Result<Option<AgentRegistry>, String> {
    match std::fs::read_to_string(path) {
        Ok(content) => serde_json::from_str(&content)
            .map(Some)
            .map_err(|error| format!("agent registry is corrupt at {}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("read agent registry {}: {error}", path.display())),
    }
}

pub(super) fn save_registry_file(
    path: &std::path::Path,
    registry: &AgentRegistry,
) -> Result<(), String> {
    let json = serde_json::to_string_pretty(registry).map_err(|error| error.to_string())?;
    crate::config_io::write_atomic(path, &json)
        .map_err(|error| format!("persist agent registry {}: {error}", path.display()))
}

pub(super) fn generate_short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

pub struct FileLock {
    // Unlocked explicitly when dropped, before `_turn` (fields drop in
    // order): the next thread of this process in line only starts once the
    // file lock is free.
    _file: crate::core::file_lock::FlockGuard,
    _turn: crate::core::file_lock::Turn,
}

/// How long [`FileLock::acquire`] waits without progress. Threads of this
/// process queue for a [`crate::core::file_lock::Turn`] first, and that wait
/// restarts at every handover, so a moving queue never times out; the file
/// lock itself is then polled (25 ms steps) for at most this long, which
/// bounds other processes. Before (GitLab #1295) a waiter behind writers that
/// took it back to back could pass the former 750 ms and fail its tool call.
/// A dead holder's lock is released by the OS, so waiting longer never makes
/// a stale lock permanent; it only lets a contended call through.
pub const ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

impl FileLock {
    pub fn acquire(path: &std::path::Path) -> Result<Self, String> {
        Self::acquire_with_timeout(path, ACQUIRE_TIMEOUT)
    }

    // pub only for lean-ctx-engine-ext; not public API
    #[doc(hidden)]
    pub fn acquire_with_timeout(
        path: &std::path::Path,
        timeout: std::time::Duration,
    ) -> Result<Self, String> {
        use fs2::FileExt;

        const RETRY: std::time::Duration = std::time::Duration::from_millis(25);

        // Threads of this process queue in arrival order and wait only as
        // long as the queue stands still; other processes are bounded by
        // the polled file lock below.
        let turn = crate::core::file_lock::take_turn(path, timeout).ok_or_else(|| {
            format!(
                "lock {} timed out after {}ms",
                path.display(),
                timeout.as_millis()
            )
        })?;
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .mode(0o600);
        }
        let file = options
            .open(path)
            .map_err(|error| format!("lock {}: {error}", path.display()))?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => {
                    return Ok(Self {
                        _file: crate::core::file_lock::FlockGuard::from_locked(file),
                        _turn: turn,
                    });
                }
                Err(error)
                    if crate::core::file_lock::is_contended(&error)
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(RETRY);
                }
                Err(error) if crate::core::file_lock::is_contended(&error) => {
                    return Err(format!(
                        "lock {} timed out after {}ms",
                        path.display(),
                        timeout.as_millis()
                    ));
                }
                Err(error) => return Err(format!("lock {}: {error}", path.display())),
            }
        }
    }
}

#[cfg(test)]
mod lock_tests {
    use super::{ACQUIRE_TIMEOUT, FileLock};
    use std::time::{Duration, Instant};

    /// Holds the lock at `path` for `hold`, signalling once it holds it.
    fn hold_for(path: &std::path::Path, hold: Duration) -> std::thread::JoinHandle<()> {
        let path = path.to_path_buf();
        let (held, wait) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _lock = FileLock::acquire_with_timeout(&path, Duration::from_secs(1)).unwrap();
            held.send(()).unwrap();
            std::thread::sleep(hold);
        });
        wait.recv().unwrap();
        holder
    }

    /// A waiter behind two seconds of contention gets the lock (it failed
    /// after 750 ms before, GitLab #1295).
    #[test]
    fn a_waiter_behind_two_seconds_of_contention_gets_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("registry.lock");
        let holder = hold_for(&path, Duration::from_secs(2));
        let started = Instant::now();
        let lock = FileLock::acquire(&path);
        assert!(lock.is_ok(), "{:?}", lock.err());
        assert!(started.elapsed() >= Duration::from_millis(1500));
        holder.join().unwrap();
    }

    /// A waiter behind a holder that keeps the lock past the timeout gets a
    /// clear error naming the lock and the wait.
    #[test]
    fn a_waiter_behind_a_longer_holder_gets_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("registry.lock");
        let holder = hold_for(&path, ACQUIRE_TIMEOUT + Duration::from_secs(1));
        let error = FileLock::acquire(&path).err().expect("timed out");
        assert_eq!(
            error,
            format!(
                "lock {} timed out after {}ms",
                path.display(),
                ACQUIRE_TIMEOUT.as_millis()
            )
        );
        assert_eq!(ACQUIRE_TIMEOUT, Duration::from_secs(5));
        holder.join().unwrap();
    }

    /// Threads that take the lock back to back fail none of their waiters as
    /// long as the lock changes hands within the timeout: the polled file lock
    /// counted every holder ahead of a waiter against its timeout, so the
    /// eighth of eight publishers whose writes took a second each failed after
    /// five seconds (#2214, `knowledge_bridge` on Windows).
    #[test]
    fn a_queue_that_keeps_moving_fails_no_waiter() {
        const THREADS: usize = 8;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bridge.lock");
        let timeout = Duration::from_millis(400);
        let start = std::sync::Arc::new(std::sync::Barrier::new(THREADS));
        let waiters: Vec<_> = (0..THREADS)
            .map(|_| {
                let (path, start) = (path.clone(), std::sync::Arc::clone(&start));
                std::thread::spawn(move || {
                    start.wait();
                    let lock = FileLock::acquire_with_timeout(&path, timeout)?;
                    std::thread::sleep(Duration::from_millis(100));
                    drop(lock);
                    Ok::<(), String>(())
                })
            })
            .collect();
        for waiter in waiters {
            assert_eq!(waiter.join().unwrap(), Ok(()));
        }
    }
}
