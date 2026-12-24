//! Time limits for code that does not return.
//!
//! Every plugin instance owns a [`Watch`] and runs all plugin code through
//! [`Watch::run`]. One background thread for the whole process looks at the
//! watches every few milliseconds and interrupts calls that take too long, in
//! whatever way the runtime of the plugin offers.
//!
//! On the hot path this costs two stores to memory that the background thread
//! only reads. There is no clock access and no system call.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

/// How often running calls are checked. A call is interrupted at most about
/// two ticks after its time is up.
const TICK: Duration = Duration::from_millis(5);

/// Limits the time that the calls of one plugin instance take.
///
/// Belongs to the thread that runs the plugin.
pub struct Watch {
    shared: Arc<Shared>,
    /// Calls do not nest, and only the owning thread makes them.
    calls: Cell<u64>,
}

/// On its own cache line, so that cores do not slow each other down.
#[repr(align(128))]
struct Shared {
    /// Odd while a call runs. Every call has its own number.
    call: AtomicU64,
    limit_ns: AtomicU64,
    /// The running call was interrupted.
    expired: AtomicBool,
    /// Held while interrupting and while cleaning up after it.
    interrupting: Mutex<()>,
    interrupt: Box<dyn Fn() + Send + Sync>,
}

/// Tells whether the running call has been interrupted.
#[derive(Clone)]
pub struct Expired(Arc<Shared>);

impl Expired {
    pub fn get(&self) -> bool {
        // The flag can be up for a moment on behalf of a call that has just
        // ended. The lock waits until that is settled.
        self.0.expired.load(Relaxed) && {
            let _settled = self.0.interrupting.lock().unwrap();
            self.0.expired.load(Relaxed)
        }
    }
}

impl Watch {
    /// `interrupt` is called from another thread, repeatedly until the call
    /// has ended: a script may catch the first interruption. It is never
    /// called while no call is running.
    pub fn new(interrupt: impl Fn() + Send + Sync + 'static) -> Self {
        let shared = Arc::new(Shared {
            call: AtomicU64::new(0),
            limit_ns: AtomicU64::new(0),
            expired: AtomicBool::new(false),
            interrupting: Mutex::new(()),
            interrupt: Box::new(interrupt),
        });
        register(&shared);
        Self {
            shared,
            calls: Cell::new(0),
        }
    }

    pub fn expired(&self) -> Expired {
        Expired(self.shared.clone())
    }

    /// Run `call`, interrupting it after `limit`. If that happened, `reset`
    /// has to undo the interruption, and the result is `None`.
    pub fn run<R>(
        &self,
        limit: Duration,
        call: impl FnOnce() -> R,
        reset: impl FnOnce(),
    ) -> Option<R> {
        let running = self.start(limit);
        let result = call();
        let expired = running.finish();
        if expired {
            // No interruption can be in progress: this call has ended.
            reset();
            return None;
        }
        Some(result)
    }

    fn start(&self, limit: Duration) -> Running<'_> {
        let id = self.calls.get() + 1;
        debug_assert!(id % 2 == 1, "calls must not nest");
        self.calls.set(id);
        let limit = u64::try_from(limit.as_nanos()).unwrap_or(u64::MAX);
        self.shared.limit_ns.store(limit, Relaxed);
        self.shared.call.store(id, Release);
        Running { watch: self }
    }
}

/// Ends the call even if it panics, so that its thread is left alone.
struct Running<'a> {
    watch: &'a Watch,
}

impl Running<'_> {
    fn finish(self) -> bool {
        let expired = self.end();
        std::mem::forget(self);
        expired
    }

    /// The watchdog announces an interruption and then checks that the call
    /// is still running; this does the opposite. One of them sees the other,
    /// so an interruption never outlasts its call unnoticed.
    fn end(&self) -> bool {
        let shared = &self.watch.shared;
        let id = self.watch.calls.get() + 1;
        self.watch.calls.set(id);
        shared.call.store(id, SeqCst);
        if !shared.expired.load(SeqCst) {
            return false;
        }
        let _wait = shared.interrupting.lock().unwrap();
        shared.expired.swap(false, SeqCst)
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.end();
    }
}

impl Shared {
    /// Called on every tick after the time of `call` is up.
    fn try_interrupt(&self, call: u64) {
        let _guard = self.interrupting.lock().unwrap();
        let earlier = self.expired.swap(true, SeqCst);
        if self.call.load(SeqCst) == call {
            (self.interrupt)();
        } else {
            // An earlier tick may have interrupted the call, which `end` has yet
            // to see.
            self.expired.store(earlier, SeqCst);
        }
    }
}

struct Watchdog {
    watches: Mutex<Vec<Weak<Shared>>>,
    added: Condvar,
}

static WATCHDOG: Watchdog = Watchdog {
    watches: Mutex::new(Vec::new()),
    added: Condvar::new(),
};

fn register(shared: &Arc<Shared>) {
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| {
        std::thread::Builder::new()
            .name("netanvil-plugin-watchdog".into())
            .spawn(|| WATCHDOG.watch())
            .expect("the plugin watchdog thread starts");
    });
    WATCHDOG
        .watches
        .lock()
        .unwrap()
        .push(Arc::downgrade(shared));
    WATCHDOG.added.notify_one();
}

static PAUSED: AtomicBool = AtomicBool::new(false);

/// Whether plugins are interrupted in this process. Without that, tests can see
/// what happens when one cannot be stopped.
#[doc(hidden)]
pub fn set_interrupting(on: bool) {
    PAUSED.store(!on, Relaxed);
}

/// What the watchdog knows about a watch.
struct Seen {
    shared: Weak<Shared>,
    call: u64,
    running_for: Duration,
}

impl Watchdog {
    /// Lives as long as the process, asleep while there are no plugins.
    fn watch(&self) {
        let mut seen: Vec<Seen> = Vec::new();
        let mut last_tick = Instant::now();
        loop {
            {
                let mut added = self.watches.lock().unwrap();
                while seen.is_empty() && added.is_empty() {
                    added = self.added.wait(added).unwrap();
                }
                seen.extend(added.drain(..).map(|shared| Seen {
                    shared,
                    call: 0,
                    running_for: Duration::ZERO,
                }));
            }
            std::thread::sleep(TICK);

            // When this thread was held up, the plugins probably were too.
            let elapsed = last_tick.elapsed().min(TICK * 4);
            last_tick = Instant::now();
            seen.retain_mut(|watch| watch.check(elapsed));
        }
    }
}

impl Seen {
    /// Returns false once the plugin is gone.
    fn check(&mut self, elapsed: Duration) -> bool {
        let Some(shared) = self.shared.upgrade() else {
            return false;
        };
        let call = shared.call.load(Acquire);
        if call != self.call {
            self.call = call;
            self.running_for = Duration::ZERO;
        } else if call % 2 == 1 {
            self.running_for += elapsed;
            let limit = u128::from(shared.limit_ns.load(Relaxed));
            if self.running_for.as_nanos() >= limit && !PAUSED.load(Relaxed) {
                shared.try_interrupt(call);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A watch whose interruption sets a flag.
    fn flag_watch() -> (Watch, Arc<AtomicBool>) {
        let flag = Arc::new(AtomicBool::new(false));
        let watch = Watch::new({
            let flag = flag.clone();
            move || flag.store(true, SeqCst)
        });
        (watch, flag)
    }

    fn spin_until(flag: &AtomicBool) {
        let start = Instant::now();
        while !flag.load(SeqCst) {
            assert!(start.elapsed() < Duration::from_secs(20), "not interrupted");
            std::thread::yield_now();
        }
    }

    const LONG: Duration = Duration::from_secs(3600);
    const SHORT: Duration = Duration::from_millis(10);

    #[test]
    fn a_long_call_is_interrupted_and_the_next_one_is_not() {
        let (watch, flag) = flag_watch();
        for _ in 0..3 {
            let reset = || flag.store(false, SeqCst);
            assert_eq!(watch.run(SHORT, || spin_until(&flag), reset), None);
            assert_eq!(watch.run(LONG, || 7, || panic!("reset")), Some(7));
            std::thread::sleep(TICK * 4);
            assert!(!flag.load(SeqCst), "interrupted while nothing ran");
        }
    }

    #[test]
    fn the_interruption_is_repeated_until_the_call_ends() {
        let (watch, flag) = flag_watch();
        let call = || {
            for _ in 0..3 {
                spin_until(&flag);
                flag.store(false, SeqCst);
            }
        };
        assert_eq!(watch.run(SHORT, call, || ()), None);
    }

    #[test]
    fn a_call_that_panics_is_not_watched_any_more() {
        let (watch, flag) = flag_watch();
        let call = || watch.run(SHORT, || panic!("expected"), || ());
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(call)).is_err());
        std::thread::sleep(SHORT * 5);
        assert!(!flag.load(SeqCst));
        assert_eq!(watch.run(LONG, || 1, || ()), Some(1));
    }

    /// A call that was interrupted may end just before the next tick.
    #[test]
    fn a_late_tick_does_not_hide_an_interruption() {
        let (watch, flag) = flag_watch();
        let running = watch.start(LONG);
        let call = watch.calls.get();
        watch.shared.try_interrupt(call);
        assert!(flag.load(SeqCst));
        // The beginning of `end`.
        watch.shared.call.store(call + 1, SeqCst);
        watch.shared.try_interrupt(call);
        assert!(running.finish(), "the interruption is forgotten");

        // A tick that comes after the end leaves nothing behind.
        watch.shared.try_interrupt(call);
        assert_eq!(watch.run(LONG, || 1, || panic!("reset")), Some(1));
    }

    /// Calls that take about as long as the limit end while they are being
    /// interrupted. No interruption may be missed or hit a later call.
    #[test]
    fn interruptions_race_with_the_end_of_calls() {
        let (watch, flag) = flag_watch();
        let mut interrupted = 0;
        for i in 0..60u64 {
            let reset = || {
                interrupted += 1;
                assert!(flag.swap(false, SeqCst));
            };
            let nap = Duration::from_micros(9_000 + 150 * i);
            watch.run(SHORT, || std::thread::sleep(nap), reset);
            assert!(!flag.load(SeqCst), "a stale interruption");
        }
        assert!(interrupted > 0);
    }
}
