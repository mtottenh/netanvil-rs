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
//!
//! # Several threads in one
//!
//! What would be a thread of its own can run on the thread of the simulation
//! instead: start it with [`thread::spawn_owned`](crate::thread::spawn_owned)
//! or [`thread::spawn_event_loop`](crate::thread::spawn_event_loop) on a
//! simulated thread. It becomes an *actor*: an event loop of compio of its own,
//! with the future of the thread as its root task. Actors take turns, one task
//! a turn, in the order in which they were started, whenever the thread of the
//! simulation waits at its root: in a blocking wait, in [`Sim::advance`], in
//! [`Sim::block_on`]. The clock moves when none of them can go on.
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
//! A blocking sleep *in a turn* does not move the clock for all: it means that
//! this actor computes for so long. Its own clock is ahead by that much for the
//! rest of the turn, and it gets no other turn before the clock is there
//! ([`catch_up`](crate::catch_up) waits for that). That is how a test says that
//! a thread is stuck, or what a piece of work costs.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::Future;
use std::marker::PhantomData;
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

/// Turns to take before the event loops look for finished I/O again.
const TASKS_PER_LOOK: u32 = 64;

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
    /// A task waits for this instant.
    Wake(Waker),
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
    /// The place of the actor that is asked first for the next turn.
    next_turn: Cell<usize>,
    /// Turns since the clock has moved, their limit, and who had the last one.
    turns: Cell<u32>,
    most_turns: Cell<u32>,
    last_name: RefCell<Option<Rc<str>>>,
}

/// What would be a thread: an event loop with its tasks.
struct Actor {
    name: Rc<str>,
    /// Gone when the actor has ended.
    runtime: RefCell<Option<Runtime>>,
    /// Whether its event loop is asked for finished I/O.
    io: bool,
    /// It computes until then: its own clock is there already, and it gets no
    /// turn before the clock of the simulation is.
    busy_until: Cell<Instant>,
    marker: Rc<Marker>,
    marker_task: RefCell<Option<compio::runtime::JoinHandle<()>>>,
    /// Looks whether the root task has ended. If so, returns what tells its
    /// outcome to whoever started the actor.
    root: RefCell<Option<Root>>,
    life: Arc<Life>,
}

type Root = Box<dyn FnMut() -> Option<Box<dyn FnOnce()>>>;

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

fn current() -> Option<Rc<State>> {
    if !ACTIVE.get() {
        return None;
    }
    CURRENT.with_borrow(Clone::clone)
}

fn expect_current() -> Rc<State> {
    current().expect("this thread is not on a simulated clock")
}

/// The turn of an actor, until this is dropped.
struct Turn<'a> {
    state: &'a State,
    before: Option<Rc<Actor>>,
}

impl<'a> Turn<'a> {
    fn of(state: &'a State, actor: &Rc<Actor>) -> Self {
        let before = state.current.replace(Some(actor.clone()));
        Self { state, before }
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.state.current.replace(self.before.take());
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

    /// What the code that is tested sees.
    fn read(&self) -> Instant {
        let now = self.local_now();
        let cost = self.read_cost.get();
        if !cost.is_zero() && (self.is_alone() || !self.keep_busy(cost)) {
            self.set(now + cost);
        }
        now
    }

    /// Whether the code that runs is a task of the only actor. Nobody else
    /// could do anything while it computes.
    fn is_alone(&self) -> bool {
        self.in_turn() && self.actors.borrow().len() == 1
    }

    /// In a turn: the actor computes for this long from now on. Not in a turn:
    /// false.
    ///
    /// With other actors, the clock of this one is ahead of theirs from now on,
    /// and it gets no turn until they are there. What they do meanwhile, and
    /// what is scheduled, it only sees in its next turn, where a thread would
    /// see it as soon as it looks: an approximation. An actor that is alone
    /// needs none. The clock moves at once, and what is scheduled until then
    /// happens on the way, each at its instant.
    fn keep_busy(&self, duration: Duration) -> bool {
        let Some(actor) = self.current.borrow().clone() else {
            return false;
        };
        let from = self.now.get().max(actor.busy_until.get());
        // Forever is past the limit of the clock, where the simulation ends.
        let forever = self.started + self.limit.get() + Duration::from_secs(1);
        let until = from.checked_add(duration).unwrap_or(forever).max(from);
        actor.busy_until.set(until);
        if self.actors.borrow().len() == 1 {
            // What happens is nobody's turn, and if it waits, this actor gets
            // none: it computes.
            let _turn = Turn {
                state: self,
                before: self.current.replace(None),
            };
            while self.step(Some(until)) {}
            self.set(until);
        }
        true
    }

    /// When the next thing is due.
    fn next_due(&self) -> Option<Instant> {
        self.due.borrow().keys().next().map(|(at, _)| *at)
    }

    /// When the first of the actors that compute is free again.
    fn next_free(&self) -> Option<Instant> {
        let now = self.now.get();
        let actors = self.actors.borrow();
        let busy = actors.iter().map(|actor| actor.busy_until.get());
        busy.filter(|until| *until > now).min()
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
            Due::Wake(waker) => waker.wake(),
            Due::Event(event) => event(),
            Due::Repeat(interval, mut event) => {
                event();
                self.schedule(at + interval, Due::Repeat(interval, event));
            }
        }
        true
    }

    fn add_actor(&self, name: &str, io: bool) -> Rc<Actor> {
        let runtime = Runtime::builder()
            // One task for each call of `run`, so that actors take turns and a
            // turn tells whether a task was waiting.
            .event_interval(1)
            .build()
            .expect("cannot create runtime");
        let marker = Rc::new(Marker::default());
        let marker_task = runtime.spawn(MarkerTask(marker.clone()));
        let actor = Rc::new(Actor {
            name: name.into(),
            runtime: RefCell::new(Some(runtime)),
            io,
            busy_until: Cell::new(self.now.get()),
            marker,
            marker_task: RefCell::new(Some(marker_task)),
            root: RefCell::new(None),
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
        self.actors
            .borrow_mut()
            .retain(|other| !Rc::ptr_eq(other, actor));
        actor.root.borrow_mut().take();
        drop(actor.marker_task.borrow_mut().take());
        let runtime = actor.runtime.borrow_mut().take();
        // What the tasks own is dropped here, and may look at the clock.
        drop(runtime);
        let _ =
            actor
                .life
                .state
                .compare_exchange(RUNNING, how, Ordering::AcqRel, Ordering::Acquire);
    }

    /// Let the actor run one task. Whether it had one, or has more.
    fn turn(&self, actor: &Rc<Actor>) -> bool {
        let Some(runtime) = actor.runtime.borrow().clone() else {
            return false;
        };
        // Behind everything that is waiting for a turn.
        if let Some(waker) = actor.marker.waker.borrow_mut().take() {
            waker.wake();
        }
        actor.marker.had_turn.set(false);
        let more = {
            let _turn = Turn::of(self, actor);
            runtime.enter(|| runtime.run())
        };
        drop(runtime);
        let ran = !actor.marker.had_turn.get();
        if ran {
            *self.last_name.borrow_mut() = Some(actor.name.clone());
        }
        let ended = actor.root.borrow_mut().as_mut().and_then(|root| root());
        if let Some(tell) = ended {
            self.end_actor(actor, ENDED);
            tell();
            return true;
        }
        ran || more
    }

    /// The turn of the next actor that has a task to run and does not compute.
    /// False if there is none.
    fn turn_next(&self) -> bool {
        let count = self.actors.borrow().len();
        let first = self.next_turn.get();
        for offset in 0..count {
            let place = (first + offset) % count;
            // Actors come and go during turns.
            let Some(actor) = self.actors.borrow().get(place).cloned() else {
                continue;
            };
            if actor.busy_until.get() > self.now.get() {
                continue;
            }
            if self.turn(&actor) {
                // The place of an actor that has ended is that of the next one.
                let ended = actor.runtime.borrow().is_none();
                self.next_turn.set(if ended { place } else { place + 1 });
                return true;
            }
        }
        false
    }

    /// The event loops that do I/O.
    fn io_runtimes(&self) -> Vec<Runtime> {
        let actors = self.actors.borrow();
        let with_io = actors.iter().filter(|actor| actor.io);
        with_io
            .filter_map(|actor| actor.runtime.borrow().clone())
            .collect()
    }

    /// Look for finished I/O without waiting. False if no actor does any.
    fn look_for_io(&self) -> bool {
        let runtimes = self.io_runtimes();
        for runtime in &runtimes {
            runtime.poll_with(Some(Duration::ZERO));
        }
        !runtimes.is_empty()
    }

    /// Nothing is due and no task can run: only the world outside (I/O, another
    /// thread) can go on from here.
    fn wait_for_outside(&self) {
        let runtimes = self.io_runtimes();
        match runtimes.as_slice() {
            [] => panic!(
                "the thread would wait forever: nothing is there to wait for, nothing is \
                 scheduled, and no task can run"
            ),
            [only] => only.poll(),
            several => {
                for runtime in several {
                    runtime.poll_with(Some(Duration::from_millis(1)));
                }
            }
        }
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
        let mut looked = false;
        let mut turns_since_look = 0;
        loop {
            let again = match check() {
                Check::Done(found) => return Some(found),
                Check::Again => true,
                Check::Idle => false,
            };
            if self.turn_next() || again {
                self.count_turn();
                looked = false;
                turns_since_look += 1;
                if turns_since_look >= TASKS_PER_LOOK {
                    // Tasks that keep each other busy must not keep I/O out.
                    turns_since_look = 0;
                    self.look_for_io();
                }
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
    pub fn advance(&self, by: Duration) {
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
        let actor = state.add_actor("block_on", true);
        let _end = EndActor {
            state,
            actor: &actor,
        };
        let runtime = actor.runtime.borrow().clone().expect("just started");
        let main = Arc::new(MainWaker {
            woken: AtomicBool::new(true),
            thread: std::thread::current().id(),
            driver: runtime.waker(),
        });
        let waker = Waker::from(main.clone());
        let mut cx = Context::from_waker(&waker);
        let mut future = pin!(future);
        let output = state.run_world(None, || {
            let computes = actor.busy_until.get() > state.now.get();
            if computes || !main.woken.swap(false, Ordering::AcqRel) {
                return Check::Idle;
            }
            *state.last_name.borrow_mut() = Some(actor.name.clone());
            let _turn = Turn::of(state, &actor);
            match runtime.enter(|| future.as_mut().poll(&mut cx)) {
                Poll::Ready(output) => Check::Done(output),
                // It may have started I/O that is finished already, and has to
                // be looked for before the clock moves.
                Poll::Pending => Check::Again,
            }
        });
        output.expect("a wait without a deadline has found what it waited for")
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
    CURRENT.with_borrow(|state| state.as_ref().map(|state| state.read()))
}

/// Whether the event loop that runs the caller is asked for finished I/O: the
/// one of [`Sim::block_on`] is, those of threads that a simulation pretends to
/// have are not.
pub(crate) fn event_loop_has_io() -> bool {
    match current() {
        Some(state) => state.current.borrow().as_ref().is_none_or(|actor| actor.io),
        None => true,
    }
}

/// Whether the caller is a task of an actor, which can wait without keeping
/// the thread.
pub(crate) fn in_turn() -> bool {
    ACTIVE.get() && CURRENT.with_borrow(|state| state.as_ref().is_some_and(|s| s.in_turn()))
}

pub(crate) fn sleep(duration: Duration) -> bool {
    let Some(state) = current() else {
        wait_by_the_real_clock();
        return false;
    };
    if state.keep_busy(duration) {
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

/// Start an actor on the simulation of this thread: `main` makes the future
/// that is its root task, and `exited` is told how that ended, after the tasks
/// of the actor are gone.
pub(crate) fn spawn_actor<F, Fut, X>(name: &str, main: F, exited: X) -> ActorHandle
where
    F: FnOnce() -> Fut + 'static,
    Fut: Future + 'static,
    Fut::Output: 'static,
    X: FnOnce(std::thread::Result<Fut::Output>) + 'static,
{
    let state = expect_current();
    let actor = state.add_actor(name, false);
    let runtime = actor.runtime.borrow().clone().expect("just started");
    // compio catches what the task panics with.
    let mut task = Some(runtime.spawn(async move { main().await }));
    let mut exited = Some(exited);
    *actor.root.borrow_mut() = Some(Box::new(move || {
        if !task.as_ref()?.is_finished() {
            return None;
        }
        let mut finished = task.take()?;
        let mut cx = Context::from_waker(Waker::noop());
        let Poll::Ready(outcome) = Pin::new(&mut finished).poll(&mut cx) else {
            unreachable!("a finished task has its output");
        };
        let exited = exited.take()?;
        Some(Box::new(move || exited(outcome)) as Box<dyn FnOnce()>)
    }));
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
            let state = state.expect("only the thread of its simulation can wait for an actor");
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
        // By the clock of the simulation: an actor that is ahead of it waits
        // until the others are there too.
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

    /// Start an actor. If it panics, so does the wait of the test during which
    /// it does.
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
                || -> std::io::Result<compio::runtime::Runtime> {
                    panic!("the simulation has the event loop")
                },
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
        actor("busy", move || async move {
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
        let fails = thread::spawn_owned(
            "fails".into(),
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
            move |ended: thread::Outcome<()>| {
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
}
