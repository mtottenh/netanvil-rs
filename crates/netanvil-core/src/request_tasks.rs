//! The request tasks of one I/O worker.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::future::{poll_fn, Future};
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use compio::runtime::JoinHandle;

/// The payload of a panic.
pub(crate) type Panic = Box<dyn Any + Send>;

/// Runs one future for every request of type `R`.
///
/// A task that has finished a request waits for the next one. Creating a task
/// means to allocate its state, which holds all that a request goes through,
/// and to copy it there, and that for every request takes a noticeable part of
/// the time spent on it. There are as many tasks as requests were ever in
/// flight at once.
pub(crate) struct RequestTasks<R> {
    /// All tasks, so that unfinished requests can be cancelled at the end.
    /// Dropping the runtime is not enough for that: a pending operation keeps
    /// the compio runtime alive, with all its sockets.
    handles: RefCell<Vec<JoinHandle<()>>>,
    /// Those without a request.
    idle: RefCell<Vec<Rc<Inbox<R>>>>,
    /// Requests that were given to a task and have not been polled yet.
    unstarted: Cell<usize>,
    failure: RefCell<Option<Panic>>,
    failure_waker: RefCell<Option<Waker>>,
}

/// Where a task gets its next request.
struct Inbox<R> {
    request: Cell<Option<R>>,
    /// Of the task, once it has waited.
    waker: RefCell<Option<Waker>>,
}

impl<R> Default for RequestTasks<R> {
    fn default() -> Self {
        Self {
            handles: RefCell::default(),
            idle: RefCell::default(),
            unstarted: Cell::default(),
            failure: RefCell::default(),
            failure_waker: RefCell::default(),
        }
    }
}

impl<R: 'static> RequestTasks<R> {
    /// Execute `request` with `run` on a task of its own. An error is a panic
    /// that must end the worker.
    pub fn start<F>(self: &Rc<Self>, request: R, run: fn(R) -> F)
    where
        F: Future<Output = Result<(), Panic>> + 'static,
    {
        self.unstarted.set(self.unstarted.get() + 1);
        if let Some(inbox) = self.idle.borrow_mut().pop() {
            inbox.request.set(Some(request));
            if let Some(waker) = &*inbox.waker.borrow() {
                waker.wake_by_ref();
            }
            return;
        }
        let inbox = Rc::new(Inbox {
            request: Cell::new(Some(request)),
            waker: RefCell::default(),
        });
        let tasks = self.clone();
        let handle = compio::runtime::spawn(async move {
            loop {
                let request = poll_fn(|cx| inbox.poll_request(cx)).await;
                tasks.unstarted.set(tasks.unstarted.get() - 1);
                if let Err(payload) = run(request).await {
                    tasks.fail(payload);
                    return;
                }
                tasks.idle.borrow_mut().push(inbox.clone());
            }
        });
        self.handles.borrow_mut().push(handle);
    }

    pub fn all_started(&self) -> bool {
        self.unstarted.get() == 0
    }

    fn fail(&self, payload: Panic) {
        self.failure.borrow_mut().get_or_insert(payload);
        if let Some(waker) = self.failure_waker.take() {
            waker.wake();
        }
    }

    pub fn take_failure(&self) -> Option<Panic> {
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

    /// End all tasks and cancel their requests. The runtime drops them when it
    /// runs next. No request may be started afterwards.
    pub fn cancel_all(&self) {
        // Dropping a handle cancels its task.
        drop(self.handles.take());
        drop(self.idle.take());
    }
}

impl<R> Inbox<R> {
    fn poll_request(&self, cx: &mut Context<'_>) -> Poll<R> {
        if let Some(request) = self.request.take() {
            return Poll::Ready(request);
        }
        let mut waker = self.waker.borrow_mut();
        if !waker.as_ref().is_some_and(|w| w.will_wake(cx.waker())) {
            *waker = Some(cx.waker().clone());
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_clock::sim;
    use std::pin::Pin;
    use std::time::Duration;

    type Request = Pin<Box<dyn Future<Output = Result<(), Panic>>>>;

    #[test]
    fn tasks_are_used_again() {
        let request_takes = Duration::from_millis(5);
        sim::run(async move {
            let tasks = Rc::new(RequestTasks::<Request>::default());
            let ran = Rc::new(Cell::new(0));
            for in_flight in [1, 3, 2, 3] {
                let before = ran.get();
                for _ in 0..in_flight {
                    let ran = ran.clone();
                    let request = async move {
                        ran.set(ran.get() + 1);
                        netanvil_clock::sleep(request_takes).await;
                        Ok(())
                    };
                    tasks.start(Box::pin(request), |request| request);
                }
                assert!(!tasks.all_started());
                sim::settled().await;
                assert!(tasks.all_started());
                assert_eq!(ran.get(), before + in_flight);
                // The requests end at the same instant as this wait.
                netanvil_clock::sleep(request_takes).await;
                sim::settled().await;
                assert_eq!(tasks.idle.borrow().len(), tasks.handles.borrow().len());
            }
            assert_eq!(tasks.handles.borrow().len(), 3);
        });
    }

    #[test]
    fn cancelled_requests_are_dropped() {
        sim::run(async {
            let tasks = Rc::new(RequestTasks::<Request>::default());
            let witness = Rc::new(());
            for idle in [true, false] {
                let held = witness.clone();
                let request = async move {
                    if !idle {
                        std::future::pending::<()>().await;
                    }
                    drop(held);
                    Ok(())
                };
                tasks.start(Box::pin(request), |request| request);
            }
            sim::settled().await;
            assert_eq!(Rc::strong_count(&witness), 2);
            tasks.cancel_all();
            sim::settled().await;
            assert_eq!(Rc::strong_count(&witness), 1, "the request still exists");
            assert_eq!(Rc::strong_count(&tasks), 1, "a task still exists");
        });
    }

    #[compio::test]
    async fn a_failure_is_reported() {
        let tasks = Rc::new(RequestTasks::<Request>::default());
        tasks.start(Box::pin(async { Err(Box::new(()) as Panic) }), |r| r);
        poll_fn(|cx| tasks.poll_failed(cx)).await;
        assert!(tasks.take_failure().is_some());
    }
}
