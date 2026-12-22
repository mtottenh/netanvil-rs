//! The request tasks of one I/O worker.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use compio::runtime::JoinHandle;
use slab::Slab;

/// Keeps a handle to every running request task, so that unfinished ones can be
/// cancelled at the end. Dropping the runtime is not enough for that: a
/// pending operation keeps the compio runtime alive, with all its sockets.
#[derive(Default)]
pub(crate) struct RequestTasks {
    running: RefCell<Slab<JoinHandle<()>>>,
    /// Tasks that have been spawned but not polled yet.
    unstarted: Cell<usize>,
    failure: RefCell<Option<Box<dyn Any + Send>>>,
    failure_waker: RefCell<Option<Waker>>,
}

impl RequestTasks {
    pub fn spawn(self: &Rc<Self>, request: impl Future<Output = ()> + 'static) {
        self.unstarted.set(self.unstarted.get() + 1);
        let mut running = self.running.borrow_mut();
        let entry = running.vacant_entry();
        let key = entry.key();
        let tasks = self.clone();
        entry.insert(compio::runtime::spawn(async move {
            tasks.unstarted.set(tasks.unstarted.get() - 1);
            request.await;
            // Absent if cancelled at the same moment.
            let handle = tasks.running.borrow_mut().try_remove(key);
            if let Some(handle) = handle {
                handle.detach();
            }
        }));
    }

    pub fn all_started(&self) -> bool {
        self.unstarted.get() == 0
    }

    /// Report a panic that must end the worker.
    pub fn fail(&self, payload: Box<dyn Any + Send>) {
        self.failure.borrow_mut().get_or_insert(payload);
        if let Some(waker) = self.failure_waker.take() {
            waker.wake();
        }
    }

    pub fn take_failure(&self) -> Option<Box<dyn Any + Send>> {
        self.failure.take()
    }

    /// Ready once a failure was reported. Supports a single waiting task.
    pub fn poll_failed(&self, cx: &mut Context<'_>) -> Poll<()> {
        if self.failure.borrow().is_some() {
            return Poll::Ready(());
        }
        *self.failure_waker.borrow_mut() = Some(cx.waker().clone());
        Poll::Pending
    }

    /// Cancel all running tasks. The runtime drops them when it runs next.
    pub fn cancel_all(&self) {
        // Dropping a handle cancels its task.
        drop(self.running.take());
    }
}
