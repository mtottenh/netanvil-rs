//! Name resolution that cannot hold up the core.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::{poll_fn, Future};
use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::thread;

use crate::tasks::Tasks;

/// Lookups at the same time per core. The system's resolver blocks a thread
/// for each.
const MAX_LOOKUPS: usize = 64;

type Addrs = Result<Vec<SocketAddr>, String>;

/// Requests that need the same name at the same time share one lookup. A name
/// that is needed later is looked up again.
pub(crate) struct Resolver(Rc<State>);

struct State {
    tasks: Rc<Tasks>,
    running: Cell<usize>,
    /// Lookups that are running or queued.
    lookups: RefCell<HashMap<String, Rc<Lookup>>>,
    queue: RefCell<VecDeque<String>>,
    threads: Rc<Threads>,
}

#[derive(Default)]
struct Lookup {
    result: RefCell<Option<Addrs>>,
    wakers: RefCell<Vec<Waker>>,
}

impl Resolver {
    pub(crate) fn new(tasks: Rc<Tasks>) -> Self {
        Self(Rc::new(State {
            tasks,
            running: Cell::default(),
            lookups: RefCell::default(),
            queue: RefCell::default(),
            threads: Rc::default(),
        }))
    }

    /// The addresses of `host`, with port 0.
    pub(crate) async fn resolve(&self, host: &str) -> Addrs {
        let threads = self.0.threads.clone();
        let look_up = move |host: String| {
            let threads = threads.clone();
            async move { threads.run(move || system_lookup(&host)).await? }
        };
        self.share(host, look_up).await
    }

    async fn share<F>(&self, host: &str, look_up: impl Fn(String) -> F + Clone + 'static) -> Addrs
    where
        F: Future<Output = Addrs> + 'static,
    {
        let known = self.0.lookups.borrow().get(host).cloned();
        let lookup = known.unwrap_or_else(|| {
            let lookup = Rc::<Lookup>::default();
            let mut lookups = self.0.lookups.borrow_mut();
            lookups.insert(host.to_owned(), lookup.clone());
            self.0.queue.borrow_mut().push_back(host.to_owned());
            lookup
        });
        self.0.start_queued(look_up);
        poll_fn(|cx| match &*lookup.result.borrow() {
            Some(result) => Poll::Ready(result.clone()),
            None => {
                let mut wakers = lookup.wakers.borrow_mut();
                if !wakers.iter().any(|waker| waker.will_wake(cx.waker())) {
                    wakers.push(cx.waker().clone());
                }
                Poll::Pending
            }
        })
        .await
    }
}

impl State {
    fn start_queued<F>(self: &Rc<Self>, look_up: impl Fn(String) -> F + Clone + 'static)
    where
        F: Future<Output = Addrs> + 'static,
    {
        while self.running.get() < MAX_LOOKUPS {
            let Some(host) = self.queue.borrow_mut().pop_front() else {
                return;
            };
            let mut lookups = self.lookups.borrow_mut();
            // All requests that wanted it may have given up by now.
            if Rc::strong_count(&lookups[&host]) == 1 {
                lookups.remove(&host);
                continue;
            }
            drop(lookups);
            self.running.set(self.running.get() + 1);
            let state = self.clone();
            let look_up = look_up.clone();
            // On its own, because the thread is busy until the resolver
            // returns, even if nobody wants the answer any more.
            self.tasks.spawn(async move {
                let result = look_up(host.clone()).await;
                state.running.set(state.running.get() - 1);
                let lookup = state.lookups.borrow_mut().remove(&host);
                let lookup = lookup.expect("removed only here once it runs");
                lookup.result.replace(Some(result));
                lookup.wakers.take().into_iter().for_each(Waker::wake);
                state.start_queued(look_up);
            });
        }
    }
}

fn system_lookup(host: &str) -> Addrs {
    let addrs = (host, 0).to_socket_addrs();
    addrs.map(Iterator::collect).map_err(|e| e.to_string())
}

type Job = Box<dyn FnOnce() + Send>;

/// Threads for work that blocks. They are started when they are needed, and end
/// with this.
///
/// Not those of compio: its driver can miss that one of them has finished, and
/// then sleeps until something else happens. On an idle core, that may be never.
/// A message from another thread always wakes it.
struct Threads {
    jobs: flume::Sender<Job>,
    /// For the threads yet to be started.
    waiting: flume::Receiver<Job>,
    start: fn(flume::Receiver<Job>) -> io::Result<()>,
    started: Cell<usize>,
    /// Jobs whose result has not arrived.
    busy: Cell<usize>,
}

impl Default for Threads {
    fn default() -> Self {
        let (jobs, waiting) = flume::unbounded();
        Self {
            jobs,
            waiting,
            start: start_thread,
            started: Cell::default(),
            busy: Cell::default(),
        }
    }
}

fn start_thread(jobs: flume::Receiver<Job>) -> io::Result<()> {
    let work = move || {
        for job in jobs {
            // Who waits for it learns that there is no result. The thread stays
            // for the others.
            let _ = catch_unwind(AssertUnwindSafe(job));
        }
    };
    let thread = thread::Builder::new().name("name-lookup".into());
    thread.spawn(work).map(drop)
}

impl Threads {
    /// The result of `work`. The caller limits how many run at the same time.
    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, String> {
        if self.busy.get() >= self.started.get() {
            match (self.start)(self.waiting.clone()) {
                Ok(()) => self.started.set(self.started.get() + 1),
                Err(e) if self.started.get() == 0 => {
                    return Err(format!("cannot start a thread: {e}"));
                }
                // The process has as many as it may. One of ours will be free.
                Err(e) => tracing::debug!("a name lookup has to wait for a thread: {e}"),
            }
        }
        let (tx, rx) = flume::bounded(1);
        let job = move || {
            // Nobody may be waiting any more.
            let _ = tx.send(work());
        };
        self.jobs.send(Box::new(job)).expect("holds a receiver");
        self.busy.set(self.busy.get() + 1);
        let result = rx.recv_async().await;
        self.busy.set(self.busy.get() - 1);
        result.map_err(|_| "the lookup failed".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::future::join_all;
    use netanvil_clock::sim;
    use std::time::Duration;

    thread_local! {
        static STARTED: Cell<usize> = const { Cell::new(0) };
        static RUNNING: Cell<usize> = const { Cell::new(0) };
        static MOST: Cell<usize> = const { Cell::new(0) };
    }

    async fn slow(host: String) -> Addrs {
        STARTED.set(STARTED.get() + 1);
        RUNNING.set(RUNNING.get() + 1);
        MOST.set(MOST.get().max(RUNNING.get()));
        netanvil_clock::sleep(Duration::from_millis(20)).await;
        RUNNING.set(RUNNING.get() - 1);
        host.parse()
            .map(|addr| vec![addr])
            .map_err(|_| "bad".into())
    }

    fn threads_alive() -> usize {
        let tasks = std::fs::read_dir("/proc/self/task").unwrap();
        tasks
            .filter_map(|task| std::fs::read_to_string(task.unwrap().path().join("comm")).ok())
            .filter(|name| name.trim() == "test-lookup")
            .count()
    }

    /// Gives the thread a name that threads of other tests do not have.
    fn named<T>(work: impl FnOnce() -> T) -> impl FnOnce() -> T {
        move || {
            unsafe { libc::prctl(libc::PR_SET_NAME, c"test-lookup".as_ptr()) };
            work()
        }
    }

    async fn soon<T>(result: impl Future<Output = T>) -> T {
        let result = compio::time::timeout(Duration::from_secs(60), result).await;
        result.expect("the test hangs")
    }

    #[compio::test]
    async fn blocking_work_shares_as_few_threads_as_possible() {
        let threads = Threads::default();
        for i in 0..50 {
            assert_eq!(soon(threads.run(named(move || i))).await, Ok(i));
        }
        assert_eq!(threads_alive(), 1);

        // At the same time, each has its own: they wait for one another.
        let all = std::sync::Arc::new(std::sync::Barrier::new(5));
        let together = || {
            let all = all.clone();
            threads.run(named(move || all.wait().is_leader()))
        };
        let results = soon(join_all((0..5).map(|_| together()))).await;
        assert_eq!(results.iter().filter(|r| **r == Ok(true)).count(), 1);
        assert_eq!(threads_alive(), 5);

        // One that panics is still there for the next.
        assert!(threads.run(|| panic!("on purpose")).await.is_err());
        let results = soon(join_all((0..5).map(|_| together()))).await;
        assert!(results.iter().all(Result::is_ok));

        drop(threads);
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while threads_alive() > 0 {
            assert!(std::time::Instant::now() < deadline, "threads stay");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[compio::test]
    async fn work_waits_for_a_thread_if_no_more_can_be_started() {
        thread_local! {
            static LEFT: Cell<usize> = const { Cell::new(0) };
        }
        let threads = Threads {
            start: |jobs| {
                let left = LEFT.get().checked_sub(1);
                LEFT.set(left.ok_or(io::ErrorKind::WouldBlock)?);
                start_thread(jobs)
            },
            ..Default::default()
        };
        // There is none that could do it.
        let error = soon(threads.run(|| ())).await.unwrap_err();
        assert!(error.contains("cannot start a thread"), "{error}");

        LEFT.set(1);
        let slow = |i| {
            threads.run(move || {
                thread::sleep(Duration::from_millis(5));
                assert_ne!(i, 0, "on purpose");
                i
            })
        };
        let results = soon(join_all((0..10).map(slow))).await;
        assert!(results[0].is_err());
        let results: Vec<_> = results[1..].iter().flatten().copied().collect();
        assert_eq!(results, Vec::from_iter(1..10));

        // More are started as soon as that is possible.
        LEFT.set(2);
        soon(join_all((1..10).map(slow))).await;
        assert_eq!((LEFT.get(), threads.started.get()), (0, 3));
    }

    #[test]
    fn one_lookup_serves_all_who_wait_for_it() {
        sim::run(async {
            let resolver = Resolver::new(Rc::default());
            let same = (0..500).map(|_| resolver.share("1.1.1.1:0", slow));
            for result in join_all(same).await {
                assert_eq!(result.unwrap()[0].to_string(), "1.1.1.1:0");
            }
            assert_eq!(STARTED.get(), 1);
            // Not remembered, and failures reach everyone too.
            assert!(resolver.share("1.1.1.1:0", slow).await.is_ok());
            let failures = join_all((0..5).map(|_| resolver.share("x", slow))).await;
            assert!(failures.iter().all(Result::is_err));
            assert_eq!(STARTED.get(), 3);
        });
    }

    #[test]
    fn different_lookups_are_limited_and_can_be_given_up() {
        sim::run(async {
            let resolver = Resolver::new(Rc::default());
            let look_up = |port: usize| {
                let host = format!("1.1.1.1:{port}");
                let resolver = &resolver;
                async move { resolver.share(&host, slow).await }
            };
            let results = join_all((0..3 * MAX_LOOKUPS).map(look_up)).await;
            assert!(results.iter().all(Result::is_ok));
            assert_eq!(MOST.get(), MAX_LOOKUPS);
            assert_eq!(STARTED.get(), 3 * MAX_LOOKUPS);

            STARTED.set(0);
            let given_up = join_all((0..3 * MAX_LOOKUPS).map(look_up));
            let timeout = Duration::from_millis(5);
            assert!(netanvil_clock::timeout(timeout, given_up).await.is_err());
            // Those that were running finish; the others never start.
            assert!(look_up(9999).await.is_ok());
            assert_eq!(STARTED.get(), MAX_LOOKUPS + 1);
            assert!(resolver.0.lookups.borrow().is_empty());
        });
    }
}
