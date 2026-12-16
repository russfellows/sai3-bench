//! A shared, precise timer for replay.
//!
//! Tokio's timer has a resolution of 1 ms, which is too coarse for replaying a trace whose
//! operations are microseconds apart, and a thread per waiting operation (the old
//! `spawn_blocking` plus `thread::sleep`) uses up the blocking pool, so that operations behind
//! them start late.
//!
//! [`PreciseTimer`] is one dedicated thread that keeps all deadlines in an ordered map and
//! sleeps on a condition variable until the earliest one. Waiters are ordinary futures
//! ([`PreciseTimer::sleep_until`]): any number of them wait on that one thread, and a waiter
//! that is dropped before its deadline removes itself, so nothing is left behind.
//!
//! Precision: the thread asks the kernel for no timer slack (Linux), so a wake-up is as late as
//! the kernel's timer plus the time to schedule the woken task, normally a few tens of
//! microseconds on an idle machine.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::task::{Context, Poll, Waker};
use std::thread::JoinHandle;
use std::time::Instant;

/// Waiters ordered by (deadline, registration number).
type Waiters = BTreeMap<(Instant, u64), Waker>;

struct State {
    waiters: Waiters,
    next_id: u64,
    shutdown: bool,
}

struct Shared {
    state: Mutex<State>,
    wake_thread: Condvar,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // The state is a map that is consistent after every statement; a panic elsewhere
        // while the lock was held must not take the timer down with it.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// One timer thread serving any number of waiters. See the module documentation.
pub struct PreciseTimer {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl PreciseTimer {
    /// Start a timer with its own thread.
    pub fn new() -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                waiters: BTreeMap::new(),
                next_id: 0,
                shutdown: false,
            }),
            wake_thread: Condvar::new(),
        });
        let thread_shared = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("sai3-precise-timer".to_string())
            .spawn(move || timer_thread(thread_shared))
            .expect("cannot start the timer thread");
        Self {
            shared,
            thread: Mutex::new(Some(handle)),
        }
    }

    /// The process-wide timer, started on first use.
    pub fn global() -> &'static PreciseTimer {
        static GLOBAL: OnceLock<PreciseTimer> = OnceLock::new();
        GLOBAL.get_or_init(PreciseTimer::new)
    }

    /// A future that completes at `deadline` (at once if that has passed).
    pub fn sleep_until(&self, deadline: Instant) -> Sleep {
        Sleep {
            shared: Arc::clone(&self.shared),
            deadline,
            key: None,
        }
    }

    /// Number of waiters registered now (for tests and diagnostics).
    pub fn pending(&self) -> usize {
        self.shared.lock().waiters.len()
    }
}

impl Default for PreciseTimer {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PreciseTimer {
    fn drop(&mut self) {
        self.shared.lock().shutdown = true;
        self.shared.wake_thread.notify_all();
        if let Some(handle) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

#[cfg(target_os = "linux")]
fn no_timer_slack() {
    // PR_SET_TIMERSLACK applies to the calling thread only. A value of 1 ns turns the default
    // 50 us of slack off. A failure only costs precision, so it is not an error.
    // SAFETY: prctl with PR_SET_TIMERSLACK takes plain integers and touches no memory.
    unsafe {
        libc::prctl(libc::PR_SET_TIMERSLACK, 1u64, 0u64, 0u64, 0u64);
    }
}

#[cfg(not(target_os = "linux"))]
fn no_timer_slack() {}

fn timer_thread(shared: Arc<Shared>) {
    no_timer_slack();
    let mut due: Vec<Waker> = Vec::new();
    let mut state = shared.lock();
    loop {
        if state.shutdown {
            return;
        }
        let now = Instant::now();
        // Take every waiter whose deadline has come.
        while let Some(entry) = state.waiters.first_entry() {
            if entry.key().0 > now {
                break;
            }
            due.push(entry.remove());
        }
        if !due.is_empty() {
            // Wake outside the lock: a waker may run arbitrary code.
            drop(state);
            for waker in due.drain(..) {
                waker.wake();
            }
            state = shared.lock();
            continue;
        }
        match state.waiters.keys().next().map(|k| k.0) {
            None => {
                state = shared
                    .wake_thread
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
            }
            Some(first) => {
                state = shared
                    .wake_thread
                    .wait_timeout(state, first.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }
    }
}

/// The future returned by [`PreciseTimer::sleep_until`]. Dropping it cancels the wait.
pub struct Sleep {
    shared: Arc<Shared>,
    deadline: Instant,
    key: Option<(Instant, u64)>,
}

impl Future for Sleep {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if Instant::now() >= self.deadline {
            // The timer thread has removed the entry already, or it is still there and is
            // removed when this future is dropped.
            return Poll::Ready(());
        }
        let shared = Arc::clone(&self.shared);
        let mut state = shared.lock();
        if let Some(key) = self.key {
            if let Some(waker) = state.waiters.get_mut(&key) {
                if !waker.will_wake(cx.waker()) {
                    *waker = cx.waker().clone();
                }
                return Poll::Pending;
            }
            // The entry was taken for waking, but the deadline has not passed by our own
            // clock (the clocks agree, so this is a wake-up that raced a poll): register again.
        }
        let id = state.next_id;
        state.next_id += 1;
        let key = (self.deadline, id);
        let is_first = state.waiters.keys().next().is_none_or(|k| key < *k);
        state.waiters.insert(key, cx.waker().clone());
        drop(state);
        self.key = Some(key);
        if is_first {
            shared.wake_thread.notify_one();
        }
        Poll::Pending
    }
}

impl Drop for Sleep {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.shared.lock().waiters.remove(&key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn a_sleep_completes_at_its_deadline_and_not_before() {
        let timer = PreciseTimer::new();
        runtime().block_on(async {
            let deadline = Instant::now() + Duration::from_millis(20);
            timer.sleep_until(deadline).await;
            assert!(Instant::now() >= deadline);
        });
        assert_eq!(timer.pending(), 0);
    }

    #[test]
    fn a_deadline_in_the_past_completes_at_once() {
        let timer = PreciseTimer::new();
        runtime().block_on(async {
            timer.sleep_until(Instant::now()).await;
            assert_eq!(timer.pending(), 0);
        });
    }

    #[test]
    fn waiters_wake_in_deadline_order() {
        let timer = Arc::new(PreciseTimer::new());
        let order = Arc::new(Mutex::new(Vec::new()));
        runtime().block_on(async {
            let base = Instant::now();
            let mut handles = Vec::new();
            // Registered out of order on purpose.
            for ms in [60u64, 20, 40, 10, 50, 30] {
                let timer = Arc::clone(&timer);
                let order = Arc::clone(&order);
                handles.push(tokio::spawn(async move {
                    timer.sleep_until(base + Duration::from_millis(ms)).await;
                    order.lock().unwrap().push(ms);
                }));
            }
            for h in handles {
                h.await.unwrap();
            }
        });
        assert_eq!(*order.lock().unwrap(), vec![10, 20, 30, 40, 50, 60]);
    }

    #[test]
    fn a_dropped_waiter_leaves_nothing_behind() {
        let timer = PreciseTimer::new();
        runtime().block_on(async {
            let far = Instant::now() + Duration::from_secs(3600);
            for _ in 0..1000 {
                // Poll once so that it registers, then drop it unfinished.
                let mut sleep = Box::pin(timer.sleep_until(far));
                let waker = futures::task::noop_waker();
                let mut cx = Context::from_waker(&waker);
                assert!(sleep.as_mut().poll(&mut cx).is_pending());
            }
            assert_eq!(timer.pending(), 0);
        });
    }

    #[test]
    fn a_cancelled_task_leaves_nothing_behind() {
        let timer = Arc::new(PreciseTimer::new());
        runtime().block_on(async {
            let far = Instant::now() + Duration::from_secs(3600);
            let mut handles = Vec::new();
            for _ in 0..200 {
                let timer = Arc::clone(&timer);
                handles.push(tokio::spawn(async move {
                    timer.sleep_until(far).await;
                }));
            }
            // Let them all register.
            let deadline = Instant::now() + Duration::from_secs(5);
            while timer.pending() < 200 && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(timer.pending(), 200);
            for h in &handles {
                h.abort();
            }
            for h in handles {
                let _ = h.await;
            }
            assert_eq!(timer.pending(), 0);
        });
    }

    /// More waiting operations than the blocking pool has threads must not delay another
    /// operation that is due soon. With one blocking thread per waiter (the old code) the
    /// 600 waiters hold all 512 blocking threads and the last one never gets a thread.
    #[test]
    fn many_far_waiters_do_not_delay_one_that_is_due() {
        let rt = runtime();
        let timer = Arc::new(PreciseTimer::new());
        let far = Instant::now() + Duration::from_secs(3600);
        let mut far_tasks = Vec::new();
        for _ in 0..600 {
            let timer = Arc::clone(&timer);
            far_tasks.push(rt.spawn(async move {
                timer.sleep_until(far).await;
            }));
        }
        let started = Instant::now();
        let due = rt.block_on(async {
            let timer = Arc::clone(&timer);
            tokio::time::timeout(Duration::from_secs(5), async move {
                timer
                    .sleep_until(Instant::now() + Duration::from_millis(30))
                    .await;
            })
            .await
        });
        assert!(due.is_ok(), "the waiter that was due did not wake in 5 s");
        assert!(started.elapsed() < Duration::from_secs(2));
        for t in far_tasks {
            t.abort();
        }
        rt.shutdown_background();
    }

    #[test]
    fn typical_lateness_is_far_below_tokio_timer_resolution() {
        let timer = Arc::new(PreciseTimer::new());
        let rt = runtime();
        let mut lateness = rt.block_on(async {
            let mut v = Vec::new();
            for i in 0..300u64 {
                // Deadlines at odd fractions of a millisecond.
                let deadline = Instant::now() + Duration::from_micros(1500 + (i * 37) % 700);
                timer.sleep_until(deadline).await;
                v.push(Instant::now().saturating_duration_since(deadline));
            }
            v
        });
        lateness.sort();
        let median = lateness[lateness.len() / 2];
        let p99 = lateness[lateness.len() * 99 / 100];
        eprintln!("timer lateness: median {median:?}, p99 {p99:?}");
        assert!(
            median < Duration::from_micros(300),
            "median lateness {median:?}"
        );
    }
}
