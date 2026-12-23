//! Name resolution that cannot hold up the core.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::{poll_fn, Future};
use std::net::SocketAddr;
use std::rc::Rc;
use std::task::{Poll, Waker};

use compio::net::ToSocketAddrsAsync;

use crate::tasks::Tasks;

/// Lookups at the same time per core. The system's resolver blocks a thread
/// for each, and once compio has no more of those (256), it blocks the core.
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
        }))
    }

    /// The addresses of `host`, with port 0.
    pub(crate) async fn resolve(&self, host: &str) -> Addrs {
        self.share(host, |host| async move {
            let addrs = (host.as_str(), 0).to_socket_addrs_async().await;
            addrs.map(Iterator::collect).map_err(|e| e.to_string())
        })
        .await
    }

    async fn share<F>(&self, host: &str, look_up: impl Fn(String) -> F + Copy + 'static) -> Addrs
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
    fn start_queued<F>(self: &Rc<Self>, look_up: impl Fn(String) -> F + Copy + 'static)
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

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::future::join_all;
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
        compio::time::sleep(Duration::from_millis(20)).await;
        RUNNING.set(RUNNING.get() - 1);
        host.parse()
            .map(|addr| vec![addr])
            .map_err(|_| "bad".into())
    }

    #[compio::test]
    async fn one_lookup_serves_all_who_wait_for_it() {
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
    }

    #[compio::test]
    async fn different_lookups_are_limited_and_can_be_given_up() {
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
        assert!(compio::time::timeout(timeout, given_up).await.is_err());
        // Those that were running finish; the others never start.
        assert!(look_up(9999).await.is_ok());
        assert_eq!(STARTED.get(), MAX_LOOKUPS + 1);
        assert!(resolver.0.lookups.borrow().is_empty());
    }
}
