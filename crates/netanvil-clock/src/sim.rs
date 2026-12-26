//! A clock that a test moves.
//!
//! [`Sim::start`] puts the thread on it. From then on the clock stands still
//! while the thread computes, and jumps when the thread waits: to the end of
//! the wait, or to the next thing that is due before it. There are two ways to
//! wait:
//!
//! - **A blocking wait** ([`blocking`](crate::blocking)). The things that the
//!   test has scheduled with [`Sim::at`], [`Sim::after`] and [`Sim::every`]
//!   until the end of the wait happen during it, each at its instant. That is
//!   how a test talks to a loop that keeps its thread, as the timer thread and
//!   the coordinator do:
//!
//!   ```
//!   use std::time::Duration;
//!   use netanvil_clock::{blocking, sim::Sim};
//!
//!   let sim = Sim::start();
//!   let (tx, rx) = flume::unbounded();
//!   sim.at(Duration::from_secs(3600), move || tx.send("stop").unwrap());
//!   // What is tested would wait like this. It takes no time.
//!   assert_eq!(blocking::recv(&rx), Ok("stop"));
//!   assert_eq!(sim.elapsed(), Duration::from_secs(3600));
//!   ```
//!
//! - **A task that waits** ([`sleep_until`](crate::sleep_until),
//!   [`timeout`](crate::timeout)), in the event loop of [`Sim::block_on`]. When
//!   no task can run, the clock jumps to the next timer:
//!
//!   ```
//!   use std::time::Duration;
//!   use netanvil_clock::sim::Sim;
//!
//!   let sim = Sim::start();
//!   sim.block_on(async {
//!       let task = compio::runtime::spawn(netanvil_clock::sleep(Duration::from_secs(60)));
//!       let waited = netanvil_clock::timeout(Duration::from_secs(90), task).await;
//!       assert!(waited.is_ok());
//!   });
//!   assert_eq!(sim.elapsed(), Duration::from_secs(60));
//!   ```
//!
//! # What it cannot do
//!
//! - Only this thread is on the clock. Another thread has the real one, and
//!   what it sends arrives at whatever instant the clock has reached.
//! - The clock does not wait for sockets: when no task can run, it jumps, also
//!   if an answer is on its way. So a test on a simulated clock should not use
//!   the network. What has arrived already is seen before the clock moves.
//! - A timer of compio itself (`compio::time`) still takes its real time.
//! - A loop that waits for the clock without giving up the thread never ends.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use flume::{Receiver, RecvError, RecvTimeoutError, TryRecvError};

use crate::blocking::Either;

/// How far the clock may go unless the test says otherwise. A test that waits
/// for something that never comes fails here instead of running forever.
pub const DEFAULT_LIMIT: Duration = Duration::from_secs(3600);

/// Tasks to run before the event loop looks for finished I/O again.
const TASKS_PER_LOOK: u32 = 64;

thread_local! {
    /// Whether this thread is in a simulation. All that a thread which is not
    /// pays for the feature is reading this.
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static CURRENT: RefCell<Option<Rc<State>>> = const { RefCell::new(None) };
}

/// The instant and the number of what is due. The number keeps things of the
/// same instant in the order in which they were scheduled.
type Key = (Instant, u64);

enum Due {
    /// A task waits for this instant.
    Wake(Waker),
    /// The test wants this to happen.
    Event(Box<dyn FnOnce()>),
    /// The same, and again after every interval.
    Repeat(Duration, Box<dyn FnMut()>),
}

struct State {
    started: Instant,
    now: Cell<Instant>,
    limit: Cell<Duration>,
    /// What every look at the clock adds to it.
    read_cost: Cell<Duration>,
    due: RefCell<BTreeMap<Key, Due>>,
    next_number: Cell<u64>,
}

fn current() -> Option<Rc<State>> {
    if !ACTIVE.get() {
        return None;
    }
    CURRENT.with_borrow(Clone::clone)
}

fn expect_current() -> Rc<State> {
    current().expect("this thread is not on a simulated clock")
}

impl State {
    fn schedule(&self, at: Instant, due: Due) -> Key {
        let number = self.next_number.get();
        self.next_number.set(number + 1);
        // Nothing can happen in the past.
        let key = (at.max(self.now.get()), number);
        self.due.borrow_mut().insert(key, due);
        key
    }

    fn cancel(&self, key: Key) {
        self.due.borrow_mut().remove(&key);
    }

    /// Move the clock, never back.
    fn set(&self, to: Instant) {
        if to <= self.now.get() {
            return;
        }
        let limit = self.limit.get();
        assert!(
            to.saturating_duration_since(self.started) <= limit,
            "the simulated clock would pass its limit of {limit:?}: the test waits for \
             something that does not come (or needs `Sim::limit`)"
        );
        self.now.set(to);
    }

    /// What the code that is tested sees.
    fn read(&self) -> Instant {
        let now = self.now.get();
        let cost = self.read_cost.get();
        if !cost.is_zero() {
            self.set(now + cost);
        }
        now
    }

    /// When the next thing is due.
    fn next_due(&self) -> Option<Instant> {
        self.due.borrow().keys().next().map(|(at, _)| *at)
    }

    /// Move the clock to the next thing that is due until `end`, and let it
    /// happen. Whether there was one.
    fn step(&self, end: Option<Instant>) -> bool {
        let next = {
            let mut due = self.due.borrow_mut();
            match due.first_entry() {
                Some(entry) if end.is_none_or(|end| entry.key().0 <= end) => entry.remove_entry(),
                _ => return false,
            }
        };
        let ((at, _), due) = next;
        self.set(at);
        // Nothing is borrowed here: what happens may schedule, and may wait.
        match due {
            Due::Wake(waker) => waker.wake(),
            Due::Event(event) => event(),
            Due::Repeat(interval, mut event) => {
                event();
                self.schedule(at + interval, Due::Repeat(interval, event));
            }
        }
        true
    }

    /// Let everything happen that is due until `end`, and move the clock there.
    fn advance_to(&self, end: Instant) {
        while self.step(Some(end)) {}
        self.set(end);
    }
}

/// A thread on a simulated clock, from [`Sim::start`] until this is dropped.
pub struct Sim {
    state: Rc<State>,
    /// It belongs to its thread.
    _not_send: PhantomData<*const ()>,
}

impl Sim {
    /// Put this thread on a simulated clock. It starts at the present.
    ///
    /// # Panics
    ///
    /// If the thread is on one already.
    pub fn start() -> Self {
        assert!(!ACTIVE.get(), "this thread is on a simulated clock already");
        let started = Instant::now();
        let state = Rc::new(State {
            started,
            now: Cell::new(started),
            limit: Cell::new(DEFAULT_LIMIT),
            read_cost: Cell::new(Duration::ZERO),
            due: RefCell::default(),
            next_number: Cell::new(0),
        });
        CURRENT.set(Some(state.clone()));
        ACTIVE.set(true);
        Self {
            state,
            _not_send: PhantomData,
        }
    }

    /// Let the clock go this far from its start, instead of [`DEFAULT_LIMIT`].
    pub fn limit(self, limit: Duration) -> Self {
        self.state.limit.set(limit);
        self
    }

    /// Let every look at the clock ([`now`](crate::now)) take this long, as if
    /// the thread had computed since the last one. What is due meanwhile
    /// happens at the next wait, as for a thread that is busy.
    ///
    /// Without it, a thread that does not wait never sees time pass. That is
    /// what makes a test exact, but code that gives up after some time never
    /// does then: this is for testing such code.
    pub fn read_cost(self, cost: Duration) -> Self {
        self.state.read_cost.set(cost);
        self
    }

    /// When the clock started.
    pub fn started(&self) -> Instant {
        self.state.started
    }

    /// What time it is.
    pub fn now(&self) -> Instant {
        self.state.now.get()
    }

    /// How far the clock has come since its start.
    pub fn elapsed(&self) -> Duration {
        self.now().saturating_duration_since(self.started())
    }

    /// Let `event` happen when the clock is this far from its start, or as soon
    /// as possible if it is further already.
    pub fn at(&self, offset: Duration, event: impl FnOnce() + 'static) {
        let at = self.started() + offset;
        self.state.schedule(at, Due::Event(Box::new(event)));
    }

    /// Let `event` happen this much later than now.
    pub fn after(&self, delay: Duration, event: impl FnOnce() + 'static) {
        after(delay, event);
    }

    /// Let `event` happen after every `interval`, for as long as the simulation
    /// lasts.
    ///
    /// # Panics
    ///
    /// If the interval is zero, which would keep the clock where it is.
    pub fn every(&self, interval: Duration, event: impl FnMut() + 'static) {
        every(interval, event);
    }

    /// Move the clock by this much, as a blocking sleep does: what is due until
    /// then happens, each thing at its instant.
    pub fn advance(&self, by: Duration) {
        self.state.advance_to(self.now() + by);
    }

    /// Whether anything is scheduled, or any task waits for an instant.
    pub fn has_due(&self) -> bool {
        self.state.next_due().is_some()
    }

    /// Run `future` and the tasks that it spawns in an event loop of compio
    /// which moves the clock: when no task can run and no I/O has finished, the
    /// clock jumps to what is due next. Only if nothing is due either, the
    /// thread waits for the world outside (I/O, another thread).
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        let runtime = compio::runtime::Runtime::builder()
            // One task for each call of `run`, so that the loop sees whether
            // one was waiting.
            .event_interval(1)
            .build()
            .expect("cannot create runtime");
        runtime.enter(|| EventLoop::new(&runtime, &self.state).run(future))
    }
}

impl Drop for Sim {
    fn drop(&mut self) {
        ACTIVE.set(false);
        CURRENT.set(None);
        // Events may own what refers to the simulation.
        let due = std::mem::take(&mut *self.state.due.borrow_mut());
        drop(due);
    }
}

/// Run an asynchronous test on a simulated clock of its own: [`Sim::start`] and
/// [`Sim::block_on`].
pub fn run<F: Future>(future: F) -> F::Output {
    Sim::start().block_on(future)
}

/// Whether this thread is on a simulated clock.
pub fn is_active() -> bool {
    ACTIVE.get()
}

/// How far the simulated clock of this thread has come since its start.
///
/// # Panics
///
/// Like everything below, if the thread is not on a simulated clock.
pub fn elapsed() -> Duration {
    let state = expect_current();
    state.now.get().saturating_duration_since(state.started)
}

/// [`Sim::after`], for what has no access to the `Sim`: an event, a task.
pub fn after(delay: Duration, event: impl FnOnce() + 'static) {
    let state = expect_current();
    state.schedule(state.now.get() + delay, Due::Event(Box::new(event)));
}

/// [`Sim::every`], for what has no access to the `Sim`.
pub fn every(interval: Duration, event: impl FnMut() + 'static) {
    assert!(!interval.is_zero(), "the interval must not be zero");
    let state = expect_current();
    let first = state.now.get() + interval;
    state.schedule(first, Due::Repeat(interval, Box::new(event)));
}

/// Wait until every other task has done what it can do at this instant. The
/// clock does not move. For tests, in [`Sim::block_on`].
pub async fn settled() {
    let state = expect_current();
    Sleep::new(state.clone(), state.now.get(), true).await
}

// --- What the crate asks. `None` and `false`: not in a simulation. ---

#[inline]
pub(crate) fn now() -> Option<Instant> {
    if !ACTIVE.get() {
        return None;
    }
    CURRENT.with_borrow(|state| state.as_ref().map(|state| state.read()))
}

pub(crate) fn sleep(duration: Duration) -> bool {
    let Some(state) = current() else {
        return false;
    };
    match state.now.get().checked_add(duration) {
        Some(end) => state.advance_to(end),
        None => forever(&state),
    }
    true
}

/// Let everything happen that is scheduled. That ends at the limit of the
/// clock if something repeats, and fails otherwise: nothing would ever end
/// this wait.
fn forever(state: &State) -> ! {
    while state.step(None) {}
    panic!("the thread would wait forever: nothing is scheduled any more");
}

pub(crate) fn recv<T>(rx: &Receiver<T>) -> Option<Result<T, RecvError>> {
    let state = current()?;
    loop {
        match rx.try_recv() {
            Ok(message) => return Some(Ok(message)),
            Err(TryRecvError::Disconnected) => return Some(Err(RecvError::Disconnected)),
            Err(TryRecvError::Empty) => {}
        }
        assert!(
            state.step(None),
            "the thread would wait forever: no message is there, and nothing is scheduled \
             that could send one"
        );
    }
}

pub(crate) fn recv_deadline<T>(
    rx: &Receiver<T>,
    deadline: Instant,
) -> Option<Result<T, RecvTimeoutError>> {
    let state = current()?;
    loop {
        match rx.try_recv() {
            Ok(message) => return Some(Ok(message)),
            Err(TryRecvError::Disconnected) => return Some(Err(RecvTimeoutError::Disconnected)),
            Err(TryRecvError::Empty) => {}
        }
        if !state.step(Some(deadline)) {
            state.set(deadline);
            return Some(Err(RecvTimeoutError::Timeout));
        }
    }
}

/// The outer `None`: not in a simulation.
pub(crate) fn recv_either<A, B>(
    first: Option<&Receiver<A>>,
    second: Option<&Receiver<B>>,
    deadline: Instant,
) -> Option<Option<Either<A, B>>> {
    fn look<T>(rx: Option<&Receiver<T>>) -> Option<Result<T, RecvError>> {
        match rx?.try_recv() {
            Ok(message) => Some(Ok(message)),
            Err(TryRecvError::Disconnected) => Some(Err(RecvError::Disconnected)),
            Err(TryRecvError::Empty) => None,
        }
    }
    let state = current()?;
    loop {
        if let Some(received) = look(first) {
            return Some(Some(Either::First(received)));
        }
        if let Some(received) = look(second) {
            return Some(Some(Either::Second(received)));
        }
        if !state.step(Some(deadline)) {
            state.set(deadline);
            return Some(None);
        }
    }
}

/// A task that waits for an instant of the simulated clock.
pub(crate) struct Sleep {
    state: Rc<State>,
    until: Instant,
    /// Where its waker is, while it waits.
    key: Option<Key>,
    /// Wait for a turn even if the instant has come.
    behind_others: bool,
}

impl Sleep {
    /// `None` if the thread is not in a simulation.
    pub(crate) fn until(deadline: Instant) -> Option<Self> {
        Some(Self::new(current()?, deadline, false))
    }

    fn new(state: Rc<State>, until: Instant, behind_others: bool) -> Self {
        Self {
            state,
            until,
            key: None,
            behind_others,
        }
    }
}

impl Future for Sleep {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = &mut *self;
        let waits = this.key.is_some_and(|key| {
            let mut due = this.state.due.borrow_mut();
            match due.get_mut(&key) {
                // Woken by something else: the task may have moved.
                Some(Due::Wake(waker)) => {
                    waker.clone_from(cx.waker());
                    true
                }
                _ => false,
            }
        });
        if waits {
            return Poll::Pending;
        }
        let was_woken = this.key.take().is_some();
        if was_woken || (!this.behind_others && this.until <= this.state.now.get()) {
            return Poll::Ready(());
        }
        let wake = Due::Wake(cx.waker().clone());
        this.key = Some(this.state.schedule(this.until, wake));
        Poll::Pending
    }
}

impl Drop for Sleep {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.state.cancel(key);
        }
    }
}

/// Wakes the future that [`Sim::block_on`] runs.
struct MainWaker {
    woken: AtomicBool,
    /// The thread of the event loop, and what ends its wait for I/O.
    thread: ThreadId,
    driver: Waker,
}

impl Wake for MainWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        if std::thread::current().id() != self.thread {
            self.driver.wake_by_ref();
        }
    }
}

/// A task that tells whether it has had its turn. Tasks run in the order in
/// which they were woken, so if it is the next one to run after being woken, no
/// other task was waiting.
#[derive(Default)]
struct Marker {
    had_turn: Cell<bool>,
    waker: RefCell<Option<Waker>>,
}

struct MarkerTask(Rc<Marker>);

impl Future for MarkerTask {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        self.0.had_turn.set(true);
        *self.0.waker.borrow_mut() = Some(cx.waker().clone());
        Poll::Pending
    }
}

struct EventLoop<'a> {
    runtime: &'a compio::runtime::Runtime,
    state: &'a State,
    main: Arc<MainWaker>,
    marker: Rc<Marker>,
    /// Dropping it would end the task of the marker.
    _marker_task: compio::runtime::JoinHandle<()>,
}

impl<'a> EventLoop<'a> {
    fn new(runtime: &'a compio::runtime::Runtime, state: &'a State) -> Self {
        let main = Arc::new(MainWaker {
            woken: AtomicBool::new(true),
            thread: std::thread::current().id(),
            driver: runtime.waker(),
        });
        let marker = Rc::new(Marker::default());
        let marker_task = runtime.spawn(MarkerTask(marker.clone()));
        Self {
            runtime,
            state,
            main,
            marker,
            _marker_task: marker_task,
        }
    }

    fn run<F: Future>(&self, future: F) -> F::Output {
        let mut future = pin!(future);
        let waker = Waker::from(self.main.clone());
        let mut cx = Context::from_waker(&waker);
        let mut tasks_since_look = 0;
        loop {
            if self.main.woken.swap(false, Ordering::AcqRel) {
                if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
                    return output;
                }
            }
            // One task.
            let more = self.runtime.run();
            if more || self.main.woken.load(Ordering::Acquire) {
                tasks_since_look += 1;
                if tasks_since_look >= TASKS_PER_LOOK {
                    // Tasks that keep each other busy must not keep I/O out.
                    tasks_since_look = 0;
                    self.runtime.poll_with(Some(Duration::ZERO));
                }
                continue;
            }
            tasks_since_look = 0;
            // No task can run. First, what the world outside has finished.
            if self.finished_io() {
                continue;
            }
            // Then, what is due next.
            if self.state.step(None) {
                continue;
            }
            // Only the world outside can go on from here.
            self.runtime.poll();
        }
    }

    /// Look for finished I/O without waiting. Whether a task or the main future
    /// can go on because of it.
    fn finished_io(&self) -> bool {
        self.runtime.poll_with(Some(Duration::ZERO));
        self.marker.had_turn.set(false);
        let Some(waker) = self.marker.waker.borrow_mut().take() else {
            // The marker has not had its first turn: tasks are waiting.
            return true;
        };
        // Behind everything that the look has woken.
        waker.wake();
        let more = self.runtime.run();
        !self.marker.had_turn.get() || more || self.main.woken.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use super::{settled, Sim};
    use crate::blocking::{self, Either};
    use crate::{sleep, sleep_until, timeout, Elapsed};

    const SECOND: Duration = Duration::from_secs(1);
    const MILLI: Duration = Duration::from_millis(1);

    /// What happened, with the time since the start of the simulation.
    #[derive(Clone, Default)]
    struct Log(Rc<RefCell<Vec<(Duration, &'static str)>>>);

    impl Log {
        fn add(&self, what: &'static str) {
            self.0.borrow_mut().push((super::elapsed(), what));
        }

        fn adder(&self, what: &'static str) -> impl Fn() + 'static {
            let log = self.clone();
            move || log.add(what)
        }

        fn take(&self) -> Vec<(Duration, &'static str)> {
            std::mem::take(&mut self.0.borrow_mut())
        }
    }

    #[test]
    fn the_clock_stands_still_until_the_thread_waits() {
        let sim = Sim::start();
        let start = crate::now();
        assert_eq!(start, sim.started());
        std::thread::sleep(5 * MILLI);
        assert_eq!(crate::now(), start);
        assert_eq!(crate::since(start), Duration::ZERO);

        let real = Instant::now();
        blocking::sleep(3600 * SECOND);
        assert_eq!(crate::now(), start + 3600 * SECOND);
        blocking::sleep_until(start);
        assert_eq!(sim.elapsed(), 3600 * SECOND);
        assert!(real.elapsed() < SECOND, "a simulated wait takes no time");
    }

    #[test]
    fn the_thread_has_the_real_clock_again_after_the_simulation() {
        assert!(!super::is_active());
        let sim = Sim::start();
        assert!(super::is_active());
        blocking::sleep(3600 * SECOND);
        drop(sim);
        assert!(!super::is_active());
        let now = crate::now();
        assert!(now <= Instant::now() && now + SECOND > Instant::now());
        // And can start another one.
        let sim = Sim::start();
        assert_eq!(sim.elapsed(), Duration::ZERO);
    }

    #[test]
    fn another_thread_keeps_the_real_clock() {
        let _sim = Sim::start();
        blocking::sleep(3600 * SECOND);
        let there = std::thread::spawn(|| (super::is_active(), crate::now()));
        let (active, now) = there.join().unwrap();
        assert!(!active);
        assert!(now < crate::now());
    }

    #[test]
    #[should_panic(expected = "on a simulated clock already")]
    fn a_thread_can_only_be_in_one_simulation() {
        let _first = Sim::start();
        let _second = Sim::start();
    }

    #[test]
    fn events_happen_in_order_while_the_thread_sleeps() {
        let sim = Sim::start();
        let log = Log::default();
        sim.at(3 * SECOND, log.adder("third"));
        sim.at(SECOND, log.adder("first"));
        sim.at(2 * SECOND, log.adder("second a"));
        sim.at(2 * SECOND, log.adder("second b"));
        sim.at(10 * SECOND, log.adder("late"));

        blocking::sleep(5 * SECOND);
        let expected = [
            (SECOND, "first"),
            (2 * SECOND, "second a"),
            (2 * SECOND, "second b"),
            (3 * SECOND, "third"),
        ];
        assert_eq!(log.take(), expected);
        assert_eq!(sim.elapsed(), 5 * SECOND);
        assert!(sim.has_due());

        sim.advance(5 * SECOND);
        assert_eq!(log.take(), [(10 * SECOND, "late")]);
        assert!(!sim.has_due());
    }

    #[test]
    fn an_event_for_the_past_happens_as_soon_as_possible() {
        let sim = Sim::start();
        blocking::sleep(5 * SECOND);
        let log = Log::default();
        sim.at(SECOND, log.adder("late"));
        sim.after(SECOND, log.adder("after"));
        blocking::sleep(Duration::ZERO);
        assert_eq!(log.take(), [(5 * SECOND, "late")]);
        blocking::sleep(SECOND);
        assert_eq!(log.take(), [(6 * SECOND, "after")]);
    }

    #[test]
    fn an_event_can_schedule_and_repeat() {
        let sim = Sim::start();
        let log = Log::default();
        let then = log.adder("then");
        sim.at(SECOND, move || super::after(SECOND / 2, then));
        sim.every(SECOND, log.adder("tick"));
        blocking::sleep(3 * SECOND);
        let expected = [
            (SECOND, "tick"),
            (SECOND * 3 / 2, "then"),
            (2 * SECOND, "tick"),
            (3 * SECOND, "tick"),
        ];
        assert_eq!(log.take(), expected);
    }

    #[test]
    fn a_blocking_wait_ends_when_an_event_sends() {
        let sim = Sim::start();
        let (tx, rx) = flume::unbounded();
        let later = tx.clone();
        sim.at(SECOND, move || tx.send("first").unwrap());
        sim.at(3 * SECOND, move || later.send("second").unwrap());

        assert_eq!(blocking::recv_timeout(&rx, 5 * SECOND), Ok("first"));
        assert_eq!(sim.elapsed(), SECOND);
        let waited = blocking::recv_timeout(&rx, SECOND);
        assert_eq!(waited, Err(flume::RecvTimeoutError::Timeout));
        assert_eq!(sim.elapsed(), 2 * SECOND);
        assert_eq!(blocking::recv(&rx), Ok("second"));
        assert_eq!(sim.elapsed(), 3 * SECOND);
        // Both senders are gone with their events.
        assert_eq!(blocking::recv(&rx), Err(flume::RecvError::Disconnected));
        let waited = blocking::recv_deadline(&rx, sim.now() + SECOND);
        assert_eq!(waited, Err(flume::RecvTimeoutError::Disconnected));
        assert_eq!(sim.elapsed(), 3 * SECOND);
    }

    #[test]
    fn a_message_that_is_there_is_taken_before_anything_happens() {
        let sim = Sim::start();
        let (tx, rx) = flume::unbounded();
        tx.send(1).unwrap();
        let log = Log::default();
        sim.at(Duration::ZERO, log.adder("event"));
        assert_eq!(blocking::recv_deadline(&rx, sim.now()), Ok(1));
        assert!(log.take().is_empty());
    }

    #[test]
    fn either_channel_ends_a_simulated_wait() {
        let sim = Sim::start();
        let (numbers, first) = flume::unbounded::<u8>();
        let (words, second) = flume::unbounded::<&str>();
        let keeps_words = words.clone();
        sim.at(SECOND, move || words.send("word").unwrap());
        sim.at(2 * SECOND, move || numbers.send(7).unwrap());
        let both =
            |timeout| blocking::recv_either(Some(&first), Some(&second), sim.now() + timeout);

        assert!(matches!(both(5 * SECOND), Some(Either::Second(Ok("word")))));
        assert_eq!(sim.elapsed(), SECOND);
        assert!(matches!(both(5 * SECOND), Some(Either::First(Ok(7)))));
        assert_eq!(sim.elapsed(), 2 * SECOND);
        // The sender of the numbers is gone now, which is said every time.
        assert!(matches!(both(SECOND), Some(Either::First(Err(_)))));
        let none = None::<&flume::Receiver<u8>>;
        let waited = blocking::recv_either(none, Some(&second), sim.now() + SECOND);
        assert!(waited.is_none());
        assert_eq!(sim.elapsed(), 3 * SECOND);
        drop(keeps_words);
        let waited = blocking::recv_either(none, Some(&second), sim.now() + SECOND);
        assert!(matches!(waited, Some(Either::Second(Err(_)))));
        assert!(blocking::recv_either(none, none, sim.now() + SECOND).is_none());
        assert_eq!(sim.elapsed(), 4 * SECOND);
    }

    #[test]
    fn looking_at_the_clock_can_take_time() {
        let sim = Sim::start().read_cost(MILLI);
        let log = Log::default();
        sim.at(SECOND / 2, log.adder("event"));
        let start = crate::now();
        // Like work that gives up after a second.
        let mut rounds = 0;
        while crate::since(start) < SECOND {
            rounds += 1;
        }
        // The first look was at the start, and took a millisecond itself.
        assert_eq!(rounds, 999);
        // The test does not pay for its own looks.
        assert_eq!(sim.elapsed(), SECOND + MILLI);
        assert_eq!(sim.elapsed(), SECOND + MILLI);
        // The thread did not wait, so nothing else has happened yet.
        assert!(log.take().is_empty());
        blocking::sleep(Duration::ZERO);
        assert_eq!(log.take().len(), 1);
    }

    #[test]
    #[should_panic(expected = "would wait forever")]
    fn waiting_for_what_cannot_come_fails() {
        let _sim = Sim::start();
        let (_tx, rx) = flume::unbounded::<()>();
        let _ = blocking::recv(&rx);
    }

    #[test]
    #[should_panic(expected = "pass its limit of 60s")]
    fn the_clock_has_a_limit() {
        let sim = Sim::start().limit(60 * SECOND);
        let (_tx, rx) = flume::unbounded::<()>();
        sim.every(SECOND, || {});
        let _ = blocking::recv(&rx);
    }

    #[test]
    fn an_event_may_wait_itself() {
        let sim = Sim::start();
        let log = Log::default();
        let inner = log.clone();
        sim.at(SECOND, move || {
            blocking::sleep(2 * SECOND);
            inner.add("slept");
        });
        sim.at(2 * SECOND, log.adder("meanwhile"));
        blocking::sleep(SECOND);
        // The sleep of the thread was longer than it wanted, as on a busy
        // machine.
        assert_eq!(sim.elapsed(), 3 * SECOND);
        assert_eq!(
            log.take(),
            [(2 * SECOND, "meanwhile"), (3 * SECOND, "slept")]
        );
    }

    #[test]
    fn tasks_sleep_without_taking_time() {
        let sim = Sim::start();
        let real = Instant::now();
        let log = Log::default();
        sim.block_on(async {
            let slow = log.clone();
            let slow = compio::runtime::spawn(async move {
                sleep(30 * SECOND).await;
                slow.add("slow");
                7
            });
            let fast = log.clone();
            let fast = compio::runtime::spawn(async move {
                sleep(10 * SECOND).await;
                fast.add("fast");
            });
            sleep(20 * SECOND).await;
            log.add("main");
            assert_eq!(slow.await.unwrap(), 7);
            fast.await.unwrap();
        });
        let expected = [
            (10 * SECOND, "fast"),
            (20 * SECOND, "main"),
            (30 * SECOND, "slow"),
        ];
        assert_eq!(log.take(), expected);
        assert_eq!(sim.elapsed(), 30 * SECOND);
        assert!(real.elapsed() < SECOND);
    }

    #[test]
    fn timers_of_the_same_instant_fire_in_the_order_of_their_waits() {
        let sim = Sim::start();
        let log = Log::default();
        sim.block_on(async {
            let mut tasks = Vec::new();
            for name in ["a", "b", "c"] {
                let log = log.clone();
                tasks.push(compio::runtime::spawn(async move {
                    sleep(SECOND).await;
                    log.add(name);
                }));
            }
            for task in tasks {
                task.await.unwrap();
            }
        });
        let names: Vec<_> = log.take().into_iter().map(|(_, name)| name).collect();
        assert_eq!(names, ["a", "b", "c"]);
    }

    #[test]
    fn a_timeout_is_exact() {
        let sim = Sim::start();
        sim.block_on(async {
            let start = crate::now();
            assert_eq!(timeout(SECOND, sleep(2 * SECOND)).await, Err(Elapsed));
            assert_eq!(crate::since(start), SECOND);
            assert_eq!(timeout(SECOND, sleep(SECOND / 2)).await, Ok(()));
            assert_eq!(crate::since(start), SECOND * 3 / 2);
            // What is done at the last instant still counts.
            assert_eq!(timeout(SECOND, sleep(SECOND)).await, Ok(()));
            // An instant that has passed is no wait at all.
            sleep_until(start).await;
            assert_eq!(crate::since(start), SECOND * 5 / 2);
        });
        // The timer of the timeout that was not needed is gone.
        assert!(!sim.has_due());
    }

    #[test]
    fn events_happen_between_tasks() {
        let sim = Sim::start();
        let (tx, rx) = flume::unbounded();
        sim.at(5 * SECOND, move || tx.send("go").unwrap());
        let received = sim.block_on(async { rx.recv_async().await });
        assert_eq!(received, Ok("go"));
        assert_eq!(sim.elapsed(), 5 * SECOND);
    }

    #[test]
    fn a_task_can_wait_for_the_others_at_the_same_instant() {
        let sim = Sim::start();
        let steps = Rc::new(Cell::new(0));
        sim.block_on(async {
            let counter = steps.clone();
            let task = compio::runtime::spawn(async move {
                let (tx, rx) = flume::unbounded();
                for _ in 0..10 {
                    // Each step needs another turn of the event loop.
                    tx.send(()).unwrap();
                    let relay = compio::runtime::spawn({
                        let rx = rx.clone();
                        async move { rx.recv_async().await }
                    });
                    relay.await.unwrap().unwrap();
                    counter.set(counter.get() + 1);
                }
                sleep(SECOND).await;
                counter.set(100);
            });
            settled().await;
            assert_eq!(steps.get(), 10);
            assert_eq!(super::elapsed(), Duration::ZERO);
            task.await.unwrap();
        });
        assert_eq!(steps.get(), 100);
    }

    #[test]
    fn a_blocking_wait_in_a_task_moves_the_clock_for_all() {
        let sim = Sim::start();
        let log = Log::default();
        sim.block_on(async {
            let other = log.clone();
            let task = compio::runtime::spawn(async move {
                sleep(SECOND).await;
                other.add("task");
            });
            settled().await;
            // Like a task that computes for three seconds.
            blocking::sleep(3 * SECOND);
            log.add("main");
            task.await.unwrap();
        });
        // The task was due long ago when it got its turn.
        assert_eq!(log.take(), [(3 * SECOND, "main"), (3 * SECOND, "task")]);
    }

    #[test]
    fn finished_io_comes_before_the_next_timer() {
        use compio::io::{AsyncReadExt, AsyncWriteExt};
        use compio::net::UnixStream;

        let sim = Sim::start();
        sim.block_on(async {
            let (here, there) = std::os::unix::net::UnixStream::pair().unwrap();
            let mut here = UnixStream::from_std(here).unwrap();
            let mut there = UnixStream::from_std(there).unwrap();
            let echo = compio::runtime::spawn(async move {
                loop {
                    let ((), buffer) = there.read_exact(vec![0u8; 1]).await.unwrap();
                    there.write_all(buffer).await.unwrap();
                }
            });
            // Many round trips through the kernel, each within a time that the
            // clock could jump over at once.
            for byte in 0..100u8 {
                let exchange = async {
                    here.write_all(vec![byte]).await.unwrap();
                    here.read_exact(vec![0u8; 1]).await.unwrap().1
                };
                let answer = timeout(MILLI, exchange).await;
                assert_eq!(answer, Ok(vec![byte]), "the clock went ahead of the answer");
            }
            drop(echo);
        });
        assert_eq!(sim.elapsed(), Duration::ZERO);
    }

    #[test]
    fn another_thread_can_wake_the_event_loop() {
        let sim = Sim::start();
        let (tx, rx) = flume::unbounded();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(20 * MILLI);
            tx.send(5).unwrap();
        });
        // Nothing is due, so the loop waits for real.
        assert_eq!(sim.block_on(rx.recv_async()), Ok(5));
        assert_eq!(sim.elapsed(), Duration::ZERO);
        sender.join().unwrap();
    }

    #[test]
    fn the_simulation_of_a_task_that_never_ends_can_be_left() {
        let sim = Sim::start();
        let dropped = Rc::new(Cell::new(false));
        struct OnDrop(Rc<Cell<bool>>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        let guard = OnDrop(dropped.clone());
        sim.block_on(async {
            compio::runtime::spawn(async move {
                let _guard = guard;
                loop {
                    sleep(SECOND).await;
                }
            })
            .detach();
            sleep(10 * SECOND).await;
        });
        assert!(dropped.get(), "tasks end with their event loop");
        assert_eq!(sim.elapsed(), 10 * SECOND);
        assert!(!sim.has_due(), "and take their timers along");
    }
}
