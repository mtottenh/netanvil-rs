//! The clock of the threads that send requests.
//!
//! The timer thread, the coordinator, the I/O workers and what runs on them ask
//! here what time it is, and wait here: [`now`], [`sleep_until`], [`timeout`]
//! and, for threads without an event loop, what is in [`blocking`]. In a normal
//! build each of these is the call it stands for (`Instant::now()`, a timer of
//! compio, a wait on a channel), and costs nothing more.
//!
//! With the feature `sim`, a test can put its thread on a simulated clock
//! ([`sim::Sim`]). Then time only passes when the thread waits, and it passes
//! at once: a wait ends at the moment at which the next thing is due. So a test
//! of ten seconds takes as long as its code needs, the same instants pass on
//! every machine, and what the test counts is exact.
//!
//! A thread that is not in a simulation gets the real clock, with or without
//! the feature. The clock belongs to the thread, like everything else on the
//! hot path.

use std::future::{pending, poll_fn, Future};
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

#[cfg(feature = "sim")]
pub mod sim;
pub mod thread;

/// What time it is for this thread.
#[inline]
pub fn now() -> Instant {
    #[cfg(feature = "sim")]
    if let Some(now) = sim::now() {
        return now;
    }
    Instant::now()
}

/// Whether the clock of this thread is a simulated one. That only moves when the
/// thread waits, so polling for an instant would never end.
#[inline]
pub fn is_simulated() -> bool {
    #[cfg(feature = "sim")]
    return sim::is_active();
    #[cfg(not(feature = "sim"))]
    false
}

/// Whether the caller is a task of a simulation: of a thread that was started
/// on a simulated clock, or of the event loop of [`sim::Sim::block_on`].
///
/// The thread is not its own then. It cannot wait for a message like a thread
/// ([`blocking::recv`] and the like), because nobody could send one meanwhile,
/// and it cannot wait for threads that it has started. What does that has to
/// run on the thread of the simulation itself.
#[inline]
pub fn is_simulated_task() -> bool {
    #[cfg(feature = "sim")]
    return sim::in_turn();
    #[cfg(not(feature = "sim"))]
    false
}

/// Whether the event loop of this thread hands out what the kernel has
/// finished. Not that of a thread which a simulation only pretends to have
/// started ([`thread::spawn_event_loop`] on a simulated clock): its tasks wait for
/// each other and for the clock, and an operation of the kernel would never be
/// done for them.
#[inline]
pub fn event_loop_has_io() -> bool {
    #[cfg(feature = "sim")]
    return sim::event_loop_has_io();
    #[cfg(not(feature = "sim"))]
    true
}

/// How long ago `earlier` was, or nothing if it is still to come. Instead of
/// `earlier.elapsed()`, which asks the real clock.
#[inline]
pub fn since(earlier: Instant) -> Duration {
    now().saturating_duration_since(earlier)
}

/// Let the other tasks of this thread run for this long. Forever, if the end
/// cannot be represented.
pub async fn sleep(duration: Duration) {
    match now().checked_add(duration) {
        Some(deadline) => sleep_until(deadline).await,
        None => pending().await,
    }
}

/// Let the other tasks of this thread run until `deadline`. Done at once if
/// that is not in the future.
pub async fn sleep_until(deadline: Instant) {
    #[cfg(feature = "sim")]
    if let Some(sleep) = sim::Sleep::until(deadline) {
        return sleep.await;
    }
    compio::time::sleep_until(deadline).await
}

/// The time that a [`timeout`] allowed is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Elapsed;

impl std::fmt::Display for Elapsed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the time is over")
    }
}

impl std::error::Error for Elapsed {}

/// Run `future` until it is done, or for this long. If both are the case when
/// this is looked at, the future counts.
pub async fn timeout<F: Future>(duration: Duration, future: F) -> Result<F::Output, Elapsed> {
    let mut future = pin!(future);
    let mut sleep = pin!(sleep(duration));
    poll_fn(|cx| match future.as_mut().poll(cx) {
        Poll::Ready(output) => Poll::Ready(Ok(output)),
        Poll::Pending => sleep.as_mut().poll(cx).map(|()| Err(Elapsed)),
    })
    .await
}

/// Run `future` until it is done, or until `deadline`. If both are the case
/// when this is looked at, the future counts.
pub async fn timeout_at<F: Future>(deadline: Instant, future: F) -> Result<F::Output, Elapsed> {
    let mut future = pin!(future);
    let mut sleep = pin!(sleep_until(deadline));
    poll_fn(|cx| match future.as_mut().poll(cx) {
        Poll::Ready(output) => Poll::Ready(Ok(output)),
        Poll::Pending => sleep.as_mut().poll(cx).map(|()| Err(Elapsed)),
    })
    .await
}

/// Wait until the clock is where this thread is already.
///
/// On a real clock that is always the case, and this is done at once. In a
/// simulation, a task of an actor that has computed for a while (a blocking
/// sleep in its turn) is ahead of the clock by that time. What it sends now,
/// the others would see too early: they get their turns first. After this,
/// they have had them.
pub async fn catch_up() {
    #[cfg(feature = "sim")]
    if let Some(sleep) = sim::Sleep::until_caught_up() {
        sleep.await
    }
}

/// Run a loop that owns its thread: a future whose only waits are those of
/// [`owned`]. On a thread of the system these keep the thread, so the future is
/// done when it has been polled once, and that is all this does.
///
/// # Panics
///
/// If the future waits for anything else. Also in a task of a simulation, where
/// those waits do not keep the thread: there, await the future.
pub fn run_owned<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut cx) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!(
            "a loop that owns its thread waited for something else than `netanvil_clock::owned`              offers, or was run in a task of a simulation"
        ),
    }
}

/// The waits of a loop that owns its thread, such as the timer thread, written
/// as futures so that the same loop can be a task of a simulation.
///
/// On a thread of the system, and at the root of a simulation, each of these is
/// its namesake in [`blocking`]: it keeps the thread until it is over, and is
/// ready when it is first polled. So a loop that only waits here is run by
/// [`run_owned`], and costs what it would cost with the blocking calls.
///
/// In a task of an actor of a simulation ([`sim`]), they wait as tasks do, and
/// the other actors go on.
pub mod owned {
    use std::time::Instant;

    use flume::{Receiver, RecvError, RecvTimeoutError};

    use crate::blocking;

    /// Do nothing until `deadline`.
    pub async fn sleep_until(deadline: Instant) {
        #[cfg(feature = "sim")]
        if crate::sim::in_turn() {
            return crate::sleep_until(deadline).await;
        }
        blocking::sleep_until(deadline)
    }

    /// Wait for a message without an end.
    pub async fn recv<T>(rx: &Receiver<T>) -> Result<T, RecvError> {
        #[cfg(feature = "sim")]
        if crate::sim::in_turn() {
            return rx.recv_async().await;
        }
        blocking::recv(rx)
    }

    /// Wait for a message until `deadline`. If both have come when this is
    /// looked at, the message counts.
    pub async fn recv_deadline<T>(
        rx: &Receiver<T>,
        deadline: Instant,
    ) -> Result<T, RecvTimeoutError> {
        #[cfg(feature = "sim")]
        if crate::sim::in_turn() {
            let received = crate::timeout_at(deadline, rx.recv_async()).await;
            return match received {
                Ok(Ok(message)) => Ok(message),
                Ok(Err(RecvError::Disconnected)) => Err(RecvTimeoutError::Disconnected),
                Err(crate::Elapsed) => Err(RecvTimeoutError::Timeout),
            };
        }
        blocking::recv_deadline(rx, deadline)
    }
}

/// Waits that keep the whole thread. For the threads without an event loop: the
/// timer thread and the coordinator.
///
/// In a simulation, such a wait is where time passes for the thread: what a
/// test has scheduled until the end of the wait happens during it, in order,
/// and the threads that were started on this one ([`thread`]) go on.
///
/// A task of a simulation cannot keep the thread like that. There, a sleep
/// means that the thread of the task computes for so long ([`catch_up`]), and
/// a wait for a message takes one that is there, or panics.
pub mod blocking {
    use std::time::{Duration, Instant};

    use flume::{Receiver, RecvError, RecvTimeoutError};

    /// Do nothing for this long.
    pub fn sleep(duration: Duration) {
        #[cfg(feature = "sim")]
        if crate::sim::sleep(duration) {
            return;
        }
        std::thread::sleep(duration);
    }

    /// Do nothing until `deadline`.
    pub fn sleep_until(deadline: Instant) {
        sleep(deadline.saturating_duration_since(crate::now()));
    }

    /// Wait for a message without an end.
    pub fn recv<T>(rx: &Receiver<T>) -> Result<T, RecvError> {
        #[cfg(feature = "sim")]
        if let Some(received) = crate::sim::recv(rx) {
            return received;
        }
        rx.recv()
    }

    /// Wait for a message until `deadline`.
    pub fn recv_deadline<T>(rx: &Receiver<T>, deadline: Instant) -> Result<T, RecvTimeoutError> {
        #[cfg(feature = "sim")]
        if let Some(received) = crate::sim::recv_deadline(rx, deadline) {
            return received;
        }
        rx.recv_deadline(deadline)
    }

    /// Wait for a message for this long.
    pub fn recv_timeout<T>(rx: &Receiver<T>, timeout: Duration) -> Result<T, RecvTimeoutError> {
        match crate::now().checked_add(timeout) {
            Some(deadline) => recv_deadline(rx, deadline),
            None => recv(rx).map_err(|RecvError::Disconnected| RecvTimeoutError::Disconnected),
        }
    }

    /// What [`recv_either`] got, and from where. An error if nothing can come
    /// from there any more.
    #[derive(Debug)]
    pub enum Either<A, B> {
        First(Result<A, RecvError>),
        Second(Result<B, RecvError>),
    }

    /// Wait until `deadline` for a message from one of two channels, of which
    /// each may be missing. `None` if the time is over.
    ///
    /// Without any channel, this sleeps. A channel that nobody can send to any
    /// more is reported at once, each time: leave it out from then on.
    pub fn recv_either<A, B>(
        first: Option<&Receiver<A>>,
        second: Option<&Receiver<B>>,
        deadline: Instant,
    ) -> Option<Either<A, B>> {
        #[cfg(feature = "sim")]
        if let Some(received) = crate::sim::recv_either(first, second, deadline) {
            return received;
        }
        let mut selector = flume::Selector::new();
        if let Some(first) = first {
            selector = selector.recv(first, Either::First);
        }
        if let Some(second) = second {
            selector = selector.recv(second, Either::Second);
        }
        if first.is_none() && second.is_none() {
            sleep_until(deadline);
            return None;
        }
        selector.wait_deadline(deadline).ok()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::blocking::{self, Either};

    const SHORT: Duration = Duration::from_millis(5);

    #[test]
    fn a_thread_outside_a_simulation_has_the_real_clock() {
        let before = Instant::now();
        let now = super::now();
        assert!(before <= now && now <= Instant::now());
        blocking::sleep(SHORT);
        assert!(super::since(now) >= SHORT);
        assert_eq!(
            super::since(now + Duration::from_secs(3600)),
            Duration::ZERO
        );
    }

    #[test]
    fn blocking_waits_end_with_a_message_or_in_time() {
        let (tx, rx) = flume::unbounded();
        let start = Instant::now();
        let waited = blocking::recv_deadline(&rx, start + SHORT);
        assert_eq!(waited, Err(flume::RecvTimeoutError::Timeout));
        assert!(start.elapsed() >= SHORT);
        tx.send(1).unwrap();
        assert_eq!(blocking::recv_timeout(&rx, Duration::MAX), Ok(1));
        tx.send(2).unwrap();
        assert_eq!(blocking::recv(&rx), Ok(2));
        drop(tx);
        assert_eq!(blocking::recv(&rx), Err(flume::RecvError::Disconnected));
        let waited = blocking::recv_timeout(&rx, Duration::MAX);
        assert_eq!(waited, Err(flume::RecvTimeoutError::Disconnected));
    }

    #[test]
    fn owned_waits_keep_the_thread_and_are_done_when_polled_once() {
        use super::{owned, run_owned};
        let (tx, rx) = flume::unbounded();
        tx.send(1).unwrap();
        let start = Instant::now();
        let waited = run_owned(async {
            let first = owned::recv(&rx).await;
            let second = owned::recv_deadline(&rx, start + SHORT).await;
            owned::sleep_until(start + 2 * SHORT).await;
            drop(tx);
            (first, second, owned::recv(&rx).await)
        });
        let timeout = Err(flume::RecvTimeoutError::Timeout);
        let closed = Err(flume::RecvError::Disconnected);
        assert_eq!(waited, (Ok(1), timeout, closed));
        assert!(start.elapsed() >= 2 * SHORT);
    }

    #[test]
    #[should_panic(expected = "a loop that owns its thread waited for something else")]
    fn a_loop_that_owns_its_thread_has_no_other_waits() {
        super::run_owned(std::future::pending::<()>());
    }

    #[test]
    fn either_channel_ends_the_wait_for_both() {
        let (numbers, first) = flume::unbounded::<u8>();
        let (words, second) = flume::unbounded::<&str>();
        let soon = || Instant::now() + SHORT;
        let both = |deadline| blocking::recv_either(Some(&first), Some(&second), deadline);
        assert!(both(soon()).is_none());

        words.send("word").unwrap();
        assert!(matches!(both(soon()), Some(Either::Second(Ok("word")))));
        numbers.send(7).unwrap();
        assert!(matches!(both(soon()), Some(Either::First(Ok(7)))));

        drop(numbers);
        assert!(matches!(both(soon()), Some(Either::First(Err(_)))));
        let only_second =
            blocking::recv_either(None::<&flume::Receiver<u8>>, Some(&second), soon());
        assert!(only_second.is_none());

        let start = Instant::now();
        let none = None::<&flume::Receiver<u8>>;
        assert!(blocking::recv_either(none, none, start + SHORT).is_none());
        assert!(start.elapsed() >= SHORT);
    }

    #[compio::test]
    async fn timers_are_those_of_the_event_loop() {
        let start = Instant::now();
        super::sleep(SHORT).await;
        assert!(start.elapsed() >= SHORT);
        super::sleep_until(start).await;

        let never = std::future::pending::<()>();
        assert_eq!(super::timeout(SHORT, never).await, Err(super::Elapsed));
        assert_eq!(super::timeout(SHORT, async { 5 }).await, Ok(5));
        // Not even the longest time is a reason to fail.
        assert_eq!(super::timeout(Duration::MAX, async { 6 }).await, Ok(6));
    }
}
