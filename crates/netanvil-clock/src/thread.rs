//! Threads that a simulation can run on its own thread.
//!
//! The engine starts its threads here. In a normal build, and on a thread that
//! is not in a simulation, these functions start a thread of the system. Called
//! on a thread with a simulated clock (feature `sim`), they start an *actor* on
//! that thread instead: a task that stands for the thread, and runs while the
//! thread of the simulation waits. [`sim`](crate::sim) says how actors take
//! turns, and what they cannot do.
//!
//! What a thread runs is given as a function that makes a future, so that the
//! same code can be a task. There are two kinds:
//!
//! - [`spawn_owned`]: a loop that owns its thread and only waits through
//!   [`owned`](crate::owned). On a thread of the system the future is run by
//!   [`run_owned`](crate::run_owned), where each of its waits keeps the thread.
//!   As an actor it is polled again when one of its waits has ended. It has no
//!   event loop in either case.
//! - [`spawn_event_loop`]: a thread with an event loop of compio, which is
//!   built on that thread. An actor gets its event loop from the simulation
//!   instead: one that is never asked for I/O, and has no pool of threads.
//!
//! The same call does either, so the code that starts threads does not know of
//! simulations:
//!
//! ```
//! use std::time::Duration;
//! use netanvil_clock::{sim::Sim, sleep, thread};
//!
//! // Without this line, a thread of the system would sleep for an hour.
//! let sim = Sim::start();
//! let worker = thread::spawn_event_loop(
//!     "worker".into(),
//!     compio::runtime::Runtime::new,
//!     || async {
//!         let task = compio::runtime::spawn(sleep(Duration::from_secs(3600)));
//!         task.await.unwrap();
//!     },
//!     |ended: thread::Outcome<std::io::Result<()>>| ended.unwrap().unwrap(),
//! )
//! .unwrap();
//! worker.join().unwrap();
//! assert_eq!(sim.elapsed(), Duration::from_secs(3600));
//! ```
//!
//! # What an actor has in common with a thread
//!
//! - `main` is called once, when the thread begins, and makes the future.
//! - `exited` is told how the future ended, with what it returned or what it
//!   panicked with, when everything that the thread owned is gone: its tasks
//!   and its event loop.
//! - The [`JoinHandle`] tells whether the thread has ended, and waits for it.
//!
//! # Where an actor differs
//!
//! - `main`, the future and `exited` all run on the thread that has called the
//!   function here.
//! - `exited` runs where the thread of the simulation waits. If it panics,
//!   that wait panics, so `|ended| ended.unwrap()` makes a panic of the actor
//!   the failure of the test.
//! - An actor does not outlive its simulation. One that is left when the
//!   simulation ends is dropped without `exited` being told, and its
//!   [`JoinHandle::join`] gives an error.
//! - Only the thread of the simulation can wait for an actor to end, and not
//!   in a task: [`JoinHandle::join`] panics elsewhere.

use std::future::Future;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};

use compio::runtime::Runtime;

/// How a thread ended: with what its future returned, or with what it panicked
/// with.
pub type Outcome<T> = std::thread::Result<T>;

/// What is kept of a thread that was started here.
pub struct JoinHandle(Inner);

enum Inner {
    Thread(std::thread::JoinHandle<()>),
    #[cfg(feature = "sim")]
    Actor(crate::sim::ActorHandle),
}

impl JoinHandle {
    /// Whether the thread has ended. An actor has also ended when its
    /// simulation has.
    pub fn is_finished(&self) -> bool {
        match &self.0 {
            Inner::Thread(thread) => thread.is_finished(),
            #[cfg(feature = "sim")]
            Inner::Actor(actor) => actor.is_finished(),
        }
    }

    /// Wait until the thread has ended. How its future ended was told to
    /// `exited`; an error here means that there was more to it.
    ///
    /// For an actor this is a wait of the thread of the simulation: everything
    /// else goes on meanwhile. An error means that the simulation has ended
    /// before the actor.
    ///
    /// # Panics
    ///
    /// For an actor that has not ended, on any other thread than that of its
    /// simulation, and in a task of the simulation: the actor could not go on
    /// while they wait.
    pub fn join(self) -> std::thread::Result<()> {
        match self.0 {
            Inner::Thread(thread) => thread.join(),
            #[cfg(feature = "sim")]
            Inner::Actor(actor) => actor.join(),
        }
    }
}

/// Start a thread for a loop that only waits through [`owned`](crate::owned).
/// `main` is called on the new thread and makes the future of the loop.
/// `exited` is called there when the loop has ended.
pub fn spawn_owned<F, Fut, X>(name: String, main: F, exited: X) -> io::Result<JoinHandle>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future + 'static,
    Fut::Output: 'static,
    X: FnOnce(Outcome<Fut::Output>) + Send + 'static,
{
    #[cfg(feature = "sim")]
    if crate::sim::is_active() {
        let actor = crate::sim::spawn_actor(&name, false, main, exited);
        return Ok(JoinHandle(Inner::Actor(actor)));
    }
    let thread = std::thread::Builder::new().name(name).spawn(move || {
        // Unwind safety: everything the loop owns is dropped by unwinding.
        exited(catch_unwind(AssertUnwindSafe(|| crate::run_owned(main()))));
    })?;
    Ok(JoinHandle(Inner::Thread(thread)))
}

/// Start a thread with an event loop of compio. `build_runtime` makes the loop
/// on the new thread, and `main` the future that it runs. `exited` is called
/// there when the future has ended and the loop is gone, or if the loop could
/// not be built.
///
/// An actor gets the event loop of its simulation; `build_runtime` is not
/// called then.
pub fn spawn_event_loop<B, F, Fut, X>(
    name: String,
    build_runtime: B,
    main: F,
    exited: X,
) -> io::Result<JoinHandle>
where
    B: FnOnce() -> io::Result<Runtime> + Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future + 'static,
    Fut::Output: 'static,
    X: FnOnce(Outcome<io::Result<Fut::Output>>) + Send + 'static,
{
    #[cfg(feature = "sim")]
    if crate::sim::is_active() {
        let exited = move |outcome: Outcome<Fut::Output>| exited(outcome.map(Ok));
        let actor = crate::sim::spawn_actor(&name, true, main, exited);
        return Ok(JoinHandle(Inner::Actor(actor)));
    }
    let thread = std::thread::Builder::new().name(name).spawn(move || {
        let run = || -> io::Result<Fut::Output> { Ok(build_runtime()?.block_on(main())) };
        // Unwind safety: everything the tasks own is dropped by unwinding.
        exited(catch_unwind(AssertUnwindSafe(run)));
    })?;
    Ok(JoinHandle(Inner::Thread(thread)))
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::Duration;

    use compio::runtime::Runtime;

    use super::{spawn_event_loop, spawn_owned, Outcome};
    use crate::owned;

    const SHORT: Duration = Duration::from_millis(5);

    #[test]
    fn a_loop_that_owns_its_thread_gets_a_thread_of_the_system() {
        let here = std::thread::current().id();
        let (tx, rx) = flume::unbounded::<u32>();
        let (done, outcome) = flume::unbounded();
        let thread = spawn_owned(
            "owned".into(),
            move || async move {
                let mut sum = 0;
                while let Ok(n) = owned::recv(&rx).await {
                    owned::sleep_until(crate::now() + SHORT).await;
                    sum += n;
                }
                let name = std::thread::current().name().map(String::from);
                (sum, std::thread::current().id(), name)
            },
            move |ended| done.send(ended.unwrap()).unwrap(),
        )
        .unwrap();
        tx.send(3).unwrap();
        tx.send(4).unwrap();
        drop(tx);
        let (sum, there, name) = outcome.recv().unwrap();
        thread.join().unwrap();
        assert_eq!(sum, 7);
        assert_ne!(there, here);
        assert_eq!(name.as_deref(), Some("owned"));
    }

    #[test]
    fn an_event_loop_is_built_on_its_thread() {
        let (done, outcome) = flume::unbounded();
        let thread = spawn_event_loop(
            "loop".into(),
            Runtime::new,
            || async {
                let task = compio::runtime::spawn(async {
                    crate::sleep(SHORT).await;
                    std::thread::current().id()
                });
                task.await.unwrap()
            },
            move |ended| done.send(ended.unwrap().unwrap()).unwrap(),
        )
        .unwrap();
        let there = outcome.recv().unwrap();
        thread.join().unwrap();
        assert_ne!(there, std::thread::current().id());
    }

    #[test]
    fn how_a_thread_failed_is_told() {
        let (done, outcome) = flume::unbounded();
        let no_loop = done.clone();
        let thread = spawn_event_loop(
            "no loop".into(),
            || Err(io::Error::other("no ring")),
            || async { unreachable!("nothing runs without an event loop") },
            move |ended: Outcome<io::Result<()>>| {
                let error = ended.unwrap().unwrap_err();
                no_loop.send(error.to_string()).unwrap();
            },
        )
        .unwrap();
        assert_eq!(outcome.recv().unwrap(), "no ring");
        thread.join().unwrap();

        let thread = spawn_owned(
            "panics".into(),
            || async { panic!("no more") },
            move |ended: Outcome<()>| {
                let panic = ended.unwrap_err();
                done.send(panic.downcast::<&str>().unwrap().to_string())
                    .unwrap();
            },
        )
        .unwrap();
        assert_eq!(outcome.recv().unwrap(), "no more");
        assert!(thread.join().is_ok(), "the panic was caught and told");
    }
}
