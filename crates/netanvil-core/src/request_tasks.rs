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
    /// Spawn the task that `request` returns. It must call
    /// [`TaskKey::started`] first and keep the result until its end. Wrapping
    /// the task to do that here would store its state twice, and copying that
    /// takes a noticeable part of the time spent on a request.
    pub fn spawn<F>(self: &Rc<Self>, request: impl FnOnce(TaskKey) -> F)
    where
        F: Future<Output = ()> + 'static,
    {
        self.unstarted.set(self.unstarted.get() + 1);
        let mut running = self.running.borrow_mut();
        let entry = running.vacant_entry();
        let key = TaskKey {
            key: entry.key(),
            tasks: self.clone(),
        };
        entry.insert(compio::runtime::spawn(request(key)));
    }

    pub fn all_started(&self) -> bool {
        self.unstarted.get() == 0
    }

    fn fail(&self, payload: Box<dyn Any + Send>) {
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

/// Identifies a task that has not started yet.
pub(crate) struct TaskKey {
    key: usize,
    tasks: Rc<RequestTasks>,
}

impl TaskKey {
    pub fn started(self) -> RunningTask {
        self.tasks.unstarted.set(self.tasks.unstarted.get() - 1);
        RunningTask(self)
    }
}

/// Removes the task from the running ones when dropped, however it ends.
pub(crate) struct RunningTask(TaskKey);

impl RunningTask {
    /// Report a panic that must end the worker.
    pub fn fail(&self, payload: Box<dyn Any + Send>) {
        self.0.tasks.fail(payload);
    }
}

impl Drop for RunningTask {
    fn drop(&mut self) {
        // Absent if the task was cancelled.
        let handle = self.0.tasks.running.borrow_mut().try_remove(self.0.key);
        if let Some(handle) = handle {
            handle.detach();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Run one task until it waits or ends.
    async fn spawn_one(tasks: &Rc<RequestTasks>, request: impl Future<Output = ()> + 'static) {
        tasks.spawn(|key| async move {
            let _task = key.started();
            request.await;
        });
        assert!(!tasks.all_started());
        compio::time::sleep(Duration::from_millis(5)).await;
        assert!(tasks.all_started());
    }

    #[test]
    fn a_task_is_forgotten_however_it_ends() {
        let runtime = compio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let tasks = Rc::new(RequestTasks::default());

            spawn_one(&tasks, std::future::ready(())).await;
            assert!(tasks.running.borrow().is_empty());

            spawn_one(&tasks, async { panic!("deliberate") }).await;
            assert!(tasks.running.borrow().is_empty());

            let witness = Rc::new(());
            let held = witness.clone();
            spawn_one(&tasks, async move {
                std::future::pending::<()>().await;
                drop(held);
            })
            .await;
            assert_eq!(tasks.running.borrow().len(), 1);
            tasks.cancel_all();
            compio::time::sleep(Duration::from_millis(5)).await;
            assert!(tasks.running.borrow().is_empty());
            assert_eq!(Rc::strong_count(&witness), 1, "the request still exists");
        });
    }
}
