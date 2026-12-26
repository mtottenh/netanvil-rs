//! Gives way to the other tasks of a worker without going to sleep.

use std::future::poll_fn;
use std::task::Poll;

/// To let the runtime run other tasks and handle completions once.
///
/// When a task just wakes itself, the runtime asks the kernel to wait for
/// completions with a timeout of zero. If there are none, the kernel sets up a
/// timer and puts the thread to sleep for a moment, which has been measured to
/// take more than 20 us on a virtual machine. With an operation that is complete
/// as soon as it is submitted, there is something to return at once.
///
/// (`sleep(Duration::ZERO)` does neither: compio completes it on the first poll,
/// without ever leaving the current task.)
pub(crate) struct Poller {
    /// Always writable. `None` only if it could not be created.
    #[cfg(target_os = "linux")]
    ready: Option<std::rc::Rc<std::os::unix::net::UnixDatagram>>,
}

impl Poller {
    pub fn new() -> Self {
        Self {
            // An event loop that a simulation pretends to have is not asked for
            // what the kernel has finished: there, giving way to the other tasks
            // is all.
            #[cfg(target_os = "linux")]
            ready: netanvil_clock::event_loop_has_io()
                .then(std::os::unix::net::UnixDatagram::unbound)
                .transpose()
                .inspect_err(|e| tracing::warn!("polling will be slow: {e}"))
                .ok()
                .flatten()
                .map(Into::into),
        }
    }

    #[cfg(target_os = "linux")]
    pub async fn poll(&self) {
        use compio::driver::op::{Interest, PollOnce};
        match &self.ready {
            Some(socket) => {
                let operation = PollOnce::new(socket.clone(), Interest::Writable);
                // If it fails, that is as good.
                let _ = compio::runtime::submit(operation).await;
            }
            None => yield_now().await,
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub async fn poll(&self) {
        yield_now().await
    }
}

async fn yield_now() {
    let mut yielded = false;
    poll_fn(|cx| {
        if yielded {
            return Poll::Ready(());
        }
        yielded = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    /// The runtime must hand over new operations to the kernel in each turn, and
    /// not only once it goes to sleep.
    #[compio::test]
    #[cfg(target_os = "linux")]
    async fn other_tasks_and_operations_go_on() {
        use compio::io::{AsyncReadExt, AsyncWriteExt};
        use compio::net::UnixStream;

        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut ours = UnixStream::from_std(ours).unwrap();
        let mut theirs = UnixStream::from_std(theirs).unwrap();
        let rounds = Rc::new(Cell::new(0));
        let count = rounds.clone();
        let other = compio::runtime::spawn(async move {
            for _ in 0..10 {
                ours.write_all(b"x").await.0.unwrap();
                theirs.read_exact(Vec::with_capacity(1)).await.0.unwrap();
                count.set(count.get() + 1);
            }
        });
        let poller = Poller::new();
        let mut turns = 0;
        while rounds.get() < 10 {
            poller.poll().await;
            turns += 1;
            assert!(turns < 1000, "only {} rounds", rounds.get());
        }
        other.await.unwrap();
    }
}
