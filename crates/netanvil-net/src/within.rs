//! A time limit that does not lose what is done in time.
//!
//! If this thread gets no processor for a while, replies and the end of the limit are
//! there at the same time. The timer can even be noticed first: the event loop does not
//! collect completed operations if its wait ends because of a timer. And a reply may need
//! several operations, or go through another task. So before a request ends, everything
//! that is there already is processed, in some turns. In each, completed operations are
//! collected, and the tasks that waited for them run.

use std::cell::Cell;
use std::future::{poll_fn, Future};
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use compio::runtime::Runtime;

/// So many turns in a row have to bring nothing for a request before it ends. One is
/// not enough if the reply goes through another task, which may first need more of it.
pub const QUIET_TURNS: u32 = 3;

/// The most turns for a request that gets something in each. A server that sends
/// without an end must not keep it alive.
pub const MAX_TURNS: u32 = 64;

/// Run `future` until it is done, or for as long as the limit allows. `None` if
/// that was not enough.
///
/// What is done by then counts, however late it is looked at.
pub async fn within<F: Future>(limit: Duration, future: Pin<&mut F>) -> Option<F::Output> {
    within_and_receive(limit, future, || {}).await
}

/// The same if another task receives what `future` waits for. `receive` hands over what
/// that task has not got to yet. It is only called when the time is over.
pub(crate) async fn within_and_receive<F: Future>(
    limit: Duration,
    mut future: Pin<&mut F>,
    receive: impl FnMut(),
) -> Option<F::Output> {
    match until(limit, future.as_mut()).await {
        Ok(output) => Some(output),
        Err(end) => finish(end, future, receive).await,
    }
}

/// Run `future` until it is done, or this thread notices that the limit was reached, and
/// return when that was. Only for those that go on with it then, as a result that is
/// there already may not be noticed.
pub(crate) async fn until<F: Future>(
    limit: Duration,
    mut future: Pin<&mut F>,
) -> Result<F::Output, Instant> {
    let Some(end) = Instant::now().checked_add(limit) else {
        return Ok(future.await);
    };
    let mut timer = pin!(compio::time::sleep_until(end));
    poll_fn(|cx| match future.as_mut().poll(cx) {
        Poll::Ready(output) => Poll::Ready(Ok(output)),
        Poll::Pending => timer.as_mut().poll(cx).map(|()| Err(end)),
    })
    .await
}

/// Go on with `future`, whose time was over at `end`, for as long as there is something
/// for it already. `None` if that was not enough.
pub(crate) async fn finish<F: Future>(
    end: Instant,
    mut future: Pin<&mut F>,
    mut receive: impl FnMut(),
) -> Option<F::Output> {
    let progress = Arc::new(Progress {
        is_woken: AtomicBool::new(false),
        task: poll_fn(|cx| Poll::Ready(cx.waker().clone())).await,
    });
    let waker = Waker::from(progress.clone());
    let mut poll = || future.as_mut().poll(&mut Context::from_waker(&waker));
    if let Poll::Ready(output) = poll() {
        return Some(output);
    }
    let mut since = end;
    let mut quiet = 0;
    for _ in 0..MAX_TURNS {
        take_turn(since).await;
        receive();
        quiet = match progress.is_woken.swap(false, Relaxed) {
            true => 0,
            false => quiet + 1,
        };
        since = Instant::now();
        if let Poll::Ready(output) = poll() {
            return Some(output);
        }
        if quiet == QUIET_TURNS {
            break;
        }
    }
    None
}

/// Notes whether a request got something in a turn.
struct Progress {
    is_woken: AtomicBool,
    task: Waker,
}

impl Wake for Progress {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.is_woken.store(true, Relaxed);
        self.task.wake_by_ref();
    }
}

/// Hand out the operations that were completed until `since`, and let the tasks that
/// waited for them run.
pub async fn take_turn(since: Instant) {
    collect_completions(since);
    // Those tasks were woken before this one, and run in this order.
    let mut is_woken = false;
    poll_fn(|cx| {
        if is_woken {
            return Poll::Ready(());
        }
        is_woken = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await
}

/// Do nothing if this was done after `since`. So many requests that end at the same
/// time share the system calls.
///
/// This only wakes tasks, and does not run any. The event loop does the same between
/// tasks.
fn collect_completions(since: Instant) {
    thread_local!(static COLLECTED: Cell<Option<Instant>> = const { Cell::new(None) });
    if COLLECTED.get().is_some_and(|at| at > since) {
        return;
    }
    COLLECTED.set(Some(Instant::now()));
    Runtime::with_current(|runtime| {
        // It does not start new operations if there were completed ones, so do it again.
        runtime.poll_with(Some(Duration::ZERO));
        runtime.poll_with(Some(Duration::ZERO));
    });
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use compio::io::AsyncRead;
    use compio::net::UnixStream;

    use super::*;
    use crate::oneshot;

    const MS: Duration = Duration::from_millis(1);

    /// A socket with so many bytes in it. They are there at once, unlike those that are
    /// sent through the network, even on this machine.
    fn socket_with(bytes: usize) -> UnixStream {
        let (socket, mut sender) = std::os::unix::net::UnixStream::pair().unwrap();
        sender.write_all(&vec![7; bytes]).unwrap();
        // It is not closed, as that would be a result as well.
        std::mem::forget(sender);
        UnixStream::from_std(socket).unwrap()
    }

    /// Each byte takes an operation of its own.
    async fn receive(mut socket: &UnixStream, bytes: usize) {
        for _ in 0..bytes {
            let received = socket.read(Vec::with_capacity(1)).await;
            assert_eq!(received.0.unwrap(), 1);
        }
    }

    /// Begin, and give this thread no time until the limit is over.
    async fn held_up<F: Future>(future: Pin<&mut F>) -> Option<F::Output> {
        let mut request = pin!(within(5 * MS, future));
        if let Poll::Ready(output) = futures::poll!(request.as_mut()) {
            return output;
        }
        std::thread::sleep(10 * MS);
        request.await
    }

    #[compio::test]
    async fn a_reply_in_time_counts_even_if_it_is_noticed_late() {
        // Each time, the choice could be right by accident.
        for _ in 0..30 {
            let socket = socket_with(1);
            held_up(pin!(receive(&socket, 1)))
                .await
                .expect("it is there");
        }
    }

    /// Without it, that would take until the event loop runs.
    #[compio::test]
    async fn completed_operations_are_collected_at_once() {
        let socket = socket_with(1);
        let mut request = pin!(receive(&socket, 1));
        assert!(futures::poll!(request.as_mut()).is_pending());
        // It waits for its turn, and the event loop has not run yet.
        assert!(futures::poll!(pin!(take_turn(Instant::now()))).is_pending());
        assert!(futures::poll!(request.as_mut()).is_ready());
    }

    #[compio::test]
    async fn a_reply_in_many_parts_counts() {
        const PARTS: usize = 10 * QUIET_TURNS as usize;
        let socket = socket_with(PARTS);
        held_up(pin!(receive(&socket, PARTS)))
            .await
            .expect("it is there");
    }

    #[compio::test]
    async fn a_reply_that_another_task_receives_counts() {
        let (tx, mut rx) = oneshot();
        compio::runtime::spawn(async move {
            receive(&socket_with(2), 2).await;
            let _ = tx.send(());
        })
        .detach();
        held_up(pin!(&mut rx)).await.expect("it is there");
    }

    #[compio::test]
    async fn the_limit_applies() {
        let start = Instant::now();
        assert_eq!(
            within(5 * MS, pin!(std::future::pending::<()>())).await,
            None
        );
        assert!(start.elapsed() >= 5 * MS);
        assert_eq!(within(Duration::MAX, pin!(async { 1 })).await, Some(1));
    }

    #[compio::test]
    async fn a_reply_without_an_end_does_not_go_on_for_ever() {
        let mut polls = 0;
        let endless = poll_fn(|cx| {
            polls += 1;
            cx.waker().wake_by_ref();
            Poll::<()>::Pending
        });
        let end = Instant::now();
        assert!(finish(end, pin!(endless), || {}).await.is_none());
        assert_eq!(polls, MAX_TURNS + 1);
    }
}
