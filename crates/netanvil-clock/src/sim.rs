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
//! # Several threads in one
//!
//! What would be a thread of its own can run on the thread of the simulation
//! instead. [`thread::spawn_owned`](crate::thread::spawn_owned) and
//! [`thread::spawn_event_loop`](crate::thread::spawn_event_loop), called on a
//! simulated thread, start no thread of the system. They start an *actor*: a
//! task of the calling thread that stands for the thread which it would have
//! been. So the timer thread, the workers and the coordinator of a test can
//! all be on one clock, and nothing that they do depends on the machine.
//!
//! There are two kinds of actors, as there are two kinds of threads:
//!
//! - **A loop that owns its thread** (`spawn_owned`) waits through
//!   [`owned`](crate::owned). Its future is all there is of it. It has no event
//!   loop, as on a thread of the system: `compio::runtime::spawn` panics there.
//! - **A thread with an event loop** (`spawn_event_loop`) gets an event loop of
//!   compio from the simulation, with its future as the root task. The tasks
//!   that it spawns are its own, and end with it.
//!
//! The thread of the simulation itself is *the root*: the test, and the events
//! that it has scheduled. Actors run only while the root waits: in a blocking
//! wait, in [`Sim::advance`], in [`JoinHandle::join`](crate::thread::JoinHandle::join)
//! and in [`Sim::block_on`]. The future of `block_on` is one more actor, with
//! an event loop, for as long as it runs.
//!
//! ```
//! use std::time::Duration;
//! use netanvil_clock::{blocking, owned, sim::Sim, thread};
//!
//! let sim = Sim::start();
//! let (tx, rx) = flume::unbounded();
//! let (done, results) = flume::unbounded();
//! // A loop that owns its thread, as the timer thread does.
//! let counter = thread::spawn_owned(
//!     "counter".into(),
//!     move || async move {
//!         let mut sum = 0;
//!         while let Ok(n) = owned::recv(&rx).await {
//!             sum += n;
//!         }
//!         sum
//!     },
//!     move |sum: std::thread::Result<u32>| done.send(sum.unwrap()).unwrap(),
//! )
//! .unwrap();
//! sim.at(Duration::from_secs(1), move || tx.send(2).unwrap());
//! // The thread of the test waits, so the others run.
//! assert_eq!(blocking::recv(&results), Ok(2));
//! assert!(counter.is_finished());
//! ```
//!
//! ## Turns
//!
//! One thing runs at a time. A *turn* lets an actor run one task until that
//! waits: a loop that owns its thread until its next wait, an event loop for
//! one poll of one task. Turns go round the actors that have something to run
//! in the order in which the actors were started, and the round goes on where
//! it was when the clock has moved. So the order is the same in every run.
//!
//! When no actor has anything to run, what the kernel has finished is looked
//! for (see below), and then the clock jumps to the one thing that is due
//! next: an event happens, or a task whose wait ends is woken. Whoever has
//! something to run after that takes turns before the next thing happens,
//! also if that is due at the same instant. Things of one instant happen in
//! the order in which they were scheduled, and tasks are woken in the order
//! in which they began to wait. Events are nobody's turn. They run on the
//! root, and may wait like the test itself.
//!
//! The simulation gives a turn to an actor when it knows that the actor has
//! something to run: the clock has woken one of its tasks, its root task or
//! its loop was woken, or its last turn left tasks waiting to run. A task that
//! is not a root and that another actor or an event wakes directly, by a
//! message or a waker, is not seen. Such tasks are looked for when nobody else
//! has anything to run, and after every 64 turns, so they still run at the
//! instant at which they were woken, but after the others.
//!
//! ## An actor that computes
//!
//! A blocking sleep *in a turn* ([`blocking::sleep`](crate::blocking::sleep))
//! cannot let the others run: it is in the middle of a task. It means that
//! this thread computes for so long. From then on the actor is *ahead*: its
//! own clock ([`now`](crate::now)) shows the time at which it is done, and it
//! gets no other turn before the clock of the simulation is there. A thread
//! that ends while it is ahead has ended when the clock is there. That is how
//! a test says that a thread is stuck, or what a piece of work costs.
//!
//! The turn itself goes on right after the sleep, before the others have had
//! the time in between. What they send in that time, the actor finds in its
//! next turn, where a thread would find it as soon as it has computed, and
//! what it sends itself, the others see too early. A task that can wait says
//! [`catch_up`](crate::catch_up) after it has computed: then the clock is
//! where the task is, and both are exact.
//!
//! ```
//! use std::time::Duration;
//! use netanvil_clock::{blocking, catch_up, owned, sim, thread};
//!
//! let simulation = sim::Sim::start();
//! let second = Duration::from_secs(1);
//! let (tx, rx) = flume::unbounded();
//! let (done, results) = flume::unbounded();
//! thread::spawn_owned(
//!     "slow".into(),
//!     move || async move {
//!         while let Ok(sent) = owned::recv(&rx).await {
//!             // Every message takes this thread three seconds.
//!             blocking::sleep(3 * second);
//!             catch_up().await;
//!             let _ = done.send((sent, sim::elapsed()));
//!         }
//!     },
//!     |ended: std::thread::Result<()>| ended.unwrap(),
//! )
//! .unwrap();
//! simulation.every(second, move || drop(tx.send(sim::elapsed())));
//! simulation.advance(10 * second);
//! // A message comes in every second, and one goes out every three.
//! let times = |(sent, done): (Duration, Duration)| (sent.as_secs(), done.as_secs());
//! let results: Vec<_> = results.try_iter().map(times).collect();
//! assert_eq!(results, [(1, 4), (2, 7), (3, 10)]);
//! ```
//!
//! An actor that is the only one needs no approximation. While it computes,
//! nobody else could act, so the clock moves at once, and what is scheduled
//! until then happens on the way, each thing at its instant. The clock does
//! not pass the end of the wait of the root, and it stops where an event
//! starts another actor: from there on the actor is ahead, as among others.
//!
//! [`Sim::read_cost`] makes every look at the clock a short sleep of this
//! kind, for code that gives up after some time and would otherwise never see
//! time pass.
//!
//! # A test that would not end
//!
//! A simulation ends a test that cannot go on, with a panic of the root that
//! says why:
//!
//! - Nothing is scheduled, no task can run, and nobody does I/O: the thread
//!   would wait forever.
//! - The clock would pass its limit ([`Sim::limit`], an hour by default):
//!   something repeats without an end, or waits for what never comes.
//! - Tasks take turns without the clock moving ([`Sim::turns`]): one polls the
//!   clock instead of waiting for it, or they keep waking each other.
//! - A task never waits ([`Sim::looks`], [`Sim::turn_cost`]): it sleeps or
//!   looks at the clock again and again in one turn, while nothing else can
//!   run. A thread of the system that has more to do than it has time for
//!   does that, and keeps one CPU busy. Here it has to let the clock
//!   [catch up](crate::catch_up).
//! - Nothing has happened for a while by the real clock ([`Sim::patience`]),
//!   while the event loop of [`Sim::block_on`] waits for the kernel or for
//!   another thread.
//!
//! A panic ends what a panic ends on threads. That of a task belongs to
//! whoever waits for the task, as in any event loop of compio, and is lost if
//! nobody does. That of the future of an actor ends the actor, and `exited`
//! is told. A panic of `exited` itself, of an event, or of the future of
//! `block_on` is a panic of the root, where it waits. When the root panics or
//! the [`Sim`] is dropped, the actors that are left end without being told,
//! as the threads of a process that exits, and what they own is dropped.
//!
//! # What it cannot do
//!
//! - Only this thread is on the clock. Another thread has the real one, and
//!   what it sends arrives at whatever instant the clock has reached. A
//!   [`JoinHandle`](crate::thread::JoinHandle) of an actor can only be joined
//!   by the root.
//! - Only the event loop of [`Sim::block_on`] is asked for what the kernel has
//!   finished. An actor that was started as a thread gets no I/O done, and has
//!   no pool of threads: `compio::runtime::spawn_blocking` panics there. The
//!   engine in a simulation needs executors that wait for the clock and for
//!   each other, not for sockets.
//! - The clock does not wait for sockets either: when no task can run, it
//!   jumps, also if an answer is on its way. What has arrived already is seen
//!   before the clock moves. So a test should not depend on both.
//! - A task cannot wait like a thread. [`blocking::recv`](crate::blocking::recv)
//!   and the like take what is there and panic otherwise, [`Sim::advance`] and
//!   `join` panic, and code that starts threads and waits for them, like the
//!   engine, has to run on the root.
//! - A timer of compio itself (`compio::time`) still takes its real time in
//!   `block_on`, and never ends in an actor that was started as a thread.
//! - An event that waits while the only actor computes keeps that actor: it
//!   goes on when the wait of the event has ended, however short its own time
//!   was.
//! - A task that computes without ever looking at the clock keeps the thread,
//!   as it would keep its own.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::Future;
use std::marker::PhantomData;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use compio::runtime::Runtime;
use flume::{Receiver, RecvError, RecvTimeoutError, TryRecvError};

use crate::blocking::Either;

/// How far the clock may go unless the test says otherwise. A test that waits
/// for something that never comes fails here instead of running forever.
pub const DEFAULT_LIMIT: Duration = Duration::from_secs(3600);

/// How many turns tasks may take without the clock moving, unless the test
/// says otherwise. More than that is taken for a loop that polls the clock
/// instead of waiting for it, which would never end.
pub const DEFAULT_TURNS: u32 = 1_000_000;

/// How many times a task may sleep in one turn, or look at a clock that stands
/// still for it, unless the test says otherwise. A thread of a simulation that
/// does not wait keeps everything else from running, so one that does this
/// more often is taken for a loop that would never end.
pub const DEFAULT_LOOKS: u32 = 1_000_000;

/// How long a task may spend in one turn on looking at the clock, where that
/// takes time ([`Sim::read_cost`]), unless the test says otherwise. Code that
/// gives up after some time is done long before. Code that has more to do than
/// it has time for, and so never waits, would keep everything else from
/// running forever.
pub const DEFAULT_TURN_COST: Duration = Duration::from_secs(5);

/// How long a simulation waits for the world outside (I/O, another thread)
/// while nothing else happens, by the real clock, unless the test says
/// otherwise. A test that waits for what never comes fails then instead of
/// keeping its thread forever.
pub const DEFAULT_PATIENCE: Duration = Duration::from_secs(60);

/// For how long at a time the thread waits for the world outside. After that it
/// looks at what another thread may have woken.
const OUTSIDE_WAIT: Duration = Duration::from_millis(20);

/// Turns to take before the simulation looks for what it may not have seen:
/// finished I/O, and tasks that were woken without it knowing.
const TURNS_PER_LOOK: u32 = 64;

static NEXT_SIM: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// Whether this thread is in a simulation. All that a thread which is not
    /// pays for the feature is reading this.
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static CURRENT: RefCell<Option<Rc<State>>> = const { RefCell::new(None) };
    /// The clock that this thread takes the time from, see [`follow`].
    static FOLLOWED: Cell<Option<fn() -> Instant>> = const { Cell::new(None) };
}

/// The instant and the number of what is due. The number keeps things of the
/// same instant in the order in which they were scheduled.
type Key = (Instant, u64);

enum Due {
    /// A task waits for this instant. Its actor has something to run then.
    Wake(Waker, Option<Rc<Actor>>),
    /// The test wants this to happen.
    Event(Box<dyn FnOnce()>),
    /// The same, and again after every interval.
    Repeat(Duration, Box<dyn FnMut()>),
}

struct State {
    /// Which simulation this is, for the handles of its actors.
    id: u64,
    started: Instant,
    now: Cell<Instant>,
    limit: Cell<Duration>,
    /// What every look at the clock adds to it.
    read_cost: Cell<Duration>,
    due: RefCell<BTreeMap<Key, Due>>,
    next_number: Cell<u64>,
    /// What would be threads, in the order in which they were started.
    actors: RefCell<Vec<Rc<Actor>>>,
    /// Whose turn it is. Nobody's at the root: in the code of the test, in an
    /// event, in a wait of the thread itself.
    current: RefCell<Option<Rc<Actor>>>,
    /// The place of the actor that is looked at first for the next turn.
    next_turn: Cell<usize>,
    /// How many actors are known to have something to run.
    ready: Cell<usize>,
    /// Counts what has run and may have woken a task without the simulation
    /// seeing it: turns, events, the code of the test between its waits.
    activity: Cell<u64>,
    /// What the wakers of roots tell, from any thread, and how much of it has
    /// been looked at.
    wakes: Arc<Wakes>,
    seen_wakes: Cell<u64>,
    /// Nobody computes after this instant.
    busy_until: Cell<Instant>,
    /// How often an event loop was asked whether it has something to run.
    asked: Cell<u64>,
    /// Until when the thread of the simulation waits, if its wait has an end.
    root_deadline: Cell<Option<Instant>>,
    /// What the test has failed with in the turn of an actor: the panic of an
    /// event, the limit of the clock, a turn without an end. The thread of the
    /// simulation goes on with it when the turn is left.
    failed: RefCell<Option<Box<dyn Any + Send>>>,
    /// How many times a task may sleep or look at a clock that stands still in
    /// one turn, and how long it may spend on looks that take time.
    most_looks: Cell<u32>,
    most_turn_cost: Cell<Duration>,
    /// How long the thread may wait for the world outside, by the real clock.
    patience: Cell<Duration>,
    /// Since when, by the real clock, nothing has happened but that.
    waits_since: Cell<Option<Instant>>,
    /// Turns since the clock has moved, their limit, and who had the last one.
    turns: Cell<u32>,
    most_turns: Cell<u32>,
    last_name: RefCell<Option<Rc<str>>>,
}

/// What would be a thread.
struct Actor {
    name: Rc<str>,
    kind: Kind,
    /// It computes until then: its own clock is there already, and it gets no
    /// turn before the clock of the simulation is.
    busy_until: Cell<Instant>,
    /// It is known to have something to run.
    ready: Cell<bool>,
    /// Set by the waker of its root, from any thread.
    woken: Arc<AtomicBool>,
    /// What [`State::activity`] was when its event loop was last seen with
    /// nothing to run. Nothing that the simulation does not see can have
    /// woken a task of it while that is still the count.
    idle_at: Cell<u64>,
    /// It is in the middle of a turn. The others can get turns meanwhile, if
    /// an event waits while this one computes, but not this one again.
    running: Cell<bool>,
    /// How many times it has slept in this turn, or looked at a clock that
    /// stands still for it, and how long it has spent on looks that take time.
    looks: Cell<u32>,
    turn_cost: Cell<Duration>,
    /// Its future has ended while it was ahead of the clock. This tells so when
    /// the clock is there.
    end: RefCell<Option<Told>>,
    ended: Cell<bool>,
    life: Arc<Life>,
}

/// An event loop that was never seen with nothing to run.
const NEVER: u64 = u64::MAX;

/// What the turn of an actor is left with when the test has failed in it. The
/// cause is kept in [`State::failed`].
const TEST_FAILED: &str = "the test has failed while this thread of its simulation was computing";

enum Kind {
    /// A loop that owns its thread: one future, and no event loop. Gone while
    /// it is polled, and when the actor has ended.
    Owned(RefCell<Option<Owned>>),
    /// An event loop with its tasks.
    Loop(EventLoop),
}

struct Owned {
    poll: PollOwned,
    waker: Waker,
}

/// Polls the future of a loop that owns its thread. When that has ended,
/// returns what tells its outcome to whoever started the actor.
type PollOwned = Box<dyn FnMut(&mut Context<'_>) -> Option<Told>>;

/// Looks whether the root task of an event loop has ended. If so, returns what
/// tells its outcome to whoever started the actor.
type RootEnded = Box<dyn FnMut() -> Option<Told>>;

struct EventLoop {
    /// Gone when the actor has ended.
    runtime: RefCell<Option<Runtime>>,
    /// What it is asked for finished I/O with, if it is.
    io: Option<IoLook>,
    marker: Rc<Marker>,
    /// Gone when the actor has ended, and for the event loop of
    /// [`Sim::block_on`], whose future is not a task.
    root: RefCell<Option<RootEnded>>,
}

/// Tells whoever started an actor how it ended.
type Told = Box<dyn FnOnce()>;

/// What the handle of an actor sees of it, from any thread.
struct Life {
    sim: u64,
    state: AtomicU8,
}

const RUNNING: u8 = 0;
const ENDED: u8 = 1;
/// The simulation ended first.
const GONE: u8 = 2;

/// What a wait at the root found when it looked.
enum Check<R> {
    /// What it waited for.
    Done(R),
    /// Nothing yet, but it has more to do at this instant.
    Again,
    Idle,
}

/// The simulation of this thread. None also while the thread ends with a
/// simulation that was never dropped: what the thread still owns gets the real
/// clock then.
fn current() -> Option<Rc<State>> {
    if !ACTIVE.get() {
        return None;
    }
    let current = CURRENT.try_with(|state| state.borrow().clone());
    current.ok().flatten()
}

fn expect_current() -> Rc<State> {
    current().expect("this thread is not on a simulated clock")
}

/// The turn of an actor, until this is dropped.
struct Turn<'a> {
    state: &'a State,
    actor: &'a Actor,
    before: Option<Rc<Actor>>,
}

impl<'a> Turn<'a> {
    fn of(state: &'a State, actor: &'a Rc<Actor>) -> Self {
        actor.running.set(true);
        actor.looks.set(0);
        actor.turn_cost.set(Duration::ZERO);
        let before = state.current.replace(Some(actor.clone()));
        Self {
            state,
            actor,
            before,
        }
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.actor.running.set(false);
        self.state.current.replace(self.before.take());
    }
}

/// A wait of the thread of the simulation, until this is dropped.
struct RootWait<'a> {
    state: &'a State,
    /// The end of the wait within which this one is, if an event waits.
    outer: Option<Instant>,
}

impl Drop for RootWait<'_> {
    fn drop(&mut self) {
        self.state.root_deadline.set(self.outer);
    }
}

/// Nobody's turn, in the middle of the turn of an actor, until this is
/// dropped.
struct AtRoot<'a> {
    state: &'a State,
    actor: Option<Rc<Actor>>,
}

impl<'a> AtRoot<'a> {
    fn new(state: &'a State) -> Self {
        let actor = state.current.replace(None);
        Self { state, actor }
    }
}

impl Drop for AtRoot<'_> {
    fn drop(&mut self) {
        self.state.current.replace(self.actor.take());
    }
}

impl Actor {
    fn event_loop(&self) -> Option<&EventLoop> {
        match &self.kind {
            Kind::Loop(event_loop) => Some(event_loop),
            Kind::Owned(_) => None,
        }
    }

    fn has_io(&self) -> bool {
        self.event_loop()
            .is_some_and(|event_loop| event_loop.io.is_some())
    }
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
        self.turns.set(0);
    }

    fn in_turn(&self) -> bool {
        self.current.borrow().is_some()
    }

    /// The time for whoever asks: an actor that computes is ahead.
    fn local_now(&self) -> Instant {
        let now = self.now.get();
        match &*self.current.borrow() {
            Some(actor) => now.max(actor.busy_until.get()),
            None => now,
        }
    }

    /// A task has slept, or looked at the clock, and the others still wait for
    /// its turn to end. `cost` is what a look has taken.
    fn count_look(&self, actor: &Actor, cost: Duration) {
        let never_ends = if cost.is_zero() {
            let looks = actor.looks.get() + 1;
            actor.looks.set(looks);
            looks > self.most_looks.get()
        } else {
            let spent = actor.turn_cost.get() + cost;
            actor.turn_cost.set(spent);
            spent > self.most_turn_cost.get()
        };
        if !never_ends {
            return;
        }
        let (looks, spent) = (
            actor.looks.replace(0),
            actor.turn_cost.replace(Duration::ZERO),
        );
        let ahead = actor
            .busy_until
            .get()
            .saturating_duration_since(self.now.get());
        let name = &*actor.name;
        let what = match cost.is_zero() {
            true => format!(
                "has slept, or looked at a clock that stands still for it, {} times",
                looks - 1
            ),
            false => format!(
                "has spent {:?} on looking at the clock, at {cost:?} a look (`Sim::read_cost`),",
                spent - cost
            ),
        };
        // Panicking here puts the message where the test shows what went wrong.
        let found = catch_unwind(|| {
            panic!(
                "`{name}` {what} without waiting for anything, and is {ahead:?} ahead of the \
                 clock. In a simulation nothing else can run meanwhile, so the test would \
                 never end. It polls the clock instead of waiting for it, or it has more to do \
                 than it has time for. Let it wait, for example with `catch_up`, or allow more \
                 with `Sim::looks` or `Sim::turn_cost`"
            )
        });
        self.fail_the_test(found.expect_err("it has panicked"));
    }

    /// Leave the turn of an actor with a failure that is not its own: the
    /// thread of the simulation goes on with `panic` where it waits.
    fn fail_the_test(&self, panic: Box<dyn Any + Send>) -> ! {
        let mut failed = self.failed.borrow_mut();
        // The first one is the cause.
        if failed.is_none() {
            *failed = Some(panic);
        }
        drop(failed);
        // Unwinding without a message: the panic that is kept has given its own.
        resume_unwind(Box::new(TEST_FAILED));
    }

    /// What the code that is tested sees.
    fn read(&self) -> Instant {
        let cost = self.read_cost.get();
        if let Some(actor) = &*self.current.borrow() {
            self.count_look(actor, cost);
        }
        let now = self.local_now();
        // What is due meanwhile happens at the next wait, as for a thread that
        // is busy.
        if !cost.is_zero() && !self.keep_busy(cost, false) {
            self.set(now + cost);
        }
        now
    }

    /// In a turn: the actor computes for this long from now on. Not in a turn:
    /// false.
    ///
    /// With other actors, the clock of this one is ahead of theirs from now on,
    /// and it gets no turn until they are there. What they do meanwhile, and
    /// what is scheduled, it only sees in its next turn, where a thread would
    /// see it as soon as it looks: an approximation. An actor that is alone
    /// needs none: see [`State::pass_time_alone`].
    fn keep_busy(&self, duration: Duration, with_events: bool) -> bool {
        let Some(actor) = self.current.borrow().clone() else {
            return false;
        };
        if with_events {
            // A sleep. A look at the clock is counted where it is made.
            self.count_look(&actor, Duration::ZERO);
        }
        let from = self.now.get().max(actor.busy_until.get());
        // Forever is past the limit of the clock, where the simulation ends.
        let forever = self.started + self.limit.get() + Duration::from_secs(1);
        let until = from.checked_add(duration).unwrap_or(forever).max(from);
        actor.busy_until.set(until);
        self.busy_until.set(self.busy_until.get().max(until));
        self.pass_time_alone(until, with_events);
        true
    }

    /// The actor whose turn it is computes until `until`. If it is the only
    /// actor, nobody could act meanwhile, so the clock moves at once, and with
    /// `with_events`, what is scheduled until then happens on the way, each
    /// thing at its instant: the actor sees it right after, as a thread does.
    ///
    /// The clock does not pass the end of the wait of the thread of the
    /// simulation, which goes on then. From there on, and from the instant at
    /// which an event starts another actor, this one is only ahead.
    fn pass_time_alone(&self, until: Instant, with_events: bool) {
        let alone = || self.actors.borrow().len() == 1;
        // After the test has failed, the turn is only left.
        if !alone() || self.failed.borrow().is_some() {
            return;
        }
        let end = match self.root_deadline.get() {
            Some(deadline) => until.min(deadline),
            None => until,
        };
        // What happens is nobody's turn. If it waits, this actor gets no other
        // turn meanwhile: it computes.
        let _root = AtRoot::new(self);
        let passed = catch_unwind(AssertUnwindSafe(|| {
            while with_events && alone() && self.step(Some(end)) {}
            if alone() {
                self.set(end);
            }
        }));
        if let Err(panic) = passed {
            // An event has failed, or the clock is at its limit. That is the
            // failure of the test, not of the actor.
            self.fail_the_test(panic);
        }
    }

    /// Go on, on the thread of the simulation, with what the test has failed
    /// with during a turn.
    fn raise_failure(&self) {
        let failed = self.failed.borrow_mut().take();
        if let Some(panic) = failed {
            resume_unwind(panic);
        }
    }

    /// When the next thing is due.
    fn next_due(&self) -> Option<Instant> {
        self.due.borrow().keys().next().map(|(at, _)| *at)
    }

    /// When the first of the actors that compute is free again.
    fn next_free(&self) -> Option<Instant> {
        let now = self.now.get();
        if self.busy_until.get() <= now {
            return None;
        }
        let actors = self.actors.borrow();
        let busy = actors.iter().map(|actor| actor.busy_until.get());
        busy.filter(|until| *until > now).min()
    }

    /// Something has run that may have woken tasks of any event loop.
    fn something_ran(&self) {
        self.activity.set(self.activity.get() + 1);
    }

    fn set_ready(&self, actor: &Actor, ready: bool) {
        if actor.ready.replace(ready) != ready {
            let count = self.ready.get();
            self.ready.set(if ready { count + 1 } else { count - 1 });
        }
    }

    /// Take in what the wakers of roots have told since the last look.
    fn see_wakes(&self) {
        let count = self.wakes.count.load(Ordering::Acquire);
        if self.seen_wakes.replace(count) == count {
            return;
        }
        for actor in self.actors.borrow().iter() {
            if actor.woken.swap(false, Ordering::AcqRel) {
                self.set_ready(actor, true);
            }
        }
    }

    /// Move the clock to the next thing that is due until `end`, and let it
    /// happen. Whether there was one.
    fn step(&self, end: Option<Instant>) -> bool {
        let within = |at: Instant| end.is_none_or(|end| at <= end);
        let free = self.next_free().filter(|at| within(*at));
        let next = {
            let mut due = self.due.borrow_mut();
            match due.first_entry() {
                Some(entry)
                    if within(entry.key().0) && free.is_none_or(|free| entry.key().0 <= free) =>
                {
                    Some(entry.remove_entry())
                }
                _ => None,
            }
        };
        let Some(((at, _), due)) = next else {
            // An actor has computed for long enough, and can go on.
            return free.is_some_and(|free| {
                self.set(free);
                true
            });
        };
        self.set(at);
        // Nothing is borrowed here: what happens may schedule, and may wait.
        match due {
            Due::Wake(waker, actor) => {
                waker.wake();
                if let Some(actor) = actor.filter(|actor| !actor.ended.get()) {
                    self.set_ready(&actor, true);
                }
            }
            Due::Event(event) => event(),
            Due::Repeat(interval, mut event) => {
                event();
                self.schedule(at + interval, Due::Repeat(interval, event));
            }
        }
        // A waker is somebody's code as well.
        self.something_ran();
        true
    }

    fn add_actor(&self, name: &str, kind: Kind) -> Rc<Actor> {
        let actor = Rc::new(Actor {
            name: name.into(),
            kind,
            busy_until: Cell::new(self.now.get()),
            ready: Cell::new(false),
            woken: Arc::default(),
            idle_at: Cell::new(NEVER),
            running: Cell::new(false),
            looks: Cell::new(0),
            turn_cost: Cell::new(Duration::ZERO),
            end: RefCell::new(None),
            ended: Cell::new(false),
            life: Arc::new(Life {
                sim: self.id,
                state: AtomicU8::new(RUNNING),
            }),
        });
        self.actors.borrow_mut().push(actor.clone());
        actor
    }

    /// The actor has ended: its tasks end with its event loop, as those of a
    /// thread.
    fn end_actor(&self, actor: &Rc<Actor>, how: u8) {
        if actor.ended.replace(true) {
            return;
        }
        self.set_ready(actor, false);
        self.actors
            .borrow_mut()
            .retain(|other| !Rc::ptr_eq(other, actor));
        drop(actor.end.borrow_mut().take());
        // What the tasks own is dropped here, and may look at the clock.
        match &actor.kind {
            Kind::Owned(root) => drop(root.borrow_mut().take()),
            Kind::Loop(event_loop) => {
                drop(event_loop.root.borrow_mut().take());
                drop(event_loop.marker.task.borrow_mut().take());
                if let Some(look) = &event_loop.io {
                    drop(look.unfinished.borrow_mut().take());
                }
                let runtime = event_loop.runtime.borrow_mut().take();
                drop(runtime);
            }
        }
        self.something_ran();
        let _ =
            actor
                .life
                .state
                .compare_exchange(RUNNING, how, Ordering::AcqRel, Ordering::Acquire);
    }

    /// Let the actor run one task. With `ask`, it is not known to have one: find
    /// that out. Whether it had one, or has more.
    fn turn(&self, actor: &Rc<Actor>, ask: bool) -> bool {
        self.set_ready(actor, false);
        let end = actor.end.borrow_mut().take();
        if let Some(tell) = end {
            self.end_actor(actor, ENDED);
            tell();
            return true;
        }
        let (ran, more, ended) = match &actor.kind {
            Kind::Owned(root) => {
                let Some(mut owned) = root.borrow_mut().take() else {
                    return false;
                };
                let ended = {
                    let _turn = Turn::of(self, actor);
                    (owned.poll)(&mut Context::from_waker(&owned.waker))
                };
                if ended.is_none() && !actor.ended.get() {
                    *root.borrow_mut() = Some(owned);
                }
                (true, false, ended)
            }
            Kind::Loop(event_loop) => {
                let Some(runtime) = event_loop.runtime.borrow().clone() else {
                    return false;
                };
                let marker = &event_loop.marker;
                if ask {
                    marker.queue(&runtime);
                }
                marker.had_turn.set(false);
                let more = {
                    let _turn = Turn::of(self, actor);
                    runtime.enter(|| runtime.run())
                };
                drop(runtime);
                // Without the marker in its queue, nothing tells whether there
                // was a task: there was one as far as anybody knows.
                let ran = !marker.had_turn.get();
                let ended = match &mut *event_loop.root.borrow_mut() {
                    Some(root) if ran => root(),
                    _ => None,
                };
                (ran, more, ended)
            }
        };
        if self.failed.borrow().is_some() {
            if ended.is_some() {
                // The failure of the test has ended it. Nobody is told that it
                // has failed.
                self.end_actor(actor, GONE);
            }
            self.raise_failure();
        }
        if ran {
            *self.last_name.borrow_mut() = Some(actor.name.clone());
            self.something_ran();
        }
        if let Some(tell) = ended {
            if actor.busy_until.get() > self.now.get() {
                // A thread that computes ends when it has computed. Its next
                // turn, when the clock is there, is its end.
                *actor.end.borrow_mut() = Some(tell);
                self.set_ready(actor, true);
                return true;
            }
            self.end_actor(actor, ENDED);
            tell();
            return true;
        }
        if more {
            self.set_ready(actor, true);
        } else {
            // Its queue is empty, and nothing has run since.
            actor.idle_at.set(self.activity.get());
        }
        ran || more
    }

    /// Whether the actor can have a turn now: it does not compute, and is not
    /// in the middle of one.
    fn can_run(&self, actor: &Actor) -> bool {
        !actor.running.get() && actor.busy_until.get() <= self.now.get()
    }

    /// The first actor from the place whose turn it is that can run and is
    /// `wanted`, with its place.
    fn next_actor(&self, wanted: impl Fn(&Actor) -> bool) -> Option<(usize, Rc<Actor>)> {
        let actors = self.actors.borrow();
        let count = actors.len();
        let first = self.next_turn.get();
        let mut places = (0..count).map(|offset| (first + offset) % count);
        let place =
            places.find(|place| self.can_run(&actors[*place]) && wanted(&actors[*place]))?;
        Some((place, actors[place].clone()))
    }

    fn turn_at(&self, place: usize, actor: &Rc<Actor>, ask: bool) -> bool {
        let went = self.turn(actor, ask);
        if went {
            // The place of an actor that has ended is that of the next one.
            let ended = actor.ended.get();
            self.next_turn.set(if ended { place } else { place + 1 });
        }
        went
    }

    /// The turn of the next actor that is known to have something to run.
    /// False if there is none.
    fn turn_of_the_ready(&self) -> bool {
        while self.ready.get() > 0 {
            // Those that compute have to wait.
            let Some((place, actor)) = self.next_actor(|actor| actor.ready.get()) else {
                return false;
            };
            // One that was woken for nothing has nothing to run after all.
            if self.turn_at(place, &actor, false) {
                return true;
            }
        }
        false
    }

    /// Ask the event loops whose tasks may have been woken without the
    /// simulation seeing it, in the order of the turns, until one has
    /// something to run. False if none has.
    fn ask_the_others(&self) -> bool {
        let unseen = |actor: &Actor| {
            let asked = actor.event_loop().is_some() && !actor.ready.get();
            asked && actor.idle_at.get() != self.activity.get()
        };
        while let Some((place, actor)) = self.next_actor(unseen) {
            self.asked.set(self.asked.get() + 1);
            if self.turn_at(place, &actor, true) {
                return true;
            }
        }
        false
    }

    /// The actors whose event loops do I/O.
    fn actors_with_io(&self) -> Vec<Rc<Actor>> {
        let actors = self.actors.borrow();
        let with_io = actors.iter().filter(|actor| actor.has_io());
        with_io.cloned().collect()
    }

    /// The event loops that do I/O.
    fn io_runtimes(&self) -> Vec<Runtime> {
        let event_loops = self.actors_with_io();
        let event_loops = event_loops.iter().filter_map(|actor| actor.event_loop());
        event_loops
            .filter_map(|event_loop| event_loop.runtime.borrow().clone())
            .collect()
    }

    /// What the kernel has finished has woken tasks that nobody has seen.
    fn io_was_looked_for(&self) {
        for actor in self.actors.borrow().iter().filter(|actor| actor.has_io()) {
            actor.idle_at.set(NEVER);
        }
    }

    /// Look for finished I/O without waiting. False if no actor does any.
    fn look_for_io(&self) -> bool {
        // Most simulations have no event loop, or one.
        if !self.actors.borrow().iter().any(|actor| actor.has_io()) {
            return false;
        }
        for actor in self.actors_with_io() {
            let Some(event_loop) = actor.event_loop() else {
                continue;
            };
            let runtime = event_loop.runtime.borrow().clone();
            if let (Some(runtime), Some(look)) = (runtime, &event_loop.io) {
                look.look(&runtime);
            }
        }
        self.io_was_looked_for();
        true
    }

    /// Nothing is due and no task can run: only the world outside (I/O, another
    /// thread) can go on from here.
    fn wait_for_outside(&self) {
        let runtimes = self.io_runtimes();
        if runtimes.is_empty() {
            let event_loops = self
                .actors
                .borrow()
                .iter()
                .any(|a| a.event_loop().is_some());
            // The only thing that an event loop can still be waiting for.
            let hint = match event_loops {
                true => {
                    ". A thread that was started on a simulated clock gets no I/O done, and \
                     no timer of compio: only the event loop of `Sim::block_on` does"
                }
                false => "",
            };
            panic!(
                "the thread would wait forever: nothing is there to wait for, nothing is \
                 scheduled, and no task can run{hint}"
            );
        }
        let since = self.waits_since.get().unwrap_or_else(Instant::now);
        self.waits_since.set(Some(since));
        let patience = self.patience.get();
        let left = patience.saturating_sub(since.elapsed());
        assert!(
            !left.is_zero(),
            "nothing has happened for {patience:?} by the real clock: the test waits for I/O or \
             for another thread, and that does not come (or the test needs `Sim::patience`)"
        );
        match runtimes.as_slice() {
            [only] => only.poll_with(Some(left.min(OUTSIDE_WAIT))),
            several => {
                for runtime in several {
                    runtime.poll_with(Some(Duration::from_millis(1)));
                }
            }
        }
        // Another thread may have woken any task.
        self.something_ran();
        self.io_was_looked_for();
    }

    fn count_turn(&self) {
        let turns = self.turns.get() + 1;
        self.turns.set(turns);
        if turns > self.most_turns.get() {
            let name = self.last_name.borrow().clone();
            panic!(
                "the simulated clock does not move: {} turns at {:?} after its start, the \
                 last one by `{}`. Something polls the clock instead of waiting for it, or \
                 tasks keep waking each other (or the test needs `Sim::turns`)",
                turns - 1,
                self.now.get().saturating_duration_since(self.started),
                name.as_deref().unwrap_or("an event"),
            );
        }
    }

    /// A wait of the thread of the simulation itself: let the actors take turns
    /// and the clock move until `check` finds what it waits for, or until
    /// `deadline`, which is `None` then.
    ///
    /// The deadline ends the wait only when nothing else is due at that instant
    /// and no task can run.
    fn run_world<R>(
        &self,
        deadline: Option<Instant>,
        mut check: impl FnMut() -> Check<R>,
    ) -> Option<R> {
        assert!(
            !self.in_turn(),
            "a task of a simulation cannot wait like the thread itself"
        );
        // The code of the test has run since the last wait.
        self.something_ran();
        let _waits = RootWait {
            state: self,
            outer: self.root_deadline.replace(deadline),
        };
        let mut looked = false;
        let mut turns_since_look = 0;
        loop {
            let again = match check() {
                Check::Done(found) => return Some(found),
                Check::Again => {
                    self.something_ran();
                    true
                }
                Check::Idle => false,
            };
            self.see_wakes();
            let went = if turns_since_look >= TURNS_PER_LOOK {
                // Tasks that keep each other busy must not keep out I/O, nor
                // those that were woken unseen.
                turns_since_look = 0;
                self.look_for_io();
                self.ask_the_others() || self.turn_of_the_ready()
            } else {
                self.turn_of_the_ready() || self.ask_the_others()
            };
            if went || again {
                self.count_turn();
                self.waits_since.set(None);
                looked = false;
                turns_since_look += 1;
                continue;
            }
            turns_since_look = 0;
            // No task can run. First, what the world outside has finished.
            if !looked && self.look_for_io() {
                looked = true;
                continue;
            }
            looked = false;
            // Then, what is due next.
            let before = self.now.get();
            if self.step(deadline) {
                if self.now.get() == before {
                    self.count_turn();
                }
                continue;
            }
            match deadline {
                Some(deadline) => {
                    self.set(deadline);
                    return None;
                }
                None => self.wait_for_outside(),
            }
        }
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
        assert!(
            FOLLOWED.get().is_none(),
            "this thread takes the time from another clock (`sim::follow`)"
        );
        let started = Instant::now();
        let state = Rc::new(State {
            id: NEXT_SIM.fetch_add(1, Ordering::Relaxed),
            started,
            now: Cell::new(started),
            limit: Cell::new(DEFAULT_LIMIT),
            read_cost: Cell::new(Duration::ZERO),
            due: RefCell::default(),
            next_number: Cell::new(0),
            actors: RefCell::default(),
            current: RefCell::new(None),
            next_turn: Cell::new(0),
            ready: Cell::new(0),
            activity: Cell::new(0),
            wakes: Arc::default(),
            seen_wakes: Cell::new(0),
            busy_until: Cell::new(started),
            asked: Cell::new(0),
            root_deadline: Cell::new(None),
            failed: RefCell::new(None),
            most_looks: Cell::new(DEFAULT_LOOKS),
            most_turn_cost: Cell::new(DEFAULT_TURN_COST),
            patience: Cell::new(DEFAULT_PATIENCE),
            waits_since: Cell::new(None),
            turns: Cell::new(0),
            most_turns: Cell::new(DEFAULT_TURNS),
            last_name: RefCell::new(None),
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

    /// Let a task sleep this many times in one turn, or look this many times at
    /// a clock that stands still for it, instead of [`DEFAULT_LOOKS`].
    pub fn looks(self, looks: u32) -> Self {
        self.state.most_looks.set(looks);
        self
    }

    /// Let a task spend this long in one turn on looking at the clock, where
    /// that takes time ([`Sim::read_cost`]), instead of [`DEFAULT_TURN_COST`].
    pub fn turn_cost(self, cost: Duration) -> Self {
        self.state.most_turn_cost.set(cost);
        self
    }

    /// Wait this long by the real clock for the world outside (I/O, another
    /// thread) while nothing else happens, instead of [`DEFAULT_PATIENCE`].
    pub fn patience(self, patience: Duration) -> Self {
        self.state.patience.set(patience);
        self
    }

    /// Let tasks take this many turns without the clock moving, instead of
    /// [`DEFAULT_TURNS`].
    pub fn turns(self, turns: u32) -> Self {
        self.state.most_turns.set(turns);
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
    ///
    /// # Panics
    ///
    /// In a task of the simulation, which waits with
    /// [`sleep`](crate::sleep).
    pub fn advance(&self, by: Duration) {
        assert!(
            !self.state.in_turn(),
            "`Sim::advance` is a wait of the thread of the simulation, during which its tasks \
             run. A task waits with `netanvil_clock::sleep`"
        );
        let end = self.now() + by;
        self.state.run_world(Some(end), || Check::<()>::Idle);
    }

    /// Whether anything is scheduled, or any task waits for an instant.
    pub fn has_due(&self) -> bool {
        self.state.next_due().is_some()
    }

    /// How many actors there are: threads that were started on this one and
    /// have not ended.
    pub fn actors(&self) -> usize {
        self.state.actors.borrow().len()
    }

    /// Run `future` and the tasks that it spawns in an event loop of compio
    /// which moves the clock: when no task can run and no I/O has finished, the
    /// clock jumps to what is due next. Only if nothing is due either, the
    /// thread waits for the world outside (I/O, another thread).
    ///
    /// The future is one more actor, which does I/O. The others take their
    /// turns meanwhile.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        let state = &*self.state;
        assert!(
            !state.in_turn(),
            "an event loop cannot be started in a task of a simulation"
        );
        let runtime = new_event_loop(true);
        let event_loop = EventLoop::new(&runtime, Some(IoLook::new()));
        let actor = state.add_actor("block_on", Kind::Loop(event_loop));
        let _end = EndActor {
            state,
            actor: &actor,
        };
        let main = Arc::new(MainWaker {
            woken: AtomicBool::new(true),
            thread: std::thread::current().id(),
            driver: runtime.waker(),
        });
        let waker = Waker::from(main.clone());
        let mut cx = Context::from_waker(&waker);
        let mut future = pin!(future);
        let output = state.run_world(None, || {
            if !state.can_run(&actor) || !main.woken.swap(false, Ordering::AcqRel) {
                return Check::Idle;
            }
            *state.last_name.borrow_mut() = Some(actor.name.clone());
            let polled = {
                let _turn = Turn::of(state, &actor);
                catch_unwind(AssertUnwindSafe(|| {
                    runtime.enter(|| future.as_mut().poll(&mut cx))
                }))
            };
            state.raise_failure();
            let polled = polled.unwrap_or_else(|panic| resume_unwind(panic));
            // What it has spawned or woken in its event loop is there to run.
            state.set_ready(&actor, true);
            match polled {
                Poll::Ready(output) => Check::Done(output),
                // It may have started I/O that is finished already, and has to
                // be looked for before the clock moves.
                Poll::Pending => Check::Again,
            }
        });
        let output = output.expect("a wait without a deadline has found what it waited for");
        // A future that has computed is done when the clock is where it is.
        let ahead = actor.busy_until.get();
        if ahead > state.now.get() {
            state.run_world(Some(ahead), || Check::<()>::Idle);
        }
        output
    }
}

/// Ends the actor of [`Sim::block_on`], however that is left.
struct EndActor<'a> {
    state: &'a State,
    actor: &'a Rc<Actor>,
}

impl Drop for EndActor<'_> {
    fn drop(&mut self) {
        self.state.end_actor(self.actor, ENDED);
    }
}

impl Drop for Sim {
    fn drop(&mut self) {
        // The threads of a process end with it, wherever they are.
        loop {
            let Some(actor) = self.state.actors.borrow().last().cloned() else {
                break;
            };
            self.state.end_actor(&actor, GONE);
        }
        ACTIVE.set(false);
        // It is gone already if the thread ends.
        let _ = CURRENT.try_with(|current| current.replace(None));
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

/// How far the simulated clock of this thread has come since its start. For a
/// task of an actor that computes, how far that actor is.
///
/// # Panics
///
/// Like everything below, if the thread is not on a simulated clock.
pub fn elapsed() -> Duration {
    let state = expect_current();
    state.local_now().saturating_duration_since(state.started)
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

/// Take the time of this thread from another clock, until what this returns is
/// dropped. For a thread whose waits belong to somebody else: the tasks of a
/// tokio runtime with a paused clock, which ask [`now`](crate::now) through
/// code that they share with the threads that send requests.
///
/// Only the time follows. This crate cannot wait by a clock that it does not
/// move, so [`sleep`](crate::sleep), [`timeout`](crate::timeout) and the waits
/// of [`blocking`](crate::blocking) with an end panic on such a thread, and
/// [`is_simulated`](crate::is_simulated) stays false.
///
/// ```
/// use std::time::Instant;
///
/// thread_local!(static START: Instant = Instant::now());
///
/// let following = netanvil_clock::sim::follow(|| START.with(|start| *start));
/// assert_eq!(netanvil_clock::now(), netanvil_clock::now());
/// drop(following);
/// ```
///
/// # Panics
///
/// If the thread is on a simulated clock, or follows a clock already.
pub fn follow(now: fn() -> Instant) -> Following {
    assert!(!ACTIVE.get(), "this thread is on a simulated clock");
    assert!(
        FOLLOWED.replace(Some(now)).is_none(),
        "this thread follows another clock already"
    );
    Following {
        _not_send: PhantomData,
    }
}

/// A thread that takes its time from another clock, from [`follow`] until this
/// is dropped.
#[must_use = "the thread is on its own clock again when this is dropped"]
pub struct Following {
    /// It belongs to its thread.
    _not_send: PhantomData<*const ()>,
}

impl Drop for Following {
    fn drop(&mut self) {
        FOLLOWED.set(None);
    }
}

/// A wait with an end, of a thread that is not in a simulation.
#[track_caller]
fn wait_by_the_real_clock() {
    assert!(
        FOLLOWED.get().is_none(),
        "this thread only takes the time from another clock (`sim::follow`), and cannot \
         wait by it"
    );
}

// --- What the crate asks. `None` and `false`: not in a simulation. ---

#[inline]
pub(crate) fn now() -> Option<Instant> {
    if !ACTIVE.get() {
        return FOLLOWED.get().map(|now| now());
    }
    let read = CURRENT.try_with(|state| state.borrow().as_ref().map(|state| state.read()));
    read.ok().flatten()
}

/// Whether the event loop that runs the caller is asked for finished I/O: the
/// one of [`Sim::block_on`] is, those of threads that a simulation pretends to
/// have are not.
pub(crate) fn event_loop_has_io() -> bool {
    match current() {
        Some(state) => (state.current.borrow().as_ref()).is_none_or(|actor| actor.has_io()),
        None => true,
    }
}

/// Whether the caller is a task of an actor, which can wait without keeping
/// the thread.
pub(crate) fn in_turn() -> bool {
    let in_turn = |state: &RefCell<Option<Rc<State>>>| {
        let state = state.borrow();
        state.as_ref().is_some_and(|state| state.in_turn())
    };
    ACTIVE.get() && CURRENT.try_with(in_turn).unwrap_or(false)
}

pub(crate) fn sleep(duration: Duration) -> bool {
    let Some(state) = current() else {
        wait_by_the_real_clock();
        return false;
    };
    if state.keep_busy(duration, true) {
        return true;
    }
    let end = state.now.get().checked_add(duration);
    state.run_world(end, || Check::<()>::Idle);
    assert!(end.is_some(), "a wait without an end has ended");
    true
}

#[track_caller]
fn needs_its_own_thread() -> ! {
    panic!(
        "a task of a simulation would keep its thread until a message arrives, which \
         nobody could send then. Wait with `owned::recv` and the like instead"
    )
}

pub(crate) fn recv<T>(rx: &Receiver<T>) -> Option<Result<T, RecvError>> {
    let state = current()?;
    let look = || match rx.try_recv() {
        Ok(message) => Check::Done(Ok(message)),
        Err(TryRecvError::Disconnected) => Check::Done(Err(RecvError::Disconnected)),
        Err(TryRecvError::Empty) => Check::Idle,
    };
    if state.in_turn() {
        return Some(match look() {
            Check::Done(received) => received,
            _ => needs_its_own_thread(),
        });
    }
    state.run_world(None, look)
}

pub(crate) fn recv_deadline<T>(
    rx: &Receiver<T>,
    deadline: Instant,
) -> Option<Result<T, RecvTimeoutError>> {
    let Some(state) = current() else {
        wait_by_the_real_clock();
        return None;
    };
    let look = || match rx.try_recv() {
        Ok(message) => Check::Done(Ok(message)),
        Err(TryRecvError::Disconnected) => Check::Done(Err(RecvTimeoutError::Disconnected)),
        Err(TryRecvError::Empty) => Check::Idle,
    };
    if state.in_turn() {
        return Some(match look() {
            Check::Done(received) => received,
            _ if deadline <= state.local_now() => Err(RecvTimeoutError::Timeout),
            _ => needs_its_own_thread(),
        });
    }
    let received = state.run_world(Some(deadline), look);
    Some(received.unwrap_or(Err(RecvTimeoutError::Timeout)))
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
    let Some(state) = current() else {
        wait_by_the_real_clock();
        return None;
    };
    let look_at_both = || {
        if let Some(received) = look(first) {
            return Check::Done(Either::First(received));
        }
        if let Some(received) = look(second) {
            return Check::Done(Either::Second(received));
        }
        Check::Idle
    };
    if state.in_turn() {
        return Some(match look_at_both() {
            Check::Done(received) => Some(received),
            _ if deadline <= state.local_now() => None,
            _ => needs_its_own_thread(),
        });
    }
    Some(state.run_world(Some(deadline), look_at_both))
}

/// An event loop for an actor: one task for each call of `run`, so that actors
/// take turns.
fn new_event_loop(io: bool) -> Runtime {
    let mut proactor = compio::driver::ProactorBuilder::new();
    if !io {
        // Nobody would see what a thread of the pool has done. compio panics
        // if a task wants one.
        proactor.thread_pool_limit(0);
    }
    let mut builder = Runtime::builder();
    builder.with_proactor(proactor).event_interval(1);
    builder.build().expect("cannot create runtime")
}

impl EventLoop {
    fn new(runtime: &Runtime, io: Option<IoLook>) -> Self {
        Self {
            runtime: RefCell::new(Some(runtime.clone())),
            io,
            marker: Rc::default(),
            root: RefCell::new(None),
        }
    }
}

/// Start an actor on the simulation of this thread: `main` makes its future,
/// and `exited` is told how that ended, after the tasks of the actor are gone.
///
/// With an event loop, the future is its root task. Without, it is all there
/// is, as for a loop that owns its thread.
pub(crate) fn spawn_actor<F, Fut, X>(
    name: &str,
    has_event_loop: bool,
    main: F,
    exited: X,
) -> ActorHandle
where
    F: FnOnce() -> Fut + 'static,
    Fut: Future + 'static,
    Fut::Output: 'static,
    X: FnOnce(std::thread::Result<Fut::Output>) + 'static,
{
    let state = expect_current();
    let mut exited = Some(exited);
    let mut tell = move |outcome| -> Option<Told> {
        let exited = exited.take()?;
        Some(Box::new(move || exited(outcome)))
    };
    let actor = if has_event_loop {
        let runtime = new_event_loop(false);
        let actor = state.add_actor(name, Kind::Loop(EventLoop::new(&runtime, None)));
        let root = Root {
            future: Box::pin(async move { main().await }),
            teller: Teller::of(&state, &actor),
            wakers: None,
        };
        // compio catches what the task panics with.
        let mut task = Some(runtime.spawn(root));
        let ended = move || {
            if !task.as_ref()?.is_finished() {
                return None;
            }
            let mut finished = task.take()?;
            let mut cx = Context::from_waker(Waker::noop());
            let Poll::Ready(outcome) = Pin::new(&mut finished).poll(&mut cx) else {
                unreachable!("a finished task has its output");
            };
            tell(outcome)
        };
        let event_loop = actor.event_loop().expect("just made");
        *event_loop.root.borrow_mut() = Some(Box::new(ended));
        actor
    } else {
        let actor = state.add_actor(name, Kind::Owned(RefCell::new(None)));
        let mut main = Some(main);
        let mut future = None;
        let poll = move |cx: &mut Context<'_>| {
            // `main` runs in the first turn, as on the thread that it would have.
            let polled = catch_unwind(AssertUnwindSafe(|| {
                let future = match &mut future {
                    Some(future) => future,
                    None => future.insert(Box::pin(main.take()?())),
                };
                Some(future.as_mut().poll(cx))
            }));
            let outcome = match polled {
                Ok(Some(Poll::Pending)) => return None,
                Ok(Some(Poll::Ready(output))) => Ok(output),
                Ok(None) => return None,
                Err(panic) => Err(panic),
            };
            future = None;
            tell(outcome)
        };
        let waker = Waker::from(Arc::new(Teller::of(&state, &actor)));
        let Kind::Owned(root) = &actor.kind else {
            unreachable!("just made");
        };
        *root.borrow_mut() = Some(Owned {
            poll: Box::new(poll),
            waker,
        });
        actor
    };
    // Its future has not been polled yet.
    state.set_ready(&actor, true);
    ActorHandle {
        life: actor.life.clone(),
    }
}

/// What whoever started an actor keeps of it.
pub(crate) struct ActorHandle {
    life: Arc<Life>,
}

impl ActorHandle {
    pub(crate) fn is_finished(&self) -> bool {
        self.life.state.load(Ordering::Acquire) != RUNNING
    }

    /// Wait until the actor has ended, which lets everything else go on. An
    /// error if its simulation ended first.
    pub(crate) fn join(self) -> std::thread::Result<()> {
        if !self.is_finished() {
            let state = current().filter(|state| state.id == self.life.sim);
            let Some(state) = state else {
                panic!(
                    "a thread that a simulation pretends to have only goes on while the thread \
                     of that simulation waits, so no other thread can wait for it to end. Join \
                     it on the thread that has started it"
                );
            };
            assert!(
                !state.in_turn(),
                "a task of a simulation cannot wait for a thread to end: it would keep the \
                 thread on which the other one runs. Join it in the test itself, or let its \
                 `exited` send a message and wait for that with `owned::recv`"
            );
            state.run_world(None, || match self.is_finished() {
                true => Check::Done(()),
                false => Check::Idle,
            });
        }
        match self.life.state.load(Ordering::Acquire) {
            ENDED => Ok(()),
            _ => Err(Box::new("the simulation ended before the thread")),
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
        let Some(state) = current() else {
            wait_by_the_real_clock();
            return None;
        };
        Some(Self::new(state, deadline, false))
    }

    /// Until the clock is where the actor of this task is already, because it
    /// has computed. `None` if the caller is no such task.
    pub(crate) fn until_caught_up() -> Option<Self> {
        let state = current()?;
        let until = state.current.borrow().as_ref()?.busy_until.get();
        Some(Self::new(state, until, false))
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
                Some(Due::Wake(waker, actor)) => {
                    waker.clone_from(cx.waker());
                    actor.clone_from(&this.state.current.borrow());
                    true
                }
                _ => false,
            }
        });
        if waits {
            return Poll::Pending;
        }
        let was_woken = this.key.take().is_some();
        // By the clock of the simulation: an actor that is ahead of it waits
        // until the others are there too.
        if was_woken || (!this.behind_others && this.until <= this.state.now.get()) {
            return Poll::Ready(());
        }
        let actor = this.state.current.borrow().clone();
        let wake = Due::Wake(cx.waker().clone(), actor);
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

/// Asks an event loop for what the kernel has finished, without waiting.
///
/// If the kernel has nothing, it sets up a timer and puts the thread to sleep
/// for a moment, also for a timeout of zero. That has been measured to take
/// more than 20 us on a virtual machine, at every step of the clock. So there
/// is always something: an operation that is complete as soon as it is handed
/// over.
struct IoLook {
    /// Always writable. `None` if it could not be created.
    #[cfg(target_os = "linux")]
    ready: Option<Rc<std::os::unix::net::UnixDatagram>>,
    /// An operation that was not complete when the kernel was asked.
    unfinished: RefCell<Option<Pin<Box<dyn Future<Output = ()>>>>>,
}

impl IoLook {
    fn new() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            ready: std::os::unix::net::UnixDatagram::unbound()
                .ok()
                .map(Rc::new),
            unfinished: RefCell::new(None),
        }
    }

    /// Something that the kernel can finish at once.
    #[cfg(target_os = "linux")]
    fn operation(&self) -> Option<Pin<Box<dyn Future<Output = ()>>>> {
        use compio::driver::op::{Interest, PollOnce};
        let socket = self.ready.clone()?;
        Some(Box::pin(async move {
            let operation = PollOnce::new(socket, Interest::Writable);
            // If it fails, that is as good.
            let _ = compio::runtime::submit(operation).await;
        }))
    }

    #[cfg(not(target_os = "linux"))]
    fn operation(&self) -> Option<Pin<Box<dyn Future<Output = ()>>>> {
        None
    }

    fn look(&self, runtime: &Runtime) {
        let mut unfinished = self.unfinished.borrow_mut();
        if unfinished.is_none() {
            *unfinished = self.operation();
        }
        // Nobody has to be woken: it is polled again right after the kernel.
        let mut cx = Context::from_waker(Waker::noop());
        let mut poll = |operation: &mut Option<Pin<Box<dyn Future<Output = ()>>>>| {
            let done = operation.as_mut().is_some_and(|operation| {
                runtime.enter(|| operation.as_mut().poll(&mut cx).is_ready())
            });
            if done {
                *operation = None;
            }
        };
        // The first poll hands it over.
        poll(&mut unfinished);
        runtime.poll_with(Some(Duration::ZERO));
        poll(&mut unfinished);
    }
}

/// What the wakers of roots tell the simulation, from any thread.
#[derive(Default)]
struct Wakes {
    /// How many times a root was woken.
    count: AtomicU64,
}

/// Tells the simulation that the root of an actor was woken: the actor has
/// something to run. The waker of a loop that owns its thread.
struct Teller {
    woken: Arc<AtomicBool>,
    wakes: Arc<Wakes>,
}

impl Teller {
    fn of(state: &State, actor: &Actor) -> Self {
        Self {
            woken: actor.woken.clone(),
            wakes: state.wakes.clone(),
        }
    }

    fn tell(&self) {
        self.woken.store(true, Ordering::Release);
        self.wakes.count.fetch_add(1, Ordering::AcqRel);
    }
}

impl Wake for Teller {
    fn wake(self: Arc<Self>) {
        self.tell();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.tell();
    }
}

/// The waker of the root task of an event loop: schedules the task there, and
/// tells the simulation.
struct RootWaker {
    task: Waker,
    teller: Teller,
}

impl Wake for RootWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.task.wake_by_ref();
        self.teller.tell();
    }
}

/// The root task of an event loop, polled with a [`RootWaker`].
struct Root<T> {
    future: Pin<Box<dyn Future<Output = T>>>,
    teller: Teller,
    /// The waker of the task, and the one that was made of it.
    wakers: Option<(Waker, Waker)>,
}

impl<T> Future for Root<T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let this = &mut *self;
        let (_, waker) = match &mut this.wakers {
            // A task keeps its waker.
            Some(wakers) if wakers.0.will_wake(cx.waker()) => wakers,
            wakers => {
                let ours = Arc::new(RootWaker {
                    task: cx.waker().clone(),
                    teller: Teller {
                        woken: this.teller.woken.clone(),
                        wakes: this.teller.wakes.clone(),
                    },
                });
                wakers.insert((cx.waker().clone(), Waker::from(ours)))
            }
        };
        this.future.as_mut().poll(&mut Context::from_waker(waker))
    }
}

/// A task that tells whether it has had its turn. Tasks run in the order in
/// which they were woken, so if it is the next one to run after being woken, no
/// other task was waiting.
#[derive(Default)]
struct Marker {
    had_turn: Cell<bool>,
    /// There while the task waits to be woken.
    waker: RefCell<Option<Waker>>,
    /// The task, once it was needed.
    task: RefCell<Option<compio::runtime::JoinHandle<()>>>,
}

impl Marker {
    /// Put the task behind everything that is waiting for a turn, unless it is
    /// in the queue already.
    fn queue(self: &Rc<Self>, runtime: &Runtime) {
        if let Some(waker) = self.waker.borrow_mut().take() {
            return waker.wake();
        }
        let mut task = self.task.borrow_mut();
        if task.is_none() {
            *task = Some(runtime.spawn(MarkerTask(self.clone())));
        }
    }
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
            // Like a task that computes for three seconds: its event loop is
            // ahead of the clock by that, and runs no other task meanwhile.
            blocking::sleep(3 * SECOND);
            log.add("main");
            task.await.unwrap();
        });
        // The task was due long ago when it got its turn.
        assert_eq!(log.take(), [(3 * SECOND, "main"), (3 * SECOND, "task")]);
    }

    /// A worker that is stuck in a call sees right after it what arrived
    /// meanwhile, as a thread does.
    #[test]
    fn what_is_scheduled_happens_while_the_only_actor_computes() {
        let sim = Sim::start();
        let log = Log::default();
        let (tx, rx) = flume::unbounded();
        let at = log.clone();
        sim.at(SECOND, move || {
            at.add("sent");
            tx.send(7).unwrap();
        });
        sim.block_on(async {
            blocking::sleep(3 * SECOND);
            assert_eq!(rx.try_recv(), Ok(7));
            log.add("seen");
        });
        assert_eq!(log.take(), [(SECOND, "sent"), (3 * SECOND, "seen")]);
    }

    /// With another actor, the one that computes only gets ahead: the other acts
    /// after this turn, at its own instant.
    #[test]
    fn what_is_scheduled_waits_for_the_turn_of_an_actor_that_is_not_alone() {
        let sim = Sim::start();
        let log = Log::default();
        let (tx, rx) = flume::unbounded();
        let at = log.clone();
        sim.at(SECOND, move || {
            at.add("sent");
            tx.send(7).unwrap();
        });
        let _other = crate::thread::spawn_owned(
            "other".into(),
            || crate::owned::sleep_until(crate::now() + 10 * SECOND),
            |_| (),
        );
        sim.block_on(async {
            blocking::sleep(3 * SECOND);
            assert!(rx.try_recv().is_err());
            log.add("ahead");
            sleep(Duration::ZERO).await;
            assert_eq!(rx.try_recv(), Ok(7));
            log.add("seen");
        });
        let seen = [
            (3 * SECOND, "ahead"),
            (SECOND, "sent"),
            (3 * SECOND, "seen"),
        ];
        assert_eq!(log.take(), seen);
    }

    thread_local!(static OTHER_CLOCK: Cell<Option<Instant>> = const { Cell::new(None) });

    fn other_clock() -> Instant {
        OTHER_CLOCK.get().expect("the other clock is set")
    }

    #[test]
    fn a_thread_can_take_the_time_from_another_clock() {
        let start = Instant::now();
        OTHER_CLOCK.set(Some(start));
        let following = super::follow(other_clock);
        assert_eq!(crate::now(), start);
        assert!(!crate::is_simulated());
        OTHER_CLOCK.set(Some(start + 3 * SECOND));
        assert_eq!(crate::since(start), 3 * SECOND);
        drop(following);
        // Its own clock again, which has hardly moved.
        assert!(crate::since(start) < 3 * SECOND);
    }

    #[test]
    #[should_panic(expected = "cannot wait by it")]
    fn a_thread_cannot_wait_by_a_clock_that_it_only_follows() {
        OTHER_CLOCK.set(Some(Instant::now()));
        let _following = super::follow(other_clock);
        blocking::sleep(MILLI);
    }

    #[test]
    #[should_panic(expected = "takes the time from another clock")]
    fn a_thread_that_follows_a_clock_cannot_simulate_one() {
        let _following = super::follow(other_clock);
        let _sim = Sim::start();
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
    // --- Several threads in one ---

    use std::future::Future;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::Poll;

    use flume::RecvTimeoutError;

    use crate::{catch_up, owned, run_owned, thread};

    /// What actors did, with the time at which each of them did it. What a
    /// thread is started with must be `Send`, also when it becomes an actor.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<(Duration, &'static str)>>>);

    impl Shared {
        fn add(&self, what: &'static str) {
            self.0.lock().unwrap().push((super::elapsed(), what));
        }

        fn take(&self) -> Vec<(Duration, &'static str)> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }

    /// Set when it is dropped.
    struct OnDrop(Arc<AtomicBool>);

    impl Drop for OnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    /// Start an actor for a loop that owns its thread. If it panics, so does
    /// the wait of the test during which it does.
    fn actor<Fut>(name: &str, main: impl FnOnce() -> Fut + Send + 'static) -> thread::JoinHandle
    where
        Fut: Future<Output = ()> + 'static,
    {
        let exited = |outcome: thread::Outcome<()>| {
            if let Err(panic) = outcome {
                std::panic::resume_unwind(panic);
            }
        };
        thread::spawn_owned(name.into(), main, exited).unwrap()
    }

    /// A thread would build its event loop itself. An actor has that of the
    /// simulation.
    fn no_runtime() -> std::io::Result<compio::runtime::Runtime> {
        panic!("the simulation has the event loop")
    }

    /// Start an actor with an event loop. If it panics, so does the wait of the
    /// test during which it does.
    fn event_loop<Fut>(
        name: &str,
        main: impl FnOnce() -> Fut + Send + 'static,
    ) -> thread::JoinHandle
    where
        Fut: Future<Output = ()> + 'static,
    {
        let exited = |outcome: thread::Outcome<std::io::Result<()>>| match outcome {
            Ok(built) => built.unwrap(),
            Err(panic) => std::panic::resume_unwind(panic),
        };
        thread::spawn_event_loop(name.into(), no_runtime, main, exited).unwrap()
    }

    /// Let the other tasks of the event loop run, without waiting for anything.
    async fn yield_now() {
        let mut yielded = false;
        std::future::poll_fn(|cx| {
            if yielded {
                return Poll::Ready(());
            }
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        })
        .await
    }

    #[test]
    fn a_thread_started_in_a_simulation_is_an_actor_on_its_thread() {
        let sim = Sim::start();
        let test_thread = std::thread::current().id();
        let (tx, rx) = flume::unbounded::<u32>();
        let (done, outcome) = flume::unbounded();
        let handle = thread::spawn_owned(
            "sum".into(),
            move || async move {
                assert_eq!(std::thread::current().id(), test_thread);
                let mut sum = 0;
                while let Ok(n) = owned::recv(&rx).await {
                    sum += n;
                }
                (sum, super::elapsed())
            },
            move |ended| done.send(ended.unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(sim.actors(), 1);
        assert!(!handle.is_finished(), "it only runs while the thread waits");

        let first = tx.clone();
        sim.at(SECOND, move || first.send(1).unwrap());
        // The last sender goes with this event.
        sim.at(2 * SECOND, move || tx.send(2).unwrap());
        handle.join().unwrap();
        assert_eq!(outcome.try_recv(), Ok((3, 2 * SECOND)));
        assert_eq!(sim.elapsed(), 2 * SECOND);
        assert_eq!(sim.actors(), 0);
    }

    #[test]
    fn an_actor_has_an_event_loop_of_its_own_from_the_simulation() {
        let sim = Sim::start();
        let (done, outcome) = flume::unbounded();
        let ends = |name: &'static str, done: flume::Sender<_>| {
            thread::spawn_event_loop(
                name.into(),
                no_runtime,
                || async {
                    let tasks: Vec<_> = (1..=3)
                        .map(|n| {
                            compio::runtime::spawn(async move {
                                sleep(n * SECOND).await;
                                super::elapsed()
                            })
                        })
                        .collect();
                    let mut ended = Vec::new();
                    for task in tasks {
                        ended.push(task.await.unwrap());
                    }
                    ended
                },
                move |ended| done.send((name, ended.unwrap().unwrap())).unwrap(),
            )
            .unwrap()
        };
        let first = ends("first", done.clone());
        let second = ends("second", done);
        // In any order: the first wait runs both.
        second.join().unwrap();
        first.join().unwrap();
        let expected = vec![SECOND, 2 * SECOND, 3 * SECOND];
        assert_eq!(outcome.try_recv(), Ok(("first", expected.clone())));
        assert_eq!(outcome.try_recv(), Ok(("second", expected)));
        assert_eq!(sim.elapsed(), 3 * SECOND);
    }

    #[test]
    fn actors_take_turns_one_task_each_in_the_order_of_their_start() {
        let sim = Sim::start();
        let log = Shared::default();
        for name in ["a", "b", "c"] {
            let log = log.clone();
            actor(name, move || async move {
                for _ in 0..2 {
                    log.add(name);
                    yield_now().await;
                }
                sleep(SECOND).await;
                log.add(name);
            });
        }
        let last = log.clone();
        sim.at(SECOND, move || last.add("event"));
        sim.advance(SECOND);
        let order: Vec<_> = log
            .take()
            .into_iter()
            .map(|(at, who)| (at.as_secs(), who))
            .collect();
        let at_start = [(0, "a"), (0, "b"), (0, "c"), (0, "a"), (0, "b"), (0, "c")];
        // What is due at the same instant comes in the order in which it was
        // scheduled, whoever scheduled it.
        let later = [(1, "event"), (1, "a"), (1, "b"), (1, "c")];
        assert_eq!(order, [at_start.as_slice(), later.as_slice()].concat());
        assert_eq!(sim.actors(), 0);
    }

    #[test]
    fn the_actors_go_on_while_the_thread_waits() {
        let sim = Sim::start();
        let (ping, pings) = flume::unbounded();
        let (pong, pongs) = flume::unbounded();
        actor("echo", move || async move {
            while let Ok(n) = owned::recv(&pings).await {
                sleep(MILLI).await;
                pong.send(n).unwrap();
            }
        });
        ping.send(1).unwrap();
        assert_eq!(blocking::recv(&pongs), Ok(1));
        assert_eq!(sim.elapsed(), MILLI);

        // An answer at the deadline counts: the deadline is the last thing to
        // happen at its instant.
        ping.send(2).unwrap();
        assert_eq!(blocking::recv_deadline(&pongs, sim.now() + MILLI), Ok(2));
        assert_eq!(sim.elapsed(), 2 * MILLI);

        ping.send(3).unwrap();
        let too_short = blocking::recv_timeout(&pongs, MILLI / 2);
        assert_eq!(too_short, Err(RecvTimeoutError::Timeout));
        assert_eq!(sim.elapsed(), 2 * MILLI + MILLI / 2);
        let nothing = flume::unbounded::<()>();
        let either = blocking::recv_either(Some(&nothing.1), Some(&pongs), sim.now() + SECOND);
        assert!(matches!(either, Some(Either::Second(Ok(3)))));
        assert_eq!(sim.elapsed(), 3 * MILLI);

        // A loop that owns its thread, run on the thread of the simulation,
        // waits like the thread.
        ping.send(4).unwrap();
        assert_eq!(run_owned(owned::recv(&pongs)), Ok(4));
        ping.send(5).unwrap();
        sim.advance(SECOND);
        assert_eq!(pongs.try_recv(), Ok(5));
        assert_eq!(sim.elapsed(), SECOND + 4 * MILLI);
    }

    #[test]
    fn an_actor_that_computes_is_ahead_of_the_clock_and_gets_no_turn() {
        let sim = Sim::start();
        let log = Shared::default();
        let (tx, rx) = flume::unbounded();
        let busy = log.clone();
        event_loop("busy", move || async move {
            sleep(SECOND).await;
            let before = crate::now();
            // It computes for three seconds.
            blocking::sleep(3 * SECOND);
            assert_eq!(crate::now() - before, 3 * SECOND);
            busy.add("computed");
            let task = busy.clone();
            compio::runtime::spawn(async move { task.add("task of busy") }).detach();
            // What it sends now, the other would see three seconds early.
            catch_up().await;
            busy.add("caught up");
            tx.send(()).unwrap();
            sleep(SECOND).await;
            busy.add("slept");
        });
        let other = log.clone();
        actor("other", move || async move {
            for _ in 0..3 {
                sleep(SECOND).await;
                other.add("other");
            }
            rx.recv_async().await.unwrap();
            other.add("received");
        });
        sim.advance(10 * SECOND);
        let expected = [
            (4, "computed"),
            (1, "other"),
            (2, "other"),
            (3, "other"),
            (4, "task of busy"),
            (4, "caught up"),
            (4, "received"),
            (5, "slept"),
        ];
        let log: Vec<_> = log
            .take()
            .into_iter()
            .map(|(at, what)| (at.as_secs(), what))
            .collect();
        assert_eq!(log, expected);
    }

    #[test]
    fn what_looking_at_the_clock_costs_an_actor_is_its_own() {
        let sim = Sim::start().read_cost(MILLI);
        let log = Shared::default();
        let reader = log.clone();
        let reads = actor("reader", move || async move {
            let first = crate::now();
            for _ in 0..4 {
                crate::now();
            }
            assert_eq!(crate::now() - first, 5 * MILLI);
            catch_up().await;
            reader.add("read");
        });
        let other = log.clone();
        actor("other", move || async move {
            // Without looking at the clock.
            sleep_until(super::expect_current().started + 2 * MILLI).await;
            other.add("other");
        });
        reads.join().unwrap();
        assert_eq!(log.take(), [(2 * MILLI, "other"), (6 * MILLI, "read")]);
        assert_eq!(sim.elapsed(), 6 * MILLI);
    }

    #[test]
    fn a_task_takes_what_is_there_without_keeping_the_thread() {
        let sim = Sim::start();
        let (tx, rx) = flume::unbounded();
        sim.block_on(async {
            tx.send(1).unwrap();
            assert_eq!(blocking::recv(&rx), Ok(1));
            let now = crate::now();
            assert_eq!(
                blocking::recv_deadline(&rx, now),
                Err(RecvTimeoutError::Timeout)
            );
            assert!(blocking::recv_either(Some(&rx), Some(&rx), now).is_none());
        });
        assert_eq!(sim.elapsed(), Duration::ZERO);
    }

    #[test]
    #[should_panic(expected = "would keep its thread until a message arrives")]
    fn a_task_cannot_keep_the_thread_for_a_message() {
        let sim = Sim::start();
        let (_tx, rx) = flume::unbounded::<()>();
        sim.block_on(async {
            let _ = blocking::recv(&rx);
        });
    }

    #[test]
    #[should_panic(expected = "or was run in a task of a simulation")]
    fn a_loop_that_owns_its_thread_is_awaited_in_a_task() {
        let sim = Sim::start();
        let (_tx, rx) = flume::unbounded::<()>();
        sim.block_on(async {
            let _ = run_owned(owned::recv(&rx));
        });
    }

    #[test]
    fn owned_waits_of_a_task_let_the_others_go_on() {
        let sim = Sim::start();
        let (tx, rx) = flume::unbounded();
        let (done, outcome) = flume::unbounded();
        actor("waits", move || async move {
            let start = crate::now();
            owned::sleep_until(start + SECOND).await;
            let nothing = owned::recv_deadline(&rx, start + 2 * SECOND).await;
            let message = owned::recv_deadline(&rx, start + 10 * SECOND).await;
            let closed = owned::recv_deadline(&rx, start + 10 * SECOND).await;
            done.send((nothing, message, closed, super::elapsed()))
                .unwrap();
        });
        sim.at(3 * SECOND, move || tx.send("late").unwrap());
        sim.advance(5 * SECOND);
        let timeout = Err(RecvTimeoutError::Timeout);
        let closed = Err(RecvTimeoutError::Disconnected);
        assert_eq!(
            outcome.try_recv(),
            Ok((timeout, Ok("late"), closed, 3 * SECOND))
        );
    }

    #[test]
    #[should_panic(expected = "1000 turns at 250ms after its start, the last one by `spinner`")]
    fn a_task_that_polls_the_clock_instead_of_waiting_is_found() {
        let sim = Sim::start().turns(1000);
        actor("waits", || async { sleep(SECOND).await });
        actor("spinner", || async {
            sleep(250 * MILLI).await;
            let end = crate::now() + SECOND;
            while crate::now() < end {
                yield_now().await;
            }
        });
        sim.advance(2 * SECOND);
    }

    #[test]
    fn an_actor_that_panics_ends_like_a_thread() {
        let sim = Sim::start();
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = OnDrop(dropped.clone());
        let (done, outcome) = flume::unbounded();
        let fails = thread::spawn_event_loop(
            "fails".into(),
            no_runtime,
            move || async move {
                compio::runtime::spawn(async move {
                    let _guard = guard;
                    loop {
                        sleep(SECOND).await;
                    }
                })
                .detach();
                sleep(SECOND).await;
                panic!("no more");
            },
            move |ended: thread::Outcome<std::io::Result<()>>| {
                let panic = ended.unwrap_err();
                done.send(*panic.downcast::<&str>().unwrap()).unwrap();
            },
        )
        .unwrap();
        let log = Shared::default();
        let other = log.clone();
        actor("other", move || async move {
            sleep(2 * SECOND).await;
            other.add("other");
        });
        sim.advance(3 * SECOND);
        assert!(fails.is_finished());
        assert_eq!(outcome.try_recv(), Ok("no more"));
        assert!(dropped.load(Ordering::Acquire), "its tasks end with it");
        assert_eq!(log.take(), [(2 * SECOND, "other")]);
        assert!(!sim.has_due(), "and take their timers along");
        // How it ended was told. The thread itself has ended in order.
        fails.join().unwrap();
    }

    #[test]
    fn the_threads_of_a_simulation_end_with_it() {
        let sim = Sim::start();
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = OnDrop(dropped.clone());
        let forever = actor("forever", move || async move {
            let _guard = guard;
            loop {
                sleep(SECOND).await;
            }
        });
        sim.advance(10 * SECOND);
        assert!(!forever.is_finished());
        drop(sim);
        assert!(dropped.load(Ordering::Acquire));
        assert!(forever.is_finished());
        assert!(forever.join().is_err(), "it did not end by itself");
    }

    // --- Who gets a turn ---

    use std::sync::atomic::AtomicU32;

    /// How often an event loop was asked whether it has something to run.
    fn asked(sim: &Sim) -> u64 {
        sim.state.asked.get()
    }

    #[test]
    fn event_loops_take_turns_like_loops_that_own_their_thread() {
        let sim = Sim::start();
        let log = Shared::default();
        for name in ["a", "b", "c"] {
            let log = log.clone();
            event_loop(name, move || async move {
                let task = log.clone();
                compio::runtime::spawn(async move { task.add(name) }).detach();
                for _ in 0..2 {
                    log.add(name);
                    yield_now().await;
                }
            });
        }
        sim.advance(SECOND);
        let order: Vec<_> = log.take().into_iter().map(|(_, who)| who).collect();
        // One task a turn: the root, the task that it has spawned, the root.
        assert_eq!(order.concat(), "abcabcabc");
        assert_eq!(sim.elapsed(), SECOND);
    }

    #[test]
    fn the_round_of_turns_goes_on_where_it_was_when_the_clock_moves() {
        let sim = Sim::start();
        let log = Shared::default();
        let mut senders = Vec::new();
        for name in ["a", "b", "c"] {
            let (tx, rx) = flume::unbounded();
            senders.push(tx);
            let log = log.clone();
            actor(name, move || async move {
                while owned::recv(&rx).await.is_ok() {
                    log.add(name);
                }
            });
        }
        // The last turn of the first second is that of `b`.
        let to_b = senders[1].clone();
        sim.at(SECOND, move || to_b.send(()).unwrap());
        // All three have something to run at once. The next one is `c`.
        sim.at(2 * SECOND, move || {
            for tx in &senders {
                tx.send(()).unwrap();
            }
        });
        sim.advance(3 * SECOND);
        let order = [
            (SECOND, "b"),
            (2 * SECOND, "c"),
            (2 * SECOND, "a"),
            (2 * SECOND, "b"),
        ];
        assert_eq!(log.take(), order);
    }

    #[test]
    fn an_actor_with_tasks_to_run_gets_its_turns_without_the_others_being_asked() {
        let sim = Sim::start();
        for name in ["first", "second", "third"] {
            event_loop(name, || sleep(10 * SECOND));
        }
        let done = Arc::new(AtomicU32::new(0));
        let count = done.clone();
        event_loop("busy", move || async move {
            let tasks: Vec<_> = (0..1000)
                .map(|_| {
                    let count = count.clone();
                    compio::runtime::spawn(async move { count.fetch_add(1, Ordering::Relaxed) })
                })
                .collect();
            for task in tasks {
                task.await.unwrap();
            }
        });
        sim.advance(SECOND);
        assert_eq!(done.load(Ordering::Relaxed), 1000);
        // The busy one had 1002 turns at the first instant: its root at the
        // start, its tasks, and the root again when the first of them was done
        // and when the last was. After every 64 turns, the three others were
        // asked whether something has woken them meanwhile, and once more when
        // the busy one had ended. At the end of the second, the clock woke
        // nobody.
        assert_eq!(asked(&sim), (1002 / 64 + 1) * 3);
    }

    #[test]
    fn a_loop_that_owns_its_thread_is_never_asked() {
        let sim = Sim::start();
        let (ping, pings) = flume::unbounded();
        let (pong, pongs) = flume::unbounded();
        actor("pings", move || async move {
            for n in 0..100 {
                owned::sleep_until(crate::now() + MILLI).await;
                ping.send(n).unwrap();
                assert_eq!(owned::recv(&pongs).await, Ok(n));
            }
        });
        let echo = actor("pongs", move || async move {
            while let Ok(n) = owned::recv(&pings).await {
                pong.send(n).unwrap();
            }
        });
        echo.join().unwrap();
        assert_eq!(sim.elapsed(), 100 * MILLI);
        assert_eq!(asked(&sim), 0);
    }

    #[test]
    #[should_panic(expected = "not in a compio runtime")]
    fn a_loop_that_owns_its_thread_has_no_event_loop() {
        let sim = Sim::start();
        actor("owner", || async {
            compio::runtime::spawn(async {}).detach();
        });
        sim.advance(SECOND);
    }

    /// The simulation does not see every wake. What it has not seen, it finds
    /// before the clock moves.
    #[test]
    fn a_task_that_was_woken_unseen_runs_at_that_instant() {
        let sim = Sim::start();
        let log = Shared::default();
        let (from_test, to_first) = flume::unbounded();
        let (from_actor, to_second) = flume::unbounded();
        for (name, rx) in [("by an event", to_first), ("by an actor", to_second)] {
            let log = log.clone();
            event_loop("waits", move || async move {
                // Not the root, whose waker tells the simulation.
                let task = compio::runtime::spawn(async move {
                    rx.recv_async().await.unwrap();
                    log.add(name);
                });
                sleep(10 * SECOND).await;
                task.await.unwrap();
            });
        }
        sim.at(SECOND, move || from_test.send(()).unwrap());
        actor("sends", move || async move {
            owned::sleep_until(crate::now() + 2 * SECOND).await;
            from_actor.send(()).unwrap();
        });
        sim.advance(5 * SECOND);
        let woken = [(SECOND, "by an event"), (2 * SECOND, "by an actor")];
        assert_eq!(log.take(), woken);
    }

    #[test]
    fn an_actor_that_is_always_busy_does_not_keep_out_one_that_was_woken_unseen() {
        let sim = Sim::start().turns(1000);
        let (tx, rx) = flume::unbounded();
        let seen = Arc::new(AtomicBool::new(false));
        let flag = seen.clone();
        event_loop("waits", move || async move {
            let task = compio::runtime::spawn(async move {
                rx.recv_async().await.unwrap();
                flag.store(true, Ordering::Release);
            });
            task.await.unwrap();
        });
        let spins = Arc::new(AtomicU32::new(0));
        let count = spins.clone();
        let spinner = event_loop("spins", move || async move {
            // The other one is waiting by now.
            yield_now().await;
            tx.send(()).unwrap();
            while !seen.load(Ordering::Acquire) {
                count.fetch_add(1, Ordering::Relaxed);
                yield_now().await;
            }
        });
        spinner.join().unwrap();
        assert_eq!(sim.elapsed(), Duration::ZERO);
        // The other one was asked after 64 turns. Two of them were its own, and
        // one was that of this actor before it sent.
        assert_eq!(spins.load(Ordering::Relaxed), 61);
    }

    // --- An actor that computes alone ---

    #[test]
    fn the_clock_stays_within_the_wait_of_the_thread_while_the_only_actor_computes() {
        let sim = Sim::start();
        let log = Shared::default();
        let (tx, rx) = flume::unbounded();
        let event = log.clone();
        sim.at(2 * SECOND, move || {
            event.add("sent");
            tx.send(()).unwrap();
        });
        let worker = log.clone();
        // The actor has looked and is gone when the message is sent.
        let _open = rx.clone();
        let computes = actor("computes", move || async move {
            blocking::sleep(3 * SECOND);
            // The thread of the test went on after one second, so from there on
            // this one was only ahead.
            worker.add(match rx.try_recv() {
                Ok(()) => "seen",
                Err(_) => "not seen",
            });
        });
        sim.advance(SECOND);
        assert_eq!(sim.elapsed(), SECOND);
        assert_eq!(log.take(), [(3 * SECOND, "not seen")]);
        assert!(!computes.is_finished(), "it ends when it has computed");
        sim.advance(SECOND);
        assert_eq!(log.take(), [(2 * SECOND, "sent")]);
        computes.join().unwrap();
        assert_eq!(sim.elapsed(), 3 * SECOND);
    }

    #[test]
    fn an_actor_that_an_event_starts_runs_from_then_on() {
        let sim = Sim::start();
        let log = Shared::default();
        let late = log.clone();
        sim.at(SECOND, move || {
            let log = late.clone();
            actor("late", move || async move {
                log.add("late starts");
                owned::sleep_until(crate::now() + SECOND).await;
                log.add("late has slept");
            });
        });
        let first = log.clone();
        let computes = actor("first", move || async move {
            blocking::sleep(5 * SECOND);
            first.add("first has computed");
        });
        computes.join().unwrap();
        // The first one was no longer alone after a second. It went on in its
        // turn, ahead of the clock, and ended when the clock was there.
        let expected = [
            (5 * SECOND, "first has computed"),
            (SECOND, "late starts"),
            (2 * SECOND, "late has slept"),
        ];
        assert_eq!(log.take(), expected);
        assert_eq!(sim.elapsed(), 5 * SECOND);
    }

    #[test]
    fn an_event_may_wait_while_the_only_actor_computes() {
        let sim = Sim::start();
        let log = Shared::default();
        let event = log.clone();
        sim.at(SECOND, move || {
            event.add("event");
            blocking::sleep(5 * SECOND);
            event.add("event has waited");
        });
        let worker = log.clone();
        let computes = event_loop("computes", move || async move {
            let other = worker.clone();
            let task = compio::runtime::spawn(async move { other.add("task") });
            blocking::sleep(3 * SECOND);
            worker.add("computed");
            task.await.unwrap();
        });
        computes.join().unwrap();
        // The event kept the thread for longer than the actor computed. No
        // other task of the actor ran within its turn.
        let expected = [
            (SECOND, "event"),
            (6 * SECOND, "event has waited"),
            (6 * SECOND, "computed"),
            (6 * SECOND, "task"),
        ];
        assert_eq!(log.take(), expected);
    }

    #[test]
    #[should_panic(expected = "the event has failed")]
    fn a_panic_of_an_event_is_that_of_the_test_while_the_only_actor_computes() {
        let sim = Sim::start();
        sim.at(SECOND, || panic!("the event has failed"));
        // Nobody looks at how the actor ends.
        let ignored = |_: thread::Outcome<()>| ();
        let main = || async { blocking::sleep(3 * SECOND) };
        let computes = thread::spawn_owned("computes".into(), main, ignored).unwrap();
        let _ = computes.join();
        drop(sim);
    }

    #[test]
    #[should_panic(expected = "the event has failed")]
    fn a_panic_of_an_event_is_that_of_the_test_even_if_the_actor_catches_it() {
        let sim = Sim::start();
        sim.at(SECOND, || panic!("the event has failed"));
        let caught = Arc::new(AtomicBool::new(false));
        let flag = caught.clone();
        event_loop("computes", move || async move {
            // Like a worker around its generator.
            let computed = std::panic::catch_unwind(|| blocking::sleep(3 * SECOND));
            flag.store(computed.is_err(), Ordering::Release);
            sleep(SECOND).await;
        });
        sim.advance(5 * SECOND);
        unreachable!("the wait has ended, caught: {caught:?}");
    }

    #[test]
    #[should_panic(expected = "the event has failed")]
    fn a_panic_of_an_event_ends_the_event_loop_that_computes() {
        let sim = Sim::start();
        sim.at(SECOND, || panic!("the event has failed"));
        sim.block_on(async { blocking::sleep(3 * SECOND) });
    }

    #[test]
    fn a_future_that_has_computed_is_done_when_the_clock_is_there() {
        let sim = Sim::start();
        let log = Shared::default();
        let other = log.clone();
        actor("other", move || async move {
            owned::sleep_until(crate::now() + SECOND).await;
            other.add("other");
        });
        sim.block_on(async { blocking::sleep(3 * SECOND) });
        assert_eq!(sim.elapsed(), 3 * SECOND);
        assert_eq!(log.take(), [(SECOND, "other")]);
    }

    // --- What a simulation cannot do ---

    #[test]
    #[should_panic(expected = "a task of a simulation cannot wait for a thread to end")]
    fn a_task_cannot_wait_for_a_thread_to_end() {
        let sim = Sim::start();
        let sleeper = actor("sleeps", || owned::sleep_until(crate::now() + SECOND));
        actor("joins", move || async move {
            let _ = sleeper.join();
        });
        sim.advance(SECOND);
    }

    #[test]
    fn a_task_may_ask_for_a_thread_that_has_ended() {
        let sim = Sim::start();
        let sleeper = actor("sleeps", || owned::sleep_until(crate::now() + SECOND));
        let joined = Arc::new(AtomicBool::new(false));
        let flag = joined.clone();
        actor("joins", move || async move {
            owned::sleep_until(crate::now() + 2 * SECOND).await;
            flag.store(sleeper.join().is_ok(), Ordering::Release);
        });
        sim.advance(2 * SECOND);
        assert!(joined.load(Ordering::Acquire));
    }

    #[test]
    fn another_thread_cannot_wait_for_a_thread_of_a_simulation() {
        let _sim = Sim::start();
        let sleeper = actor("sleeps", || owned::sleep_until(crate::now() + SECOND));
        let elsewhere = std::thread::spawn(move || sleeper.join());
        let panic = elsewhere.join().unwrap_err();
        let message = panic.downcast::<&str>().unwrap();
        assert!(
            message.contains("no other thread can wait for it to end"),
            "{message}"
        );
    }

    #[test]
    #[should_panic(expected = "`Sim::advance` is a wait of the thread of the simulation")]
    fn a_task_cannot_move_the_clock_like_the_thread() {
        let sim = Sim::start();
        sim.block_on(async { sim.advance(SECOND) });
    }

    #[test]
    #[should_panic(expected = "an event loop cannot be started in a task of a simulation")]
    fn an_event_loop_cannot_be_started_in_a_task() {
        let sim = Sim::start();
        sim.block_on(async { sim.block_on(async {}) });
    }

    /// Nobody would hand out what a thread of the pool has done.
    #[test]
    #[should_panic(expected = "the thread pool is needed but no worker thread is running")]
    fn a_thread_of_a_simulation_has_no_pool_of_threads() {
        let sim = Sim::start();
        event_loop("blocks", || async {
            let _ = compio::runtime::spawn_blocking(|| ()).await;
        });
        sim.advance(SECOND);
    }

    #[test]
    #[should_panic(expected = "gets no I/O done, and no timer of compio")]
    fn a_timer_of_compio_never_ends_in_a_thread_of_a_simulation() {
        let _sim = Sim::start();
        let waits = event_loop("waits for the real clock", || async {
            compio::time::sleep(MILLI).await;
        });
        let _ = waits.join();
    }

    #[test]
    #[should_panic(expected = "gets no I/O done, and no timer of compio")]
    fn io_of_a_thread_of_a_simulation_is_never_done() {
        let _sim = Sim::start();
        let waits = event_loop("waits for the kernel", || async {
            let (reader, _writer) = std::os::unix::net::UnixStream::pair().unwrap();
            let readable = compio::driver::op::PollOnce::new(
                std::rc::Rc::new(reader),
                compio::driver::op::Interest::Readable,
            );
            let _ = compio::runtime::submit(readable).await;
        });
        let _ = waits.join();
    }

    // --- Panics ---

    /// Has looked at the clock when it is dropped.
    struct LooksAtTheClock(Arc<AtomicBool>);

    impl Drop for LooksAtTheClock {
        fn drop(&mut self) {
            let _ = crate::now();
            self.0.store(true, Ordering::Release);
        }
    }

    thread_local! {
        static AT_THE_END_OF_THE_THREAD: RefCell<Option<LooksAtTheClock>> =
            const { RefCell::new(None) };
    }

    /// What a thread still owns when it ends may look at the clock after the
    /// simulation is gone, if that was never dropped.
    #[test]
    fn the_clock_can_be_asked_while_a_thread_with_a_simulation_ends() {
        let looked = Arc::new(AtomicBool::new(false));
        let guard = LooksAtTheClock(looked.clone());
        let thread = std::thread::spawn(move || {
            // What is made first is dropped last.
            AT_THE_END_OF_THE_THREAD.set(Some(guard));
            std::mem::forget(Sim::start());
        });
        thread.join().unwrap();
        assert!(looked.load(Ordering::Acquire));
    }

    /// The panic that a test ended with, if it did.
    fn panic_of(test: impl FnOnce()) -> Option<String> {
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(test)).err()?;
        let message = panic.downcast::<String>().map(|message| *message);
        Some(message.unwrap_or_else(|panic| panic.downcast::<&str>().unwrap().to_string()))
    }

    #[test]
    fn a_loop_that_owns_its_thread_and_panics_ends_like_a_thread() {
        let sim = Sim::start();
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = OnDrop(dropped.clone());
        let (done, outcome) = flume::unbounded();
        let fails = thread::spawn_owned(
            "fails".into(),
            move || async move {
                let _guard = guard;
                owned::sleep_until(crate::now() + SECOND).await;
                panic!("no more");
            },
            move |ended: thread::Outcome<()>| {
                let panic = ended.unwrap_err();
                done.send(*panic.downcast::<&str>().unwrap()).unwrap();
            },
        )
        .unwrap();
        sim.advance(2 * SECOND);
        assert_eq!(outcome.try_recv(), Ok("no more"));
        assert!(dropped.load(Ordering::Acquire), "what it owned is gone");
        assert_eq!(sim.actors(), 0);
        // How it ended was told. The thread itself has ended in order.
        fails.join().unwrap();
    }

    /// An event loop keeps the panic of a task for whoever waits for the task.
    #[test]
    fn a_task_that_panics_fails_whoever_waits_for_it_and_nobody_else() {
        let sim = Sim::start();
        let log = Shared::default();
        let worker = log.clone();
        let goes_on = event_loop("goes on", move || async move {
            compio::runtime::spawn(async { panic!("nobody waits for this") }).detach();
            let awaited = compio::runtime::spawn(async { panic!("somebody waits for this") });
            let panic = awaited.await.unwrap_err();
            worker.add(*panic.downcast::<&str>().unwrap());
            sleep(SECOND).await;
            worker.add("still there");
        });
        goes_on.join().unwrap();
        let expected = [
            (Duration::ZERO, "somebody waits for this"),
            (SECOND, "still there"),
        ];
        assert_eq!(log.take(), expected);
        assert_eq!(sim.elapsed(), SECOND);
    }

    #[test]
    fn a_panic_of_exited_is_raised_where_the_thread_of_the_simulation_waits() {
        let sim = Sim::start();
        let log = Shared::default();
        let other = log.clone();
        actor("other", move || async move {
            owned::sleep_until(crate::now() + 2 * SECOND).await;
            other.add("other");
        });
        let exited = |_: thread::Outcome<()>| panic!("nobody expected it to end");
        let main = || owned::sleep_until(crate::now() + SECOND);
        let ends = thread::spawn_owned("ends".into(), main, exited).unwrap();
        let panic = panic_of(|| sim.advance(3 * SECOND));
        assert_eq!(panic.as_deref(), Some("nobody expected it to end"));
        assert_eq!(sim.elapsed(), SECOND);
        // The thread has ended all the same, and the others go on.
        ends.join().unwrap();
        sim.advance(2 * SECOND);
        assert_eq!(log.take(), [(2 * SECOND, "other")]);
    }

    #[test]
    fn a_test_that_panics_ends_the_threads_of_its_simulation() {
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = OnDrop(dropped.clone());
        let panic = panic_of(move || {
            let sim = Sim::start();
            actor("forever", move || async move {
                let _guard = guard;
                loop {
                    owned::sleep_until(crate::now() + SECOND).await;
                }
            });
            event_loop("another", || sleep(10 * SECOND));
            sim.advance(5 * SECOND);
            panic!("the test has found something");
        });
        assert_eq!(panic.as_deref(), Some("the test has found something"));
        assert!(dropped.load(Ordering::Acquire));
        assert!(!super::is_active(), "the thread has its own clock again");
    }

    #[test]
    fn a_panic_in_the_event_loop_of_the_test_ends_its_tasks_and_threads() {
        let dropped = Arc::new(Mutex::new(Vec::new()));
        struct Named(&'static str, Arc<Mutex<Vec<&'static str>>>);
        impl Drop for Named {
            fn drop(&mut self) {
                self.1.lock().unwrap().push(self.0);
            }
        }
        let (of_task, of_thread) = (dropped.clone(), dropped.clone());
        let panic = panic_of(move || {
            super::run(async move {
                let task = Named("task", of_task);
                compio::runtime::spawn(async move {
                    let _task = task;
                    sleep(10 * SECOND).await;
                })
                .detach();
                let thread = Named("thread", of_thread);
                actor("forever", move || async move {
                    let _thread = thread;
                    loop {
                        owned::sleep_until(crate::now() + SECOND).await;
                    }
                });
                sleep(SECOND).await;
                panic!("the test has found something");
            })
        });
        assert_eq!(panic.as_deref(), Some("the test has found something"));
        assert_eq!(*dropped.lock().unwrap(), ["task", "thread"]);
        assert!(!super::is_active());
    }

    /// The limit of the clock is a failure of the test, wherever the clock is
    /// when it gets there.
    #[test]
    fn the_limit_of_the_clock_is_not_the_failure_of_the_thread_that_computes() {
        let sim = Sim::start().limit(10 * SECOND);
        let (told, outcome) = flume::unbounded();
        let exited = move |ended: thread::Outcome<()>| told.send(ended.is_ok()).unwrap();
        let main = || async { blocking::sleep(60 * SECOND) };
        let computes = thread::spawn_owned("computes".into(), main, exited).unwrap();
        // A wait without an end, so that the clock goes as far as the thread
        // computes.
        let (_never, nothing) = flume::unbounded::<()>();
        let panic = panic_of(|| {
            let _ = blocking::recv(&nothing);
        });
        let panic = panic.expect("the clock is at its limit");
        assert!(panic.contains("would pass its limit of 10s"), "{panic}");
        assert!(
            outcome.try_recv().is_err(),
            "nobody was told that it has failed"
        );
        assert!(computes.join().is_err(), "it did not end by itself");
        assert_eq!(sim.actors(), 0);
    }

    /// By the real clock: there is nothing to wait for by the simulated one.
    #[test]
    fn a_wait_for_the_world_outside_has_an_end() {
        let sim = Sim::start().patience(50 * MILLI);
        let (_never, rx) = flume::unbounded::<()>();
        let real = Instant::now();
        let panic = panic_of(|| {
            let _ = sim.block_on(rx.recv_async());
        });
        let panic = panic.expect("nothing comes");
        assert!(
            panic.contains("nothing has happened for 50ms by the real clock"),
            "{panic}"
        );
        assert!(real.elapsed() >= 50 * MILLI);
        assert_eq!(sim.elapsed(), Duration::ZERO);
    }

    #[test]
    fn what_another_thread_sends_to_a_thread_of_the_simulation_ends_the_wait() {
        let sim = Sim::start();
        let (tx, rx) = flume::unbounded();
        let (answer, answers) = flume::unbounded();
        actor("receives", move || async move {
            let received = owned::recv(&rx).await;
            answer.send(received).unwrap();
        });
        let sender = std::thread::spawn(move || {
            std::thread::sleep(30 * MILLI);
            tx.send(7).unwrap();
        });
        let received = sim.block_on(answers.recv_async());
        assert_eq!(received, Ok(Ok(7)));
        assert_eq!(sim.elapsed(), Duration::ZERO);
        sender.join().unwrap();
    }

    // --- A thread that does not wait ---

    /// As a timer does that has more to hand out than it has time for.
    #[test]
    fn a_thread_that_never_waits_because_it_is_behind_is_found() {
        let sim = Sim::start()
            .read_cost(Duration::from_micros(1))
            .turn_cost(10 * MILLI);
        let log = Shared::default();
        let other = log.clone();
        actor("other", move || async move {
            owned::sleep_until(crate::now() + MILLI).await;
            other.add("other");
        });
        actor("timer", || async {
            let mut due = crate::now();
            loop {
                // A round is due every 100 ns, and looking at the clock takes
                // ten times as long: the wait is over before it begins.
                due += Duration::from_nanos(100);
                if crate::now() < due {
                    owned::sleep_until(due).await;
                }
            }
        });
        let panic = panic_of(|| sim.advance(SECOND)).expect("the timer never waits");
        let expected = "`timer` has spent 10ms on looking at the clock, at 1µs a look \
                        (`Sim::read_cost`), without waiting for anything, and is 10ms ahead of \
                        the clock";
        assert!(panic.starts_with(expected), "{panic}");
        // Nobody else has had a turn since.
        assert_eq!(sim.elapsed(), Duration::ZERO);
        assert_eq!(log.take(), []);
    }

    #[test]
    fn a_thread_that_polls_the_clock_without_waiting_is_found() {
        let sim = Sim::start();
        actor("other", || owned::sleep_until(crate::now() + SECOND));
        let exited = |_: thread::Outcome<()>| panic!("the thread has not failed, the test has");
        let main = || async {
            let end = crate::now() + SECOND;
            while crate::now() < end {
                std::hint::spin_loop();
            }
        };
        thread::spawn_owned("spins".into(), main, exited).unwrap();
        let panic = panic_of(|| sim.advance(2 * SECOND)).expect("the clock stands still");
        let expected = "`spins` has slept, or looked at a clock that stands still for it, \
                        1000000 times without waiting for anything, and is 0ns ahead of the \
                        clock";
        assert!(panic.starts_with(expected), "{panic}");
        assert_eq!(sim.elapsed(), Duration::ZERO);
    }

    #[test]
    fn a_thread_that_only_computes_is_found() {
        let sim = Sim::start().looks(100);
        actor("other", || owned::sleep_until(crate::now() + SECOND));
        event_loop("computes", || async {
            loop {
                blocking::sleep(MILLI);
            }
        });
        let panic = panic_of(|| sim.advance(2 * SECOND)).expect("its turn has no end");
        let expected = "`computes` has slept, or looked at a clock that stands still for it, \
                        100 times without waiting for anything, and is 100ms ahead of the clock";
        assert!(panic.starts_with(expected), "{panic}");
    }

    /// Like the timer when it is told to stop and has a second to hand out what
    /// is overdue.
    #[test]
    fn a_thread_that_gives_up_after_some_time_is_left_alone() {
        let sim = Sim::start().read_cost(100 * Duration::from_micros(1));
        let other = actor("other", || owned::sleep_until(crate::now() + MILLI));
        let (done, looks) = flume::unbounded();
        actor("flushes", move || async move {
            let end = crate::now() + SECOND;
            let mut looks = 1;
            loop {
                looks += 1;
                if crate::now() >= end {
                    break;
                }
            }
            done.send(looks).unwrap();
        });
        other.join().unwrap();
        // The look that found the end is one more than fit into the second.
        assert_eq!(looks.try_recv(), Ok(10_001));
        assert_eq!(sim.elapsed(), MILLI);
    }

    #[test]
    fn the_looks_of_a_thread_are_counted_for_each_turn() {
        let sim = Sim::start().looks(10);
        let looks = actor("looks", || async {
            for _ in 0..100 {
                for _ in 0..9 {
                    let _ = crate::now();
                }
                // The tenth look.
                owned::sleep_until(crate::now() + MILLI).await;
            }
        });
        looks.join().unwrap();
        assert_eq!(sim.elapsed(), 100 * MILLI);
    }
}
