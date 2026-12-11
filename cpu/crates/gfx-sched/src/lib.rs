//! `gfx-sched` — the persistent worker pool and frame pacing primitives.
//!
//! Workers are created once in [`Pool::new`] and park on a condition variable
//! between jobs, so a steady-state frame performs no thread creation and no
//! allocation. [`Pool::parallel_for`] publishes a borrowed closure, bumps a
//! generation counter, wakes the pool, and blocks until every worker has
//! finished that generation. Chunks are claimed from an atomic cursor, which
//! makes distribution work-stealing without per-tile locks.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Aggregate counters for a [`Pool`]. `steals` counts claimed chunks, i.e. how
/// many work units the workers actually executed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolStats {
    pub jobs: u64,
    pub steals: u64,
}

/// A type-erased handle to the borrowed closure passed to `parallel_for`.
///
/// The raw pointer is only dereferenced by workers while the calling thread is
/// blocked inside `parallel_for`, so the borrow cannot outlive the closure.
#[derive(Clone, Copy)]
struct Job {
    data: *const (),
    call: unsafe fn(*const (), usize, usize),
}

// SAFETY: the job is only visible to workers between the generation bump and
// the moment `parallel_for` returns; the calling thread keeps the closure
// alive for that whole interval. `F: Sync` is required at the call site.
unsafe impl Send for Job {}
unsafe impl Sync for Job {}

/// Monomorphised trampoline: recover the closure and invoke it.
///
/// # Safety
/// `data` must have been created from a `&F` that is still alive.
unsafe fn invoke<F: Fn(usize, usize)>(data: *const (), start: usize, end: usize) {
    // SAFETY: guaranteed by the `parallel_for` contract (see `Job`).
    let f = unsafe { &*data.cast::<F>() };
    f(start, end);
}

struct Inner {
    generation: u64,
    shutdown: bool,
    len: usize,
    chunk: usize,
    /// Number of workers that have not yet finished the current generation.
    active: usize,
    job: Option<Job>,
    /// First panic raised by a worker, re-raised on the calling thread.
    panic: Option<Box<dyn std::any::Any + Send>>,
}

struct Shared {
    lock: Mutex<Inner>,
    cv: Condvar,
    cursor: AtomicUsize,
    jobs: AtomicU64,
    steals: AtomicU64,
}

impl Shared {
    fn new() -> Self {
        Self {
            lock: Mutex::new(Inner {
                generation: 0,
                shutdown: false,
                len: 0,
                chunk: 1,
                active: 0,
                job: None,
                panic: None,
            }),
            cv: Condvar::new(),
            cursor: AtomicUsize::new(0),
            jobs: AtomicU64::new(0),
            steals: AtomicU64::new(0),
        }
    }
}

/// A fixed set of persistent worker threads.
///
/// The pool never spawns threads after construction. Dropping it shuts the
/// workers down and joins them.
pub struct Pool {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
}

impl Pool {
    /// Create a pool with `threads` workers (at least one). The calling thread
    /// is not counted and does not execute work.
    #[must_use]
    pub fn new(threads: usize) -> Self {
        let threads = threads.max(1);
        let shared = Arc::new(Shared::new());
        let mut workers = Vec::with_capacity(threads);
        for _ in 0..threads {
            let shared = Arc::clone(&shared);
            match thread::Builder::new()
                .name("gfx-worker".into())
                .spawn(move || worker_loop(shared))
            {
                Ok(handle) => workers.push(handle),
                Err(_) => break,
            }
        }
        // Guarantee at least one worker even if the OS refused to spawn; the
        // calling thread would otherwise block forever in `parallel_for`.
        if workers.is_empty() {
            let shared = Arc::clone(&shared);
            if let Ok(handle) = thread::Builder::new()
                .name("gfx-worker".into())
                .spawn(move || worker_loop(shared))
            {
                workers.push(handle);
            }
        }
        Self { shared, workers }
    }

    /// Number of worker threads in this pool.
    #[must_use]
    pub fn threads(&self) -> usize {
        self.workers.len()
    }

    /// Run `f(start, end)` over `0..len` in `chunk`-sized batches.
    ///
    /// Blocks until every chunk has been processed, so the borrowed closure is
    /// safe to capture stack data. A `chunk` of zero is treated as one.
    ///
    /// # Panics
    /// Re-raises the first panic raised by a worker, after all workers have
    /// stopped for this generation.
    pub fn parallel_for<F>(&self, len: usize, chunk: usize, f: F)
    where
        F: Fn(usize, usize) + Sync,
    {
        if len == 0 || self.workers.is_empty() {
            return;
        }
        let chunk = chunk.max(1);

        let mut inner = lock(&self.shared);
        if inner.shutdown {
            return;
        }
        inner.len = len;
        inner.chunk = chunk;
        inner.active = self.workers.len();
        inner.job = Some(Job {
            data: (&f as *const F).cast::<()>(),
            call: invoke::<F>,
        });
        inner.generation = inner.generation.wrapping_add(1);
        self.shared.cursor.store(0, Ordering::SeqCst);
        self.shared.jobs.fetch_add(1, Ordering::Relaxed);
        self.shared.cv.notify_all();

        while inner.active != 0 {
            inner = wait(&self.shared, inner);
        }
        inner.job = None;
        let panic = inner.panic.take();
        drop(inner);

        if let Some(payload) = panic {
            std::panic::resume_unwind(payload);
        }
    }

    /// Stop and join every worker. Idempotent.
    pub fn shutdown(&mut self) {
        if self.workers.is_empty() {
            return;
        }
        {
            let mut inner = lock(&self.shared);
            inner.shutdown = true;
            inner.job = None;
            self.shared.cv.notify_all();
        }
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }

    /// Snapshot of the pool counters.
    #[must_use]
    pub fn stats(&self) -> PoolStats {
        PoolStats {
            jobs: self.shared.jobs.load(Ordering::Relaxed),
            steals: self.shared.steals.load(Ordering::Relaxed),
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn lock(shared: &Shared) -> std::sync::MutexGuard<'_, Inner> {
    // A poisoned mutex means a worker panicked while holding it; the pool is
    // unusable at that point, so recover the guard rather than double-panic.
    shared
        .lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn wait<'a>(
    shared: &'a Shared,
    guard: std::sync::MutexGuard<'a, Inner>,
) -> std::sync::MutexGuard<'a, Inner> {
    shared
        .cv
        .wait(guard)
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn worker_loop(shared: Arc<Shared>) {
    let mut seen = 0u64;
    loop {
        let (job, len, chunk) = {
            let mut inner = lock(&shared);
            while inner.generation == seen && !inner.shutdown {
                inner = wait(&shared, inner);
            }
            if inner.shutdown {
                return;
            }
            seen = inner.generation;
            (inner.job, inner.len, inner.chunk)
        };

        if let Some(job) = job {
            loop {
                let start = shared.cursor.fetch_add(chunk, Ordering::SeqCst);
                if start >= len {
                    break;
                }
                let end = (start + chunk).min(len);
                shared.steals.fetch_add(1, Ordering::Relaxed);
                let result = catch_unwind(AssertUnwindSafe(|| {
                    // SAFETY: the closure outlives the job (see `Job`).
                    unsafe { (job.call)(job.data, start, end) };
                }));
                if let Err(payload) = result {
                    let mut inner = lock(&shared);
                    if inner.panic.is_none() {
                        inner.panic = Some(payload);
                    }
                    drop(inner);
                    break;
                }
            }
        }

        let mut inner = lock(&shared);
        inner.active = inner.active.saturating_sub(1);
        if inner.active == 0 {
            shared.cv.notify_all();
        }
    }
}

/// Vsync-style frame pacing clock.
///
/// `wait` sleeps until the next deadline; `tick` reports the wall time since
/// the previous tick.
pub struct FrameClock {
    interval: Duration,
    interval_ms: f32,
    next: Instant,
    last: Instant,
}

impl FrameClock {
    /// Create a clock targeting `hz` frames per second.
    #[must_use]
    pub fn new(hz: f32) -> Self {
        let hz = if hz.is_finite() && hz > 0.0 { hz } else { 60.0 };
        let interval_ms = 1000.0 / hz;
        let interval = Duration::from_secs_f32(interval_ms / 1000.0);
        let now = Instant::now();
        Self {
            interval,
            interval_ms,
            next: now + interval,
            last: now,
        }
    }

    /// Target interval in milliseconds.
    #[must_use]
    pub fn interval_ms(&self) -> f32 {
        self.interval_ms
    }

    /// Sleep until the next deadline. If the deadline has already passed, the
    /// clock re-anchors instead of trying to catch up a backlog.
    pub fn wait(&mut self) {
        let now = Instant::now();
        if self.next > now {
            thread::sleep(self.next - now);
        }
        self.next += self.interval;
        let now = Instant::now();
        if self.next < now {
            self.next = now + self.interval;
        }
    }

    /// Milliseconds elapsed since the previous `tick`.
    pub fn tick(&mut self) -> f32 {
        let now = Instant::now();
        let dt = now.duration_since(self.last).as_secs_f32() * 1000.0;
        self.last = now;
        dt
    }
}

/// A single-threaded executor that runs chunks in order, for deterministic
/// tests and golden renders.
pub struct DeterministicExecutor;

impl DeterministicExecutor {
    /// Run `f(start, end)` over `0..len` sequentially in `chunk`-sized steps.
    pub fn parallel_for<F>(&self, len: usize, chunk: usize, f: F)
    where
        F: Fn(usize, usize),
    {
        let chunk = chunk.max(1);
        let mut start = 0;
        while start < len {
            let end = (start + chunk).min(len);
            f(start, end);
            start = end;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// The test harness runs tests concurrently, and its own worker threads
    /// come and go. Every test serialises on this lock so the thread-count
    /// measurement in `no_thread_churn_over_many_jobs` only sees the pool.
    static POOL_TESTS: Mutex<()> = Mutex::new(());

    fn pool_test_guard() -> std::sync::MutexGuard<'static, ()> {
        POOL_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn thread_count() -> usize {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        status
            .lines()
            .find_map(|line| line.strip_prefix("Threads:"))
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or(0)
    }

    /// Threads created by this crate, identified by name. This is exact even
    /// while the test harness starts and stops its own threads.
    fn worker_thread_count() -> usize {
        let Ok(entries) = std::fs::read_dir("/proc/self/task") else {
            return 0;
        };
        entries
            .flatten()
            .filter(|entry| {
                std::fs::read_to_string(entry.path().join("comm"))
                    .is_ok_and(|comm| comm.trim() == "gfx-worker")
            })
            .count()
    }

    #[test]
    fn parallel_for_sums_every_index() {
        let _guard = pool_test_guard();
        let pool = Pool::new(4);
        let sum = AtomicUsize::new(0);
        // 1001 is not divisible by 4, so the last chunk is partial.
        pool.parallel_for(1001, 4, |start, end| {
            let mut local = 0usize;
            for i in start..end {
                local += i;
            }
            sum.fetch_add(local, Ordering::Relaxed);
        });
        assert_eq!(sum.load(Ordering::Relaxed), 1001 * 1000 / 2);
        assert!(pool.stats().steals >= 1001 / 4);
    }

    #[test]
    fn chunks_cover_each_index_exactly_once() {
        let _guard = pool_test_guard();
        let pool = Pool::new(4);
        let len = 1000;
        let hits: Vec<AtomicUsize> = (0..len).map(|_| AtomicUsize::new(0)).collect();
        let ranges = Mutex::new(Vec::new());
        pool.parallel_for(len, 4, |start, end| {
            assert!(start < end && end <= len);
            for i in start..end {
                hits[i].fetch_add(1, Ordering::Relaxed);
            }
            ranges.lock().unwrap().push((start, end));
        });
        for (i, hit) in hits.iter().enumerate() {
            assert_eq!(
                hit.load(Ordering::Relaxed),
                1,
                "index {i} covered wrong number of times"
            );
        }
        let ranges = ranges.into_inner().unwrap();
        assert_eq!(ranges.len(), len.div_ceil(4));
    }

    #[test]
    fn no_thread_churn_over_many_jobs() {
        let _guard = pool_test_guard();
        let pool = Pool::new(3);
        // Warm up so the threads are actually created and parked.
        pool.parallel_for(16, 4, |_, _| {});

        let before_total = thread_count();
        let before_workers = worker_thread_count();
        assert_eq!(before_workers, 3, "pool did not create its workers");

        for _ in 0..10_000 {
            pool.parallel_for(64, 4, |start, end| {
                let mut acc = 0u64;
                for i in start..end {
                    acc = acc.wrapping_add(i as u64);
                }
                std::hint::black_box(acc);
            });
        }

        let after_workers = worker_thread_count();
        let after_total = thread_count();
        assert_eq!(after_workers, before_workers, "worker threads churned");
        // Harness threads may finish while we run, but the pool must not add
        // any: an increase would mean a thread was created.
        assert!(
            after_total <= before_total,
            "thread count grew {before_total} -> {after_total}"
        );
        assert_eq!(pool.stats().jobs, 10_001);
    }

    #[test]
    fn shutdown_is_clean_and_idempotent() {
        let _guard = pool_test_guard();
        let mut pool = Pool::new(2);
        pool.parallel_for(32, 4, |_, _| {});
        pool.shutdown();
        pool.shutdown();
        assert_eq!(pool.threads(), 0);
        // Joined threads can linger briefly in /proc/self/task after
        // join() returns; poll briefly instead of asserting instantly.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while worker_thread_count() != 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(worker_thread_count(), 0);
        // A parallel_for after shutdown is a no-op rather than a hang.
        pool.parallel_for(8, 4, |_, _| panic!("must not run"));
    }

    #[test]
    fn zero_len_is_a_noop() {
        let _guard = pool_test_guard();
        let pool = Pool::new(2);
        pool.parallel_for(0, 4, |_, _| panic!("must not run"));
        assert_eq!(pool.stats().jobs, 0);
    }

    #[test]
    fn deterministic_executor_covers_in_order() {
        let _guard = pool_test_guard();
        let exec = DeterministicExecutor;
        let seen = Mutex::new(Vec::new());
        exec.parallel_for(10, 4, |start, end| seen.lock().unwrap().push((start, end)));
        assert_eq!(*seen.lock().unwrap(), vec![(0, 4), (4, 8), (8, 10)]);
    }

    #[test]
    fn frame_clock_interval_is_sane() {
        let _guard = pool_test_guard();
        let clock = FrameClock::new(60.0);
        assert!((clock.interval_ms() - 16.6667).abs() < 0.01);
        let bad = FrameClock::new(0.0);
        assert!((bad.interval_ms() - 16.6667).abs() < 0.01);
        let fast = FrameClock::new(120.0);
        assert!((fast.interval_ms() - 8.3333).abs() < 0.01);
    }

    #[test]
    fn frame_clock_wait_paces() {
        let _guard = pool_test_guard();
        let mut clock = FrameClock::new(100.0); // 10 ms
        let start = Instant::now();
        clock.wait();
        clock.wait();
        clock.wait();
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(25),
            "waited only {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(200),
            "waited too long: {elapsed:?}"
        );
        assert!(clock.tick() >= 0.0);
    }

    #[test]
    fn worker_panic_propagates() {
        let _guard = pool_test_guard();
        let pool = Pool::new(2);
        let result = catch_unwind(AssertUnwindSafe(|| {
            pool.parallel_for(8, 4, |_, _| panic!("boom"));
        }));
        assert!(result.is_err());
        // The pool remains usable afterwards.
        let hits = AtomicUsize::new(0);
        pool.parallel_for(8, 4, |_, _| {
            hits.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(hits.load(Ordering::Relaxed), 2);
    }
}
