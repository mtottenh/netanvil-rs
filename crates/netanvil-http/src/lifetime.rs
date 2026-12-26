//! When a connection ends.
//!
//! hyper ends a connection in order: it finishes writing the request, says
//! goodbye and closes the socket. A server that stops reading can delay that
//! forever, and with it the socket and its place under the connection limit.
//! So a connection is only given a moment to end in order, and none at all if
//! its request was cancelled halfway.

use std::cell::{Cell, RefCell};
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use slab::Slab;

/// Long enough for a round trip and for a core that is behind.
pub(crate) const CLOSE_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Default, PartialEq)]
enum Phase {
    #[default]
    Open,
    /// Nobody uses it any more. It has `CLOSE_TIMEOUT` to end.
    Closing,
    Aborted,
}

/// Shared by the tasks that make up one connection. HTTP/2 has several.
#[derive(Default)]
pub(crate) struct Lifetime {
    phase: Cell<Phase>,
    wakers: RefCell<Slab<Option<Waker>>>,
}

impl Lifetime {
    /// Let the connection end in order, if it does so soon.
    pub(crate) fn close(&self) {
        if self.phase.get() == Phase::Open {
            self.enter(Phase::Closing);
        }
    }

    /// Close the socket now, whatever is in progress.
    pub(crate) fn abort(&self) {
        if self.phase.get() != Phase::Aborted {
            self.enter(Phase::Aborted);
        }
    }

    fn enter(&self, phase: Phase) {
        self.phase.set(phase);
        for (_, waker) in self.wakers.borrow_mut().iter_mut() {
            if let Some(waker) = waker.take() {
                waker.wake();
            }
        }
    }

    /// Run a task of the connection until it is done, or its time is up.
    pub(crate) async fn limit<T>(self: Rc<Self>, task: impl Future<Output = T>) -> Option<T> {
        let mut task = pin!(task);
        let entry = Entry::new(&self);
        let end = poll_fn(|cx| {
            if self.phase.get() == Phase::Aborted {
                return Poll::Ready(None);
            }
            // Registered first, because the task may end the lifetime itself.
            entry.register(cx);
            match task.as_mut().poll(cx) {
                Poll::Ready(result) => Poll::Ready(Some(Some(result))),
                Poll::Pending if self.phase.get() == Phase::Open => Poll::Pending,
                Poll::Pending => Poll::Ready(Some(None)),
            }
        });
        // `None` if aborted, `Some(None)` if closing.
        if let Some(result) = end.await? {
            return Some(result);
        }
        let mut deadline = pin!(netanvil_clock::sleep(CLOSE_TIMEOUT));
        poll_fn(|cx| {
            if self.phase.get() == Phase::Aborted {
                return Poll::Ready(None);
            }
            entry.register(cx);
            if let Poll::Ready(result) = task.as_mut().poll(cx) {
                return Poll::Ready(Some(result));
            }
            deadline.as_mut().poll(cx).map(|()| None)
        })
        .await
    }
}

/// Place of one task in the list of wakers.
struct Entry<'a> {
    lifetime: &'a Lifetime,
    key: usize,
}

impl<'a> Entry<'a> {
    fn new(lifetime: &'a Lifetime) -> Self {
        let key = lifetime.wakers.borrow_mut().insert(None);
        Self { lifetime, key }
    }

    fn register(&self, cx: &Context<'_>) {
        let waker = &mut self.lifetime.wakers.borrow_mut()[self.key];
        if !waker.as_ref().is_some_and(|w| w.will_wake(cx.waker())) {
            *waker = Some(cx.waker().clone());
        }
    }
}

impl Drop for Entry<'_> {
    fn drop(&mut self) {
        self.lifetime.wakers.borrow_mut().remove(self.key);
    }
}
