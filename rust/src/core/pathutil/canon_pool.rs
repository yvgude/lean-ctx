// SPDX-License-Identifier: Apache-2.0
//! Bounded, reused worker pool for [`super::canonicalize_bounded_with`] (#2333).
//!
//! Before, every bounded canonicalize spawned a fresh OS thread; parallel
//! indexing/globbing then meant one thread per path (EAGAIN under
//! `RLIMIT_NPROC`) plus abandoned threads whenever the timeout fired.
//!
//! Dispatch, in order:
//! 1. an idle worker exists, or the workers made progress within
//!    `STALL_AFTER` → enqueue on the bounded queue (a burst of fast lookups is
//!    absorbed by the fixed workers instead of spawning);
//! 2. every worker busy and none made progress for `STALL_AFTER` (possibly
//!    hung on a dead mount) → one-off overflow thread,
//!    capped by a global in-flight limit, so healthy paths are not starved
//!    behind hung workers (the pre-#2333 behaviour, but bounded);
//! 3. overflow cap reached → enqueue anyway (waits behind busy workers until
//!    the caller's timeout);
//! 4. queue full too → [`Outcome::Saturated`] immediately.
//!
//! Thread count is therefore bounded by `workers + overflow_cap`, the caller
//! never blocks longer than its timeout, and a spawn failure only shrinks
//! capacity (it never panics). Jobs whose caller already timed out are skipped
//! by the worker instead of being resolved for nobody.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

const MIN_WORKERS: usize = 2;
const MAX_WORKERS: usize = 8;
const QUEUE_CAPACITY: usize = 64;
const OVERFLOW_CAP: usize = 32;
/// Workers that neither claimed nor finished a job for this long count as
/// stalled; only then may a call bypass them with an overflow thread.
const STALL_AFTER: Duration = Duration::from_millis(25);

pub(super) enum Outcome {
    Done(PathBuf),
    TimedOut,
    Saturated,
}

struct Job {
    path: PathBuf,
    resolve: fn(&Path) -> PathBuf,
    deadline: Instant,
    reply: SyncSender<PathBuf>,
}

pub(super) struct CanonPool {
    queue: SyncSender<Job>,
    idle: Arc<AtomicUsize>,
    /// Pool start; `progress_ms` counts from here.
    epoch: Instant,
    /// Milliseconds since `epoch` of the last job a worker claimed or
    /// finished.
    progress_ms: Arc<AtomicU64>,
    overflow_in_flight: Arc<AtomicUsize>,
    overflow_cap: usize,
    spawned: Arc<AtomicUsize>,
}

pub(super) fn global() -> &'static CanonPool {
    static POOL: OnceLock<CanonPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let workers = std::thread::available_parallelism()
            .map_or(MIN_WORKERS, std::num::NonZeroUsize::get)
            .clamp(MIN_WORKERS, MAX_WORKERS);
        CanonPool::new(workers, QUEUE_CAPACITY, OVERFLOW_CAP)
    })
}

/// Decrements the overflow in-flight counter when an overflow thread ends,
/// including by unwinding.
struct InFlightGuard(Arc<AtomicUsize>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl CanonPool {
    pub(super) fn new(workers: usize, queue_capacity: usize, overflow_cap: usize) -> Self {
        let (queue, rx) = mpsc::sync_channel::<Job>(queue_capacity);
        let rx = Arc::new(Mutex::new(rx));
        let idle = Arc::new(AtomicUsize::new(0));
        let epoch = Instant::now();
        let progress_ms = Arc::new(AtomicU64::new(0));
        let spawned = Arc::new(AtomicUsize::new(0));
        for _ in 0..workers {
            let rx = Arc::clone(&rx);
            let idle_w = Arc::clone(&idle);
            let progress_w = Arc::clone(&progress_ms);
            // Count the worker idle before it exists so a dispatch racing
            // its start still enqueues; undone if the spawn fails.
            idle.fetch_add(1, Ordering::AcqRel);
            let spawn = std::thread::Builder::new()
                .name("canonicalize-bounded".into())
                .spawn(move || worker_loop(&rx, &idle_w, &progress_w, epoch));
            match spawn {
                Ok(_) => {
                    spawned.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => {
                    idle.fetch_sub(1, Ordering::AcqRel);
                    tracing::debug!("canonicalize pool: worker spawn failed: {e}");
                }
            }
        }
        Self {
            queue,
            idle,
            epoch,
            progress_ms,
            overflow_in_flight: Arc::new(AtomicUsize::new(0)),
            overflow_cap,
            spawned,
        }
    }

    /// Total OS threads this pool has ever spawned (workers + overflow).
    pub(super) fn threads_spawned(&self) -> usize {
        self.spawned.load(Ordering::Relaxed)
    }

    pub(super) fn run(
        &self,
        path: &Path,
        timeout: Duration,
        resolve: fn(&Path) -> PathBuf,
    ) -> Outcome {
        let deadline = Instant::now() + timeout;
        let (reply, rx) = mpsc::sync_channel(1);
        let mut job = Job {
            path: path.to_path_buf(),
            resolve,
            deadline,
            reply,
        };

        if self.idle.load(Ordering::Acquire) > 0 || !self.stalled() {
            match self.queue.try_send(job) {
                Ok(()) => return wait(&rx, deadline),
                Err(TrySendError::Full(j) | TrySendError::Disconnected(j)) => job = j,
            }
        }

        job = match self.spawn_overflow(job) {
            Ok(()) => return wait(&rx, deadline),
            Err(j) => j,
        };

        match self.queue.try_send(job) {
            Ok(()) => wait(&rx, deadline),
            Err(_) => Outcome::Saturated,
        }
    }

    /// No worker claimed or finished a job within `STALL_AFTER`.
    fn stalled(&self) -> bool {
        let last = Duration::from_millis(self.progress_ms.load(Ordering::Acquire));
        self.epoch.elapsed().saturating_sub(last) >= STALL_AFTER
    }

    /// One-off thread for when every worker is busy, bounded by
    /// `overflow_cap`. Hands the job back when the cap is reached or the
    /// spawn fails.
    fn spawn_overflow(&self, job: Job) -> Result<(), Job> {
        let prev = self.overflow_in_flight.fetch_add(1, Ordering::AcqRel);
        if prev >= self.overflow_cap {
            self.overflow_in_flight.fetch_sub(1, Ordering::AcqRel);
            return Err(job);
        }
        // The job travels through a slot so a failed spawn can return it:
        // `Builder::spawn` consumes the closure even on error.
        let slot = Arc::new(Mutex::new(Some(job)));
        let slot_t = Arc::clone(&slot);
        let counter = Arc::clone(&self.overflow_in_flight);
        let spawn = std::thread::Builder::new()
            .name("canonicalize-bounded-overflow".into())
            .spawn(move || {
                let _guard = InFlightGuard(counter);
                let job = slot_t.lock().unwrap_or_else(PoisonError::into_inner).take();
                if let Some(job) = job {
                    execute(job);
                }
            });
        match spawn {
            Ok(_) => {
                self.spawned.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(e) => {
                self.overflow_in_flight.fetch_sub(1, Ordering::AcqRel);
                tracing::debug!("canonicalize pool: overflow spawn failed: {e}");
                let job = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
                job.map_or(Ok(()), Err)
            }
        }
    }
}

fn wait(rx: &Receiver<PathBuf>, deadline: Instant) -> Outcome {
    let remaining = deadline.saturating_duration_since(Instant::now());
    rx.recv_timeout(remaining)
        .map_or(Outcome::TimedOut, Outcome::Done)
}

fn execute(job: Job) {
    // The caller already gave up: don't touch the filesystem for nobody.
    if Instant::now() >= job.deadline {
        return;
    }
    let resolve = job.resolve;
    let path = job.path;
    if let Ok(resolved) = catch_unwind(AssertUnwindSafe(|| resolve(&path))) {
        let _ = job.reply.try_send(resolved);
    }
}

fn worker_loop(
    rx: &Mutex<Receiver<Job>>,
    idle: &AtomicUsize,
    progress_ms: &AtomicU64,
    epoch: Instant,
) {
    let mark = || {
        let ms = u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
        progress_ms.fetch_max(ms, Ordering::AcqRel);
    };
    loop {
        let next = rx.lock().unwrap_or_else(PoisonError::into_inner).recv();
        let Ok(job) = next else {
            idle.fetch_sub(1, Ordering::AcqRel);
            return;
        };
        mark();
        idle.fetch_sub(1, Ordering::AcqRel);
        execute(job);
        mark();
        idle.fetch_add(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::{CanonPool, Job, Outcome};
    use crate::core::pathutil::canonicalize_bounded_in;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::time::Instant;

    fn pool_fast_resolve(p: &Path) -> PathBuf {
        p.join("fast")
    }

    fn pool_slow_resolve(p: &Path) -> PathBuf {
        std::thread::sleep(std::time::Duration::from_millis(400));
        p.join("slow")
    }

    #[test]
    fn canonicalize_pool_reuses_workers_across_many_calls() {
        let pool = CanonPool::new(2, 8, 4);
        let base = Path::new("/lean-ctx-2333/reuse");
        for _ in 0..200 {
            let got = canonicalize_bounded_in(&pool, base, 2_000, pool_fast_resolve);
            assert_eq!(got, base.join("fast"));
        }
        // Sequential calls never need more than the fixed workers: before
        // #2333 this loop spawned 200 OS threads.
        assert_eq!(pool.threads_spawned(), 2);

        let pool = std::sync::Arc::new(pool);
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let pool = std::sync::Arc::clone(&pool);
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        let got = canonicalize_bounded_in(&pool, base, 2_000, pool_fast_resolve);
                        assert_eq!(got, base.join("fast"));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        // A burst of 400 fast parallel calls is absorbed by the fixed workers
        // because they keep making progress; overflow threads are for workers that
        // stop draining, not for ordinary contention.
        assert!(
            pool.threads_spawned() <= 2 + 4,
            "{}",
            pool.threads_spawned()
        );
    }

    fn pool_thread_name(p: &Path) -> PathBuf {
        p.join(std::thread::current().name().unwrap_or("unnamed"))
    }

    #[test]
    fn a_source_scan_resolves_on_its_own_thread_and_others_use_the_pool() {
        let pool = CanonPool::new(1, 4, 1);
        let base = Path::new("/lean-ctx-scan");
        let pooled = canonicalize_bounded_in(&pool, base, 2_000, pool_thread_name);
        assert_eq!(pooled, base.join("canonicalize-bounded"));
        let caller = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_owned();
        let scope = lean_ctx_fs::scan_memo::enter();
        let direct = canonicalize_bounded_in(&pool, base, 2_000, pool_thread_name);
        assert_eq!(direct, base.join(&caller));
        drop(scope);
        let after = canonicalize_bounded_in(&pool, base, 2_000, pool_thread_name);
        assert_eq!(after, base.join("canonicalize-bounded"));
    }

    #[test]
    fn canonicalize_pool_timeout_returns_input_path() {
        let pool = CanonPool::new(1, 4, 1);
        let input = Path::new("/lean-ctx-2333/timeout");
        let started = std::time::Instant::now();
        let got = canonicalize_bounded_in(&pool, input, 30, pool_slow_resolve);
        assert_eq!(got, input, "a timed-out resolve must return the input path");
        assert!(started.elapsed() < std::time::Duration::from_millis(390));
    }

    /// Closed until the saturation test opens it: its hung resolves end when the
    /// test says so, not after a time a slow machine can overrun.
    static HANG_OPEN: (std::sync::Mutex<bool>, std::sync::Condvar) =
        (std::sync::Mutex::new(false), std::sync::Condvar::new());

    fn pool_hung_resolve(p: &Path) -> PathBuf {
        let mut open = HANG_OPEN.0.lock().unwrap();
        while !*open {
            open = HANG_OPEN.1.wait(open).unwrap();
        }
        p.join("hung")
    }

    #[test]
    fn canonicalize_pool_saturation_fails_fast_and_recovers() {
        let pool = CanonPool::new(1, 1, 1);
        let p = Path::new("/lean-ctx-2333/saturate");
        // Long enough for a loaded machine to start the job before its deadline.
        let t = std::time::Duration::from_secs(1);

        // 1: idle worker takes it and hangs.
        assert!(matches!(
            pool.run(p, t, pool_hung_resolve),
            Outcome::TimedOut
        ));
        // 2: worker busy and stalled -> bounded overflow thread, also hangs.
        assert!(matches!(
            pool.run(p, t, pool_hung_resolve),
            Outcome::TimedOut
        ));
        // 3: overflow cap reached -> queued behind the hung worker.
        assert!(matches!(
            pool.run(p, t, pool_hung_resolve),
            Outcome::TimedOut
        ));
        // 4: overflow cap reached and queue full -> immediate fallback, no new thread, no wait.
        let long = std::time::Duration::from_secs(30);
        let started = std::time::Instant::now();
        assert!(matches!(
            pool.run(p, long, pool_hung_resolve),
            Outcome::Saturated
        ));
        assert!(started.elapsed() < long);
        assert_eq!(pool.threads_spawned(), 2);

        // The public wrapper maps saturation to the timeout semantics.
        assert_eq!(
            canonicalize_bounded_in(&pool, p, 50, pool_hung_resolve),
            p,
            "saturation must return the input path like a timeout"
        );

        // Once the hung work finishes the worker serves again (the stale queued
        // job is skipped, not resolved for nobody) without new threads.
        *HANG_OPEN.0.lock().unwrap() = true;
        HANG_OPEN.1.notify_all();
        // The worker counts as idle before it takes the stale job, so an idle
        // worker alone does not mean the queue has room: `send` waits for that.
        let (reply, served) = mpsc::sync_channel(1);
        let next = Job {
            path: p.to_path_buf(),
            resolve: pool_fast_resolve,
            deadline: Instant::now() + long,
            reply,
        };
        assert!(pool.queue.send(next).is_ok());
        assert_eq!(served.recv_timeout(long).unwrap(), p.join("fast"));
        let served_at = Instant::now();
        while pool.idle.load(Ordering::Acquire) == 0 && served_at.elapsed() < long {
            std::thread::yield_now();
        }
        let got = pool.run(p, long, pool_fast_resolve);
        assert!(matches!(got, Outcome::Done(ref r) if *r == p.join("fast")));
        assert_eq!(pool.threads_spawned(), 2);
    }
}
