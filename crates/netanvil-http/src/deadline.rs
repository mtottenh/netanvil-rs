//! The time limit on requests.
//!
//! All requests of an executor have the same limit, so they expire in the
//! order in which they started, and one timer for the oldest is enough. With a
//! timer each, compio would have to maintain a tree of all requests in flight,
//! and nearly every request would only add to it and remove itself again.

use std::cell::{Cell, RefCell};
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use slab::Slab;

use crate::tasks::Tasks;

pub(crate) struct Elapsed;

pub(crate) struct Deadlines {
    limit: Duration,
    queue: RefCell<Queue>,
    /// There is a task that waits for the next deadline.
    is_watched: Cell<bool>,
}

impl Deadlines {
    pub(crate) fn new(limit: Duration) -> Rc<Self> {
        Rc::new(Self {
            limit,
            queue: RefCell::default(),
            is_watched: Cell::default(),
        })
    }

    #[cfg(test)]
    pub(crate) fn duration(&self) -> Duration {
        self.limit
    }

    /// Run `future` until it is done, or for as long as the limit allows. What
    /// is done by then counts, however late it is looked at.
    ///
    /// Takes a reference, because an `async fn` stores its arguments twice, and
    /// requests are moved around before they start.
    pub(crate) async fn limit<F: Future>(
        self: &Rc<Self>,
        tasks: &Rc<Tasks>,
        mut future: Pin<&mut F>,
    ) -> Result<F::Output, Elapsed> {
        let Some(deadline) = Instant::now().checked_add(self.limit) else {
            return Ok(future.await);
        };
        let entry = Entry {
            queue: &self.queue,
            key: self.queue.borrow_mut().push(deadline),
        };
        if !self.is_watched.replace(true) {
            tasks.spawn(self.clone().watch());
        }
        poll_fn(|cx| match future.as_mut().poll(cx) {
            Poll::Ready(output) => Poll::Ready(Ok(output)),
            Poll::Pending => entry.poll_expired(cx).map(|()| Err(Elapsed)),
        })
        .await
    }

    /// Expire requests until there are none. Every round either sleeps or ends
    /// one, so this also ends if the limit is shorter than a round takes.
    async fn watch(self: Rc<Self>) {
        loop {
            let Some(next) = self.queue.borrow().first_deadline() else {
                break;
            };
            compio::time::sleep_until(next).await;
            // By now, that request is usually done and another one the oldest.
            self.queue.borrow_mut().expire(Instant::now());
        }
        self.is_watched.set(false);
    }
}

/// A request in the queue.
struct Entry<'a> {
    queue: &'a RefCell<Queue>,
    key: usize,
}

impl Entry<'_> {
    fn poll_expired(&self, cx: &Context<'_>) -> Poll<()> {
        let slot = &mut self.queue.borrow_mut().slots[self.key];
        if slot.is_expired {
            return Poll::Ready(());
        }
        if !slot.waker.as_ref().is_some_and(|w| w.will_wake(cx.waker())) {
            slot.waker = Some(cx.waker().clone());
        }
        Poll::Pending
    }
}

impl Drop for Entry<'_> {
    fn drop(&mut self) {
        self.queue.borrow_mut().remove(self.key);
    }
}

/// Requests in the order of their deadlines. The list is linked through the
/// slots, so that a request can leave from anywhere at once.
#[derive(Default)]
struct Queue {
    slots: Slab<Slot>,
    first: Option<usize>,
    last: Option<usize>,
}

struct Slot {
    deadline: Instant,
    waker: Option<Waker>,
    /// Not in the list any more.
    is_expired: bool,
    previous: Option<usize>,
    next: Option<usize>,
}

impl Queue {
    /// `deadline` must not be before that of the last push.
    fn push(&mut self, deadline: Instant) -> usize {
        let key = self.slots.insert(Slot {
            deadline,
            waker: None,
            is_expired: false,
            previous: self.last,
            next: None,
        });
        match self.last.replace(key) {
            Some(last) => self.slots[last].next = Some(key),
            None => self.first = Some(key),
        }
        key
    }

    fn remove(&mut self, key: usize) {
        if !self.slots[key].is_expired {
            self.unlink(key);
        }
        self.slots.remove(key);
    }

    fn unlink(&mut self, key: usize) {
        let Slot { previous, next, .. } = self.slots[key];
        match previous {
            Some(previous) => self.slots[previous].next = next,
            None => self.first = next,
        }
        match next {
            Some(next) => self.slots[next].previous = previous,
            None => self.last = previous,
        }
    }

    fn first_deadline(&self) -> Option<Instant> {
        self.first.map(|key| self.slots[key].deadline)
    }

    fn expire(&mut self, now: Instant) {
        while let Some(key) = self.first.filter(|&key| self.slots[key].deadline <= now) {
            self.unlink(key);
            let slot = &mut self.slots[key];
            slot.is_expired = true;
            // Only schedules the task, which looks at the queue later.
            if let Some(waker) = slot.waker.take() {
                waker.wake();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::pending;
    use std::pin::pin;

    fn deadlines(queue: &Queue) -> Vec<Instant> {
        let mut found = Vec::new();
        let mut next = queue.first;
        let mut previous = None;
        while let Some(key) = next {
            let slot = &queue.slots[key];
            assert_eq!(slot.previous, previous);
            found.push(slot.deadline);
            previous = next;
            next = slot.next;
        }
        assert_eq!(queue.last, previous);
        found
    }

    #[test]
    fn requests_can_leave_the_queue_from_anywhere() {
        let mut queue = Queue::default();
        let start = Instant::now();
        let at: Vec<_> = (0..5).map(|n| start + Duration::from_secs(n)).collect();
        let keys: Vec<_> = at.iter().map(|&at| queue.push(at)).collect();
        queue.remove(keys[2]);
        assert_eq!(deadlines(&queue), [at[0], at[1], at[3], at[4]]);
        queue.remove(keys[0]);
        queue.remove(keys[4]);
        assert_eq!(deadlines(&queue), [at[1], at[3]]);
        queue.expire(at[2]);
        assert_eq!(deadlines(&queue), [at[3]]);
        assert!(queue.slots[keys[1]].is_expired);
        queue.remove(keys[1]);
        queue.remove(keys[3]);
        assert_eq!(deadlines(&queue), []);
        assert!(queue.slots.is_empty());
        queue.push(at[0]);
        assert_eq!(deadlines(&queue), [at[0]]);
    }

    #[compio::test]
    async fn each_request_gets_its_full_time() {
        const LIMIT: Duration = Duration::from_millis(60);
        let tasks = Rc::<Tasks>::default();
        let limits = Deadlines::new(LIMIT);
        let mut running = Vec::new();
        for n in 0..6 {
            let (tasks, limits) = (tasks.clone(), limits.clone());
            running.push(compio::runtime::spawn(async move {
                let start = Instant::now();
                // Every other one finishes, so the timer is set for a request
                // that is gone.
                if n % 2 == 0 {
                    let work = compio::time::sleep(LIMIT / 4);
                    assert!(limits.limit(&tasks, pin!(work)).await.is_ok());
                } else {
                    let work = pending::<()>();
                    assert!(limits.limit(&tasks, pin!(work)).await.is_err());
                    assert!(start.elapsed() >= LIMIT, "{:?}", start.elapsed());
                }
            }));
            compio::time::sleep(LIMIT / 5).await;
        }
        for request in running {
            request.await.unwrap();
        }
        // The watcher also works after a time without requests.
        compio::time::sleep(LIMIT * 2).await;
        let work = pin!(pending::<()>());
        assert!(limits.limit(&tasks, work).await.is_err());
        assert!(limits.queue.borrow().slots.is_empty());
        tasks.close();
    }

    #[compio::test]
    async fn the_limit_counts_from_the_start_of_the_request() {
        const LIMIT: Duration = Duration::from_secs(1000);
        let tasks = Rc::<Tasks>::default();
        let limits = Deadlines::new(LIMIT);
        let before = Instant::now();
        let mut request = pin!(async {
            let work = pin!(pending::<()>());
            limits.limit(&tasks, work).await.is_ok()
        });
        assert!(futures_util::poll!(request.as_mut()).is_pending());
        let deadline = limits.queue.borrow().first_deadline().unwrap();
        assert!(before + LIMIT <= deadline && deadline <= Instant::now() + LIMIT);
        tasks.close();
    }

    #[test]
    fn a_limit_shorter_than_anything_does_not_block_the_thread() {
        let (done_tx, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = compio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                let tasks = Rc::<Tasks>::default();
                let limits = Deadlines::new(Duration::from_nanos(1));
                for _ in 0..3 {
                    let work = pin!(pending::<()>());
                    assert!(limits.limit(&tasks, work).await.is_err());
                    compio::time::sleep(Duration::from_millis(1)).await;
                }
            });
            done_tx.send(()).unwrap();
        });
        done.recv_timeout(Duration::from_secs(20)).unwrap();
    }

    #[compio::test]
    async fn a_limit_beyond_the_clock_is_none() {
        let tasks = Rc::<Tasks>::default();
        let limits = Deadlines::new(Duration::MAX);
        let done = limits.limit(&tasks, pin!(std::future::ready(7))).await;
        assert!(matches!(done, Ok(7)));
    }
}
