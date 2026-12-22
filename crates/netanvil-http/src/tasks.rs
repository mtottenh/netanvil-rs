//! Background tasks that end with the executor.

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use compio::runtime::Runtime;
use slab::Slab;

/// Cancelling takes one turn; leave some room.
const CONFIRM_TURNS: usize = 3;

type Work = Pin<Box<dyn Future<Output = ()>>>;

/// Owns the futures of the tasks it spawns.
///
/// An operation in progress keeps compio's runtime alive, and the runtime
/// keeps the task that waits for it. A connection waiting for data when the
/// runtime is dropped would therefore stay forever, along with its socket and
/// the runtime's ring. So the futures are kept here, and dropped with this.
#[derive(Default)]
pub(crate) struct Tasks(RefCell<Slab<Option<Work>>>);

impl Tasks {
    pub(crate) fn spawn(self: &Rc<Self>, work: impl Future<Output = ()> + 'static) {
        let key = self.0.borrow_mut().insert(Some(Box::pin(work)));
        let task = Task {
            tasks: Rc::downgrade(self),
            key,
        };
        compio::runtime::spawn(task).detach();
    }

    /// Drop all futures, and with them their sockets.
    pub(crate) fn close(&self) {
        self.drop_all();
        // The operations they were waiting for are cancelled, but own a
        // reference to their socket until the kernel has confirmed that. The
        // runtime may not run again, so give it the chance here.
        let _ = Runtime::try_with_current(|runtime| {
            for _ in 0..CONFIRM_TURNS {
                runtime.poll_with(Some(Duration::ZERO));
            }
        });
    }

    fn drop_all(&self) {
        // One at a time and outside the borrow, as they may spawn or end others.
        loop {
            let next = {
                let mut tasks = self.0.borrow_mut();
                let found = tasks.iter_mut().find_map(|(_, work)| work.take());
                found
            };
            match next {
                Some(work) => drop(work),
                None => return,
            }
        }
    }
}

struct Task {
    tasks: Weak<Tasks>,
    key: usize,
}

impl Future for Task {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let Some(tasks) = self.tasks.upgrade() else {
            return Poll::Ready(());
        };
        // Not borrowed while polling, because the work may spawn more.
        let Some(mut work) = tasks.0.borrow_mut()[self.key].take() else {
            return Poll::Ready(());
        };
        let result = work.as_mut().poll(cx);
        if result.is_pending() {
            tasks.0.borrow_mut()[self.key] = Some(work);
        }
        result
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        if let Some(tasks) = self.tasks.upgrade() {
            let work = tasks.0.borrow_mut().remove(self.key);
            drop(work);
        }
    }
}
