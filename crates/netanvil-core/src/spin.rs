//! How a worker waits for the time at which its next request is due.
//!
//! A thread that sleeps until then is late by the time it takes to wake up, which
//! is some 10 to 50 microseconds. So a worker wakes up a little early and polls
//! for the rest of the time. It handles responses meanwhile, and only does this
//! if it has nothing else to do.
//!
//! That uses CPU time for nothing, which is only right if nobody else wants it.
//! If threads wait for a CPU, polling makes requests later instead of more
//! punctual, and costs the target its CPU time if it is on the same machine. The
//! kernel counts how long a thread was ready to run but did not get a CPU. If
//! that is more than a little, the worker does not poll for a while. It cannot see
//! whether others wait because of it, so polling can be turned off.

use std::fs::File;
use std::time::{Duration, Instant};

/// Limits for how early to wake up. Beyond the upper one, precision is not worth
/// the CPU time.
const LEAST_LEAD: Duration = Duration::from_micros(5);
const MOST_LEAD: Duration = Duration::from_micros(100);

/// How the lead follows the time that waking up takes: one step down each time it
/// was long enough, and this many up if it was not. So it is long enough in
/// about 49 of 50 cases.
const STEP: Duration = Duration::from_nanos(100);
const STEPS_UP: u32 = 49;

/// Look for a shortage of CPUs after this time. It is also the time for which a
/// worker can be in the way of others.
const CHECK_INTERVAL: Duration = Duration::from_millis(10);

/// Part of the time that this thread may have waited for a CPU. Threads of the
/// kernel take one now and then, but far less than this.
const MOST_WAITING: f64 = 0.05;

/// How long to do without polling after a shortage, at least and at most. Doubled
/// each time that it was not over by then.
const LEAST_PAUSE: Duration = Duration::from_millis(100);
const MOST_PAUSE: Duration = Duration::from_secs(10);

/// The last moments before a request is due are too short to poll. Not more than
/// this, because responses have to wait for it.
const MOST_BLOCKING: Duration = Duration::from_micros(5);

pub(crate) struct Spin {
    /// `None` = never spin.
    shortage: Option<Shortage>,
    lead: Duration,
    /// How long polling takes, on average.
    turn: Duration,
    spent: Duration,
}

impl Spin {
    /// For the calling thread. Without a way to tell whether CPUs are short, it
    /// does not spin even if that is `allowed`.
    pub fn new(allowed: bool, now: Instant) -> Self {
        // A simulated clock does not move while the thread polls for it.
        let allowed = allowed && !netanvil_clock::is_simulated();
        let waiting = allowed.then(CpuWait::of_this_thread).flatten();
        if allowed && waiting.is_none() {
            tracing::debug!(
                "the kernel does not tell how long threads wait for a CPU, not spinning"
            );
        }
        Self {
            shortage: waiting.map(|waiting| Shortage::new(waiting, now)),
            lead: MOST_LEAD / 2,
            turn: MOST_BLOCKING / 2,
            spent: Duration::ZERO,
        }
    }

    /// When to stop sleeping for a request that is due at this time.
    pub fn wake_for(&self, due: Instant, now: Instant) -> Instant {
        match &self.shortage {
            Some(shortage) if !shortage.is_paused(now) => due.checked_sub(self.lead).unwrap_or(due),
            _ => due,
        }
    }

    /// Learn from a sleep that should have ended at `planned`.
    pub fn woke_up(&mut self, planned: Instant, now: Instant) {
        self.lead = if now.saturating_duration_since(planned) > self.lead {
            self.lead + STEP * STEPS_UP
        } else {
            self.lead.saturating_sub(STEP)
        }
        .clamp(LEAST_LEAD, MOST_LEAD);
    }

    /// Spend some of the time until `due`, with one `poll` unless it is too close.
    pub async fn turn(&mut self, due: Instant, start: Instant, poll: impl std::future::Future) {
        let too_close = due.saturating_duration_since(start) <= (2 * self.turn).min(MOST_BLOCKING);
        let mut now;
        if too_close {
            loop {
                now = netanvil_clock::now();
                if now >= due {
                    break;
                }
                std::hint::spin_loop();
            }
        } else {
            poll.await;
            now = netanvil_clock::now();
            // Handling responses takes longer, but says nothing about the next time.
            let turn = (now - start).min(MOST_BLOCKING);
            self.turn = (self.turn * 7 + turn) / 8;
        }
        self.spent += now - start;
        if let Some(shortage) = &mut self.shortage {
            shortage.check(now);
        }
    }

    /// Time spent since the last call.
    pub fn take_spent(&mut self) -> Duration {
        std::mem::take(&mut self.spent)
    }
}

/// Whether threads have to wait for a CPU.
struct Shortage<W = CpuWait> {
    waiting: W,
    /// Time of the last check, and how long the thread had waited until then.
    checked: (Instant, Duration),
    paused_until: Instant,
    /// Length of the last pause, or the next one.
    pause: Duration,
}

impl<W: Waiting> Shortage<W> {
    fn new(waiting: W, now: Instant) -> Self {
        Self {
            checked: (now, waiting.so_far()),
            waiting,
            paused_until: now,
            pause: LEAST_PAUSE,
        }
    }

    fn is_paused(&self, now: Instant) -> bool {
        now < self.paused_until
    }

    /// Called after each turn, so most calls must do nothing.
    fn check(&mut self, now: Instant) {
        let since = self.checked.0.max(self.paused_until);
        let elapsed = now.saturating_duration_since(since);
        if elapsed < CHECK_INTERVAL {
            return;
        }
        let waited = self.waiting.so_far();
        let recently = waited.saturating_sub(self.checked.1);
        // What happened during a pause does not count. Only the next check knows
        // what happened after it.
        let known = self.checked.0 >= self.paused_until;
        self.checked = (now, waited);
        if !known {
            return;
        }
        if recently > elapsed.mul_f64(MOST_WAITING) {
            tracing::debug!(?recently, ?elapsed, pause = ?self.pause, "CPUs are short, not spinning");
            self.paused_until = now + self.pause;
            self.pause = (self.pause * 2).min(MOST_PAUSE);
        } else if now.saturating_duration_since(self.paused_until) > self.pause {
            self.pause = LEAST_PAUSE;
        }
    }
}

trait Waiting {
    /// How long the thread has been ready to run without a CPU.
    fn so_far(&self) -> Duration;
}

/// The kernel's count for one thread.
struct CpuWait(File);

impl CpuWait {
    fn of_this_thread() -> Option<Self> {
        let wait = Self(File::open("/proc/thread-self/schedstat").ok()?);
        wait.read().map(|_| wait)
    }

    #[cfg(unix)]
    fn read(&self) -> Option<Duration> {
        use std::os::unix::fs::FileExt;
        let mut text = [0; 96];
        let length = self.0.read_at(&mut text, 0).ok()?;
        // Nanoseconds with a CPU, nanoseconds without, number of time slices.
        let text = std::str::from_utf8(&text[..length]).ok()?;
        let nanos = text.split_whitespace().nth(1)?.parse().ok()?;
        Some(Duration::from_nanos(nanos))
    }

    #[cfg(not(unix))]
    fn read(&self) -> Option<Duration> {
        None
    }
}

impl Waiting for CpuWait {
    fn so_far(&self) -> Duration {
        self.read().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    fn us(n: u64) -> Duration {
        Duration::from_micros(n)
    }

    #[test]
    fn the_lead_follows_the_time_that_waking_up_takes() {
        let start = Instant::now();
        let mut spin = Spin::new(false, start);
        let mut settle = |typical: u64, rare: u64| {
            let mut enough = 0;
            for i in 0..5000 {
                let took = us(if i % 100 == 0 { rare } else { typical });
                if i >= 2000 {
                    enough += u32::from(spin.lead >= took);
                }
                spin.woke_up(start, start + took);
            }
            (spin.lead, enough)
        };
        let (lead, enough) = settle(20, 25);
        assert!((us(19)..us(31)).contains(&lead), "{lead:?}");
        assert!(enough > 2900, "{enough}");
        // One very slow wake-up in a hundred does not make all others expensive.
        let (lead, enough) = settle(20, 2000);
        assert!((us(19)..us(31)).contains(&lead), "{lead:?}");
        assert!(enough > 2900, "{enough}");
        // A machine that always takes long costs no more than the limit.
        assert_eq!(settle(500, 500).0, MOST_LEAD);
        assert_eq!(settle(1, 1).0, LEAST_LEAD);
    }

    struct Counter(Rc<Cell<Duration>>);

    impl Waiting for Counter {
        fn so_far(&self) -> Duration {
            self.0.get()
        }
    }

    #[test]
    fn a_shortage_of_cpus_pauses_spinning_for_longer_and_longer() {
        let start = Instant::now();
        let waited = Rc::new(Cell::new(Duration::ZERO));
        let mut shortage = Shortage::new(Counter(waited.clone()), start);
        let mut now = start;
        // Checks every 50 us. Of each 10 ms, `share` percent are spent waiting.
        let mut run = |length: Duration, share: u32| {
            let end = now + length;
            let mut paused = Duration::ZERO;
            while now < end {
                now += us(50);
                waited.set(waited.get() + us(50) * share / 100);
                shortage.check(now);
                paused += us(if shortage.is_paused(now) { 50 } else { 0 });
            }
            paused.as_secs_f64() / length.as_secs_f64()
        };
        let second = Duration::from_secs(1);
        assert_eq!(run(second, 1), 0.0);
        // Found within 10 ms, and looked for again less and less often.
        assert!(run(second, 20) > 0.9);
        assert!(run(60 * second, 20) > 0.99);
        // At some time, it is over.
        run(11 * second, 0);
        assert_eq!(run(11 * second, 0), 0.0);
        // A new one is a new one.
        run(us(25_000), 20);
        let paused = run(second, 0);
        assert!((0.05..0.15).contains(&paused), "{paused}");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn the_kernel_tells_how_long_a_thread_waited() {
        // Not everywhere, but this should be known if a test machine does not.
        let wait = CpuWait::of_this_thread().expect("no schedstat");
        let before = wait.so_far();
        assert!(wait.so_far() >= before);
    }
}
