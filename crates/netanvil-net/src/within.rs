//! A time limit that does not lose what is done in time.
//!
//! If this thread gets no processor for a while, replies and the end of the limit are
//! there at the same time. The timer can even be noticed first: the event loop does not
//! collect completed operations if its wait ends because of a timer. And a reply may need
//! several operations, or go through another task. So before a request ends, everything
//! that is there already is processed, in some turns of the event loop.

use std::future::{poll_fn, Future};
#[cfg(target_os = "linux")]
use std::os::fd::BorrowedFd;
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

/// So many turns in a row have to bring nothing for a request before it ends. One is
/// not enough if the reply goes through another task, which may first need more of it.
pub const QUIET_TURNS: u32 = 3;

/// The most turns for a request that gets something in each. A server that sends
/// without an end must not keep it alive, and each turn can take long then.
pub const MAX_TURNS: u32 = 16;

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
        Err(Elapsed) => finish(future, receive).await,
    }
}

pub(crate) struct Elapsed;

/// Run `future` until it is done, or this thread notices that the limit was reached.
/// Only for those that go on with it then, as a result that is there already may not be
/// noticed.
pub(crate) async fn until<F: Future>(
    limit: Duration,
    mut future: Pin<&mut F>,
) -> Result<F::Output, Elapsed> {
    let Some(end) = netanvil_clock::now().checked_add(limit) else {
        return Ok(future.await);
    };
    let mut timer = pin!(netanvil_clock::sleep_until(end));
    poll_fn(|cx| match future.as_mut().poll(cx) {
        Poll::Ready(output) => Poll::Ready(Ok(output)),
        Poll::Pending => timer.as_mut().poll(cx).map(|()| Err(Elapsed)),
    })
    .await
}

/// Go on with `future`, whose time is over, for as long as there is something for it
/// already. `None` if that was not enough.
pub(crate) async fn finish<F: Future>(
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
    let mut quiet = 0;
    for _ in 0..MAX_TURNS {
        take_turn().await;
        receive();
        quiet = match progress.is_woken.swap(false, Relaxed) {
            true => 0,
            false => quiet + 1,
        };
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

/// Let the event loop hand out all operations that have been completed. Tasks that
/// waited for them may only run after this one.
///
/// All requests that wait for this at the same time do so together. Before Linux 5.18,
/// the kernel stops a submission at an operation that it refuses, so each of them needs a
/// system call of its own then.
pub async fn take_turn() {
    #[cfg(target_os = "linux")]
    {
        use compio::driver::op::{Interest, PollOnce};
        // The event loop has to submit this, and then handles all other completed
        // operations with it. A timer or a task that wakes itself does not have to wait
        // for that. The kernel refuses it at once, as nobody can wait for a directory,
        // but it takes no file descriptor.
        //
        // SAFETY: this stands for the current directory, and is never closed.
        let directory = unsafe { BorrowedFd::borrow_raw(libc::AT_FDCWD) };
        let mut turn = pin!(compio::runtime::submit(PollOnce::new(
            directory,
            Interest::Writable
        )));
        let is_submitted = poll_fn(|cx| Poll::Ready(turn.as_mut().poll(cx).is_pending())).await;
        if is_submitted {
            let _ = turn.await;
            return;
        }
        // Without io_uring, it is refused before the event loop runs.
    }
    netanvil_clock::sleep(Duration::from_micros(10)).await;
}

#[cfg(test)]
mod tests {
    use netanvil_clock::{blocking, sim};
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
        blocking::sleep(10 * MS);
        request.await
    }

    #[test]
    fn a_reply_in_time_counts_even_if_it_is_noticed_late() {
        sim::run(async {
            // Each time, the choice could be right by accident.
            for _ in 0..30 {
                let socket = socket_with(1);
                held_up(pin!(receive(&socket, 1)))
                    .await
                    .expect("it is there");
            }
        });
    }

    /// In a task, which could run again without a turn of the event loop.
    #[test]
    fn completed_operations_are_handed_out_in_one_turn() {
        sim::run(async {
            let requests = compio::runtime::spawn(async {
                for _ in 0..100 {
                    let socket = socket_with(1);
                    let mut request = pin!(receive(&socket, 1));
                    assert!(futures::poll!(request.as_mut()).is_pending());
                    take_turn().await;
                    assert!(futures::poll!(request.as_mut()).is_ready());
                }
            });
            requests.await.unwrap();
        });
    }

    #[test]
    fn a_reply_in_many_parts_counts() {
        sim::run(async {
            const PARTS: usize = 4 * QUIET_TURNS as usize;
            let socket = socket_with(PARTS);
            held_up(pin!(receive(&socket, PARTS)))
                .await
                .expect("it is there");
        });
    }

    #[test]
    fn a_reply_that_another_task_receives_counts() {
        sim::run(async {
            let (tx, mut rx) = oneshot();
            compio::runtime::spawn(async move {
                receive(&socket_with(2), 2).await;
                let _ = tx.send(());
            })
            .detach();
            held_up(pin!(&mut rx)).await.expect("it is there");
        });
    }

    #[test]
    fn the_limit_applies() {
        sim::run(async {
            let start = netanvil_clock::now();
            assert_eq!(
                within(5 * MS, pin!(std::future::pending::<()>())).await,
                None
            );
            assert_eq!(netanvil_clock::since(start), 5 * MS);
            assert_eq!(within(Duration::MAX, pin!(async { 1 })).await, Some(1));
        });
    }

    #[test]
    fn a_reply_without_an_end_does_not_go_on_for_ever() {
        sim::run(async {
            let mut polls = 0;
            let endless = poll_fn(|cx| {
                polls += 1;
                cx.waker().wake_by_ref();
                Poll::<()>::Pending
            });
            assert!(finish(pin!(endless), || {}).await.is_none());
            assert_eq!(polls, MAX_TURNS + 1);
        });
    }
}
