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

use netanvil_net::{take_turn, MAX_TURNS, QUIET_TURNS};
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
        let Some(deadline) = netanvil_clock::now().checked_add(self.limit) else {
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
            netanvil_clock::sleep_until(next).await;
            // By now, that request is usually done and another one the oldest.
            let now = netanvil_clock::now();
            // The task of a connection may not have got to a reply that is there.
            for _ in 0..MAX_TURNS {
                if !self.queue.borrow_mut().has_overdue(now) {
                    break;
                }
                take_turn().await;
                self.queue.borrow_mut().expire_quiet(now);
            }
            self.queue.borrow_mut().expire(now);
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
        slot.quiet_turns = 0;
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
    /// How often others had a turn since this request was last woken. Only counted once
    /// its time is over.
    quiet_turns: u32,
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
            quiet_turns: 0,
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

    fn has_overdue(&self, now: Instant) -> bool {
        self.first_deadline().is_some_and(|first| first <= now)
    }

    fn expire(&mut self, now: Instant) {
        while let Some(key) = self.first.filter(|&key| self.slots[key].deadline <= now) {
            self.expire_one(key);
        }
    }

    /// Expire requests that got nothing in the last turns.
    fn expire_quiet(&mut self, now: Instant) {
        let mut next = self.first;
        while let Some(key) = next.filter(|&key| self.slots[key].deadline <= now) {
            let slot = &mut self.slots[key];
            next = slot.next;
            slot.quiet_turns += 1;
            if slot.quiet_turns > QUIET_TURNS {
                self.expire_one(key);
            }
        }
    }

    fn expire_one(&mut self, key: usize) {
        self.unlink(key);
        let slot = &mut self.slots[key];
        slot.is_expired = true;
        // Only schedules the task, which looks at the queue later.
        if let Some(waker) = slot.waker.take() {
            waker.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use compio::io::AsyncRead;
    use netanvil_clock::{blocking, sim};
    use std::future::pending;
    use std::io::Write;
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

    #[test]
    fn each_request_gets_its_full_time() {
        sim::run(async {
            const LIMIT: Duration = Duration::from_millis(60);
            let tasks = Rc::<Tasks>::default();
            let limits = Deadlines::new(LIMIT);
            let mut running = Vec::new();
            for n in 0..6 {
                let (tasks, limits) = (tasks.clone(), limits.clone());
                running.push(compio::runtime::spawn(async move {
                    let start = netanvil_clock::now();
                    // Every other one finishes, so the timer is set for a request
                    // that is gone.
                    if n % 2 == 0 {
                        let work = netanvil_clock::sleep(LIMIT / 4);
                        assert!(limits.limit(&tasks, pin!(work)).await.is_ok());
                    } else {
                        let work = pending::<()>();
                        assert!(limits.limit(&tasks, pin!(work)).await.is_err());
                        assert_eq!(netanvil_clock::since(start), LIMIT);
                    }
                }));
                netanvil_clock::sleep(LIMIT / 5).await;
            }
            for request in running {
                request.await.unwrap();
            }
            // The watcher also works after a time without requests.
            netanvil_clock::sleep(LIMIT * 2).await;
            let work = pin!(pending::<()>());
            assert!(limits.limit(&tasks, work).await.is_err());
            assert!(limits.queue.borrow().slots.is_empty());
            tasks.close();
        });
    }

    #[test]
    fn the_limit_counts_from_the_start_of_the_request() {
        sim::run(async {
            const LIMIT: Duration = Duration::from_secs(1000);
            let tasks = Rc::<Tasks>::default();
            let limits = Deadlines::new(LIMIT);
            let before = netanvil_clock::now();
            let mut request = pin!(async {
                let work = pin!(pending::<()>());
                limits.limit(&tasks, work).await.is_ok()
            });
            assert!(futures_util::poll!(request.as_mut()).is_pending());
            let deadline = limits.queue.borrow().first_deadline().unwrap();
            assert!(before + LIMIT <= deadline && deadline <= netanvil_clock::now() + LIMIT);
            tasks.close();
        });
    }

    /// As with the task of a connection, which reads a reply in several parts.
    #[test]
    fn a_reply_in_time_counts_even_if_it_is_noticed_late() {
        sim::run(async {
            const LIMIT: Duration = Duration::from_millis(5);
            let tasks = Rc::<Tasks>::default();
            let limits = Deadlines::new(LIMIT);
            for _ in 0..30 {
                let (socket, mut sender) = std::os::unix::net::UnixStream::pair().unwrap();
                sender.write_all(b"reply").unwrap();
                let mut socket = compio::net::UnixStream::from_std(socket).unwrap();
                let connection = compio::runtime::spawn(async move {
                    for _ in 0..2 {
                        let received = socket.read(Vec::with_capacity(3)).await;
                        assert!(received.0.unwrap() > 0);
                    }
                });
                let mut connection = pin!(connection);
                let mut request = pin!(limits.limit(&tasks, connection.as_mut()));
                // Neither the connection nor the timer runs before the limit is over.
                assert!(futures_util::poll!(request.as_mut()).is_pending());
                blocking::sleep(2 * LIMIT);
                assert!(request.await.is_ok());
            }
            tasks.close();
        });
    }

    #[test]
    fn a_request_ends_after_a_few_turns_in_a_row_without_anything() {
        let queue = RefCell::<Queue>::default();
        let now = Instant::now();
        let key = queue.borrow_mut().push(now);
        let entry = Entry { queue: &queue, key };
        let cx = Context::from_waker(Waker::noop());
        for _ in 0..3 {
            // It got something, so all of them count again.
            assert!(entry.poll_expired(&cx).is_pending());
            for _ in 0..QUIET_TURNS {
                queue.borrow_mut().expire_quiet(now);
                assert!(queue.borrow().has_overdue(now));
            }
        }
        queue.borrow_mut().expire_quiet(now);
        assert!(entry.poll_expired(&cx).is_ready());
    }

    /// A socket that has all of a reply, and a request that needs an operation for each
    /// byte of it.
    async fn receive(reply: &[u8]) {
        let (socket, mut sender) = std::os::unix::net::UnixStream::pair().unwrap();
        sender.write_all(reply).unwrap();
        let mut socket = compio::net::UnixStream::from_std(socket).unwrap();
        for _ in reply {
            let received = socket.read(Vec::with_capacity(1)).await;
            assert_eq!(received.0.unwrap(), 1);
        }
    }

    #[test]
    fn a_reply_in_many_parts_counts() {
        sim::run(async {
            const LIMIT: Duration = Duration::from_millis(5);
            let tasks = Rc::<Tasks>::default();
            let limits = Deadlines::new(LIMIT);
            let reply = [7; 4 * QUIET_TURNS as usize];
            for _ in 0..10 {
                let work = pin!(receive(&reply));
                let mut request = pin!(limits.limit(&tasks, work));
                assert!(futures_util::poll!(request.as_mut()).is_pending());
                blocking::sleep(2 * LIMIT);
                assert!(request.await.is_ok());
            }
            tasks.close();
        });
    }

    #[test]
    fn a_request_without_a_reply_does_not_take_all_turns() {
        sim::run(async {
            const LIMIT: Duration = Duration::from_millis(5);
            let tasks = Rc::<Tasks>::default();
            let limits = Deadlines::new(LIMIT);
            // Both in tasks of their own: the event loop polls that of the test in every turn,
            // which counts as if the request got something.
            let (of_request, limits) = (tasks.clone(), limits.clone());
            let request = compio::runtime::spawn(async move {
                let work = pin!(pending::<()>());
                let mut request = pin!(limits.limit(&of_request, work));
                assert!(futures_util::poll!(request.as_mut()).is_pending());
                blocking::sleep(2 * LIMIT);
                assert!(request.await.is_err());
            });
            let turns = Rc::<Cell<u32>>::default();
            let counted = turns.clone();
            let counter = compio::runtime::spawn(async move {
                loop {
                    take_turn().await;
                    counted.set(counted.get() + 1);
                }
            });
            request.await.unwrap();
            drop(counter);
            let turns = turns.get();
            assert!((QUIET_TURNS..MAX_TURNS).contains(&turns), "{turns}");
            tasks.close();
        });
    }

    #[test]
    fn a_limit_shorter_than_anything_does_not_block_the_thread() {
        let (done_tx, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            sim::run(async {
                let tasks = Rc::<Tasks>::default();
                let limits = Deadlines::new(Duration::from_nanos(1));
                for _ in 0..3 {
                    let work = pin!(pending::<()>());
                    assert!(limits.limit(&tasks, work).await.is_err());
                    netanvil_clock::sleep(Duration::from_millis(1)).await;
                }
            });
            done_tx.send(()).unwrap();
        });
        done.recv_timeout(Duration::from_secs(20)).unwrap();
    }

    #[test]
    fn a_limit_beyond_the_clock_is_none() {
        sim::run(async {
            let tasks = Rc::<Tasks>::default();
            let limits = Deadlines::new(Duration::MAX);
            let done = limits.limit(&tasks, pin!(std::future::ready(7))).await;
            assert!(matches!(done, Ok(7)));
        });
    }
}
