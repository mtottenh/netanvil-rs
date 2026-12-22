//! Keyed connection pool.
//!
//! The pool is generic over the connection so that its accounting can be
//! tested without sockets. It never performs I/O: it hands out either an idle
//! connection or the right to open one.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::oneshot::{oneshot, Receiver, Sender};

/// A connection that can sit idle in a [`Pool`].
pub trait Reusable {
    /// Whether an idle connection can still carry a request: not closed by the
    /// peer, and at a message boundary. Asked each time the connection is
    /// about to be handed out.
    fn is_reusable(&self) -> bool;
}

/// What connections are looked up by, typically the target address.
pub trait Key: Eq + Hash + Clone {}

impl<K: Eq + Hash + Clone> Key for K {}

/// Limits of a [`Pool`].
#[derive(Debug, Clone, Default)]
pub struct PoolConfig {
    /// Connections that may exist at once, idle or in use, over all keys.
    /// 0 = unlimited.
    pub max_connections: usize,
    /// Discard connections that sat idle for longer than this.
    pub idle_timeout: Option<Duration>,
}

/// Per-core pool of connections, looked up by key.
///
/// When the limit is reached, requests queue in FIFO order until a connection
/// is returned or closed. An idle connection for a different key is closed to
/// make room rather than letting requests wait for it.
pub struct Pool<K: Key, C: Reusable>(Rc<Inner<K, C>>);

struct Inner<K: Key, C: Reusable> {
    config: PoolConfig,
    state: RefCell<State<K, C>>,
}

struct State<K: Key, C: Reusable> {
    idle: HashMap<K, VecDeque<Idle<C>>>,
    /// Slots taken: idle, leased, and being opened.
    open: usize,
    waiters: VecDeque<Waiter<K, C>>,
}

struct Idle<C> {
    conn: C,
    since: Instant,
}

struct Waiter<K: Key, C: Reusable> {
    key: K,
    grant: Sender<Checkout<K, C>>,
}

/// What [`Pool::acquire`] hands out.
pub enum Checkout<K: Key, C: Reusable> {
    /// An idle connection.
    Reused(Lease<K, C>),
    /// Permission to open a new connection.
    Vacant(Vacancy<K, C>),
}

/// One slot of the pool's limit. Freed on drop, or passed on to the next
/// request in line.
struct Slot<K: Key, C: Reusable> {
    /// `None` once the slot was handed to an idle connection.
    pool: Option<Rc<Inner<K, C>>>,
}

/// The right to open one connection. Dropping it gives the slot back.
pub struct Vacancy<K: Key, C: Reusable> {
    key: K,
    slot: Slot<K, C>,
}

/// A connection in use.
///
/// Dropping the lease closes the connection, so a request that fails, times
/// out or is cancelled can neither leak its slot nor pass a connection in an
/// unknown state on to the next request. Reuse has to be asked for with
/// [`Lease::release`].
pub struct Lease<K: Key, C: Reusable> {
    // Field order matters: the connection is closed before its slot is freed.
    conn: C,
    key: K,
    slot: Slot<K, C>,
}

impl<K: Key, C: Reusable> Pool<K, C> {
    pub fn new(config: PoolConfig) -> Self {
        Self(Rc::new(Inner {
            config,
            state: RefCell::new(State {
                idle: HashMap::new(),
                open: 0,
                waiters: VecDeque::new(),
            }),
        }))
    }

    /// The configured connection limit (0 = unlimited).
    pub fn limit(&self) -> usize {
        self.0.config.max_connections
    }

    /// Connections idle in the pool.
    pub fn idle(&self) -> usize {
        self.0.state.borrow().idle.values().map(VecDeque::len).sum()
    }

    /// Connections that exist or are being opened, idle ones included.
    pub fn open(&self) -> usize {
        self.0.state.borrow().open
    }

    /// Get an idle connection for `key`, or permission to open one, waiting
    /// for a slot if the pool is at its limit. The wait is unbounded; callers
    /// apply their request timeout.
    pub async fn acquire(&self, key: &K) -> Checkout<K, C> {
        if let Some(checkout) = self.try_acquire(key) {
            return checkout;
        }
        let (grant, granted) = oneshot();
        self.0.state.borrow_mut().waiters.push_back(Waiter {
            key: key.clone(),
            grant,
        });
        let checkout = Granted(granted)
            .wait()
            .await
            .expect("waiters are only dropped with the pool");
        match checkout {
            // Handed over straight after its last request; the server may have
            // closed it with that response.
            Checkout::Reused(lease) if !lease.conn.is_reusable() => {
                Checkout::Vacant(lease.into_vacancy())
            }
            checkout => checkout,
        }
    }

    fn try_acquire(&self, key: &K) -> Option<Checkout<K, C>> {
        while let Some(idle) = self.0.pop_idle(key) {
            let lease = Lease {
                conn: idle.conn,
                key: key.clone(),
                slot: Slot::new(&self.0),
            };
            let expired = self
                .0
                .config
                .idle_timeout
                .is_some_and(|limit| idle.since.elapsed() > limit);
            if !expired && lease.conn.is_reusable() {
                return Some(Checkout::Reused(lease));
            }
            // Dropping the lease closes the stale connection.
        }

        let limit = self.0.config.max_connections;
        if limit > 0 && self.open() >= limit {
            let evicted = self.0.pop_oldest_idle()?;
            drop(evicted); // its slot is reused below
        } else {
            self.0.state.borrow_mut().open += 1;
        }
        Some(Checkout::Vacant(Vacancy {
            key: key.clone(),
            slot: Slot::new(&self.0),
        }))
    }
}

/// Returns a grant that arrives after the waiting request was cancelled.
struct Granted<K: Key, C: Reusable>(Receiver<Checkout<K, C>>);

impl<K: Key, C: Reusable> Granted<K, C> {
    async fn wait(mut self) -> Option<Checkout<K, C>> {
        (&mut self.0).await
    }
}

impl<K: Key, C: Reusable> Drop for Granted<K, C> {
    fn drop(&mut self) {
        if let Some(Checkout::Reused(lease)) = self.0.take() {
            lease.release();
        }
        // An unused vacancy frees its slot by being dropped.
    }
}

impl<K: Key, C: Reusable> Inner<K, C> {
    fn pop_idle(&self, key: &K) -> Option<Idle<C>> {
        let mut state = self.state.borrow_mut();
        let queue = state.idle.get_mut(key)?;
        let idle = queue.pop_front();
        if queue.is_empty() {
            state.idle.remove(key);
        }
        idle
    }

    fn pop_oldest_idle(&self) -> Option<Idle<C>> {
        let key = {
            let state = self.state.borrow();
            let (key, _) = state
                .idle
                .iter()
                .filter_map(|(key, queue)| Some((key, queue.front()?.since)))
                .min_by_key(|(_, since)| *since)?;
            key.clone()
        };
        self.pop_idle(&key)
    }

    /// Next request in line that is still interested.
    fn next_waiter(&self) -> Option<Waiter<K, C>> {
        let mut state = self.state.borrow_mut();
        loop {
            let waiter = state.waiters.pop_front()?;
            if !waiter.grant.is_abandoned() {
                return Some(waiter);
            }
        }
    }
}

impl<K: Key, C: Reusable> Slot<K, C> {
    fn new(pool: &Rc<Inner<K, C>>) -> Self {
        Self {
            pool: Some(pool.clone()),
        }
    }
}

impl<K: Key, C: Reusable> Drop for Slot<K, C> {
    fn drop(&mut self) {
        let Some(pool) = self.pool.take() else {
            return;
        };
        match pool.next_waiter() {
            Some(Waiter { key, grant }) => {
                let vacancy = Vacancy {
                    key,
                    slot: Slot::new(&pool),
                };
                // Cannot fail: the waiter was checked and nothing ran since.
                // Were it to, dropping the vacancy would serve the next one.
                let _ = grant.send(Checkout::Vacant(vacancy));
            }
            None => pool.state.borrow_mut().open -= 1,
        }
    }
}

impl<K: Key, C: Reusable> Vacancy<K, C> {
    /// Put a newly opened connection into the slot.
    pub fn fill(self, conn: C) -> Lease<K, C> {
        Lease {
            conn,
            key: self.key,
            slot: self.slot,
        }
    }
}

impl<K: Key, C: Reusable> Lease<K, C> {
    pub fn conn(&mut self) -> &mut C {
        &mut self.conn
    }

    /// Return the connection for reuse. Only correct at a message boundary.
    pub fn release(self) {
        let Lease {
            conn,
            key,
            mut slot,
        } = self;
        let pool = slot.pool.take().expect("a lease holds its slot");
        let Some(waiter) = pool.next_waiter() else {
            // The slot stays taken, now by the idle connection.
            pool.state
                .borrow_mut()
                .idle
                .entry(key)
                .or_default()
                .push_back(Idle {
                    conn,
                    since: Instant::now(),
                });
            return;
        };
        slot.pool = Some(pool);
        let checkout = if waiter.key == key {
            Checkout::Reused(Lease { conn, key, slot })
        } else {
            // The slot is needed for another target.
            drop(conn);
            Checkout::Vacant(Vacancy {
                key: waiter.key,
                slot,
            })
        };
        let _ = waiter.grant.send(checkout);
    }

    fn into_vacancy(self) -> Vacancy<K, C> {
        let Lease { conn, key, slot } = self;
        drop(conn);
        Vacancy { key, slot }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    #[derive(Default)]
    struct Shared {
        alive: Cell<usize>,
        stale: Cell<bool>,
    }

    struct Conn {
        id: u32,
        shared: Rc<Shared>,
    }

    impl Conn {
        fn new(id: u32, shared: &Rc<Shared>) -> Self {
            shared.alive.set(shared.alive.get() + 1);
            Self {
                id,
                shared: shared.clone(),
            }
        }
    }

    impl Drop for Conn {
        fn drop(&mut self) {
            self.shared.alive.set(self.shared.alive.get() - 1);
        }
    }

    impl Reusable for Conn {
        fn is_reusable(&self) -> bool {
            !self.shared.stale.get()
        }
    }

    type TestPool = Pool<&'static str, Conn>;

    fn pool(max_connections: usize) -> (TestPool, Rc<Shared>) {
        let pool = Pool::new(PoolConfig {
            max_connections,
            idle_timeout: None,
        });
        (pool, Rc::default())
    }

    fn poll<F: Future>(f: std::pin::Pin<&mut F>) -> Poll<F::Output> {
        f.poll(&mut Context::from_waker(Waker::noop()))
    }

    /// Acquire without waiting; panics if the request would have to queue.
    fn now(pool: &TestPool, key: &'static str) -> Checkout<&'static str, Conn> {
        match poll(pin!(pool.acquire(&key))) {
            Poll::Ready(c) => c,
            Poll::Pending => panic!("would wait"),
        }
    }

    fn open(pool: &TestPool, key: &'static str, conn: Conn) -> Lease<&'static str, Conn> {
        match now(pool, key) {
            Checkout::Vacant(v) => v.fill(conn),
            Checkout::Reused(l) => panic!("reused connection {}", l.conn.id),
        }
    }

    #[test]
    fn connections_are_reused_only_for_their_key() {
        let (pool, shared) = pool(0);
        open(&pool, "a", Conn::new(1, &shared)).release();
        assert!(matches!(now(&pool, "b"), Checkout::Vacant(_)));
        match now(&pool, "a") {
            Checkout::Reused(l) => assert_eq!(l.conn.id, 1),
            Checkout::Vacant(_) => panic!("not reused"),
        }
    }

    #[test]
    fn dropped_lease_closes_connection_and_frees_slot() {
        let (pool, shared) = pool(1);
        drop(open(&pool, "a", Conn::new(1, &shared)));
        assert_eq!((pool.open(), pool.idle(), shared.alive.get()), (0, 0, 0));
        drop(now(&pool, "a")); // an unused vacancy frees its slot as well
        assert_eq!(pool.open(), 0);
    }

    #[test]
    fn stale_idle_connection_is_replaced() {
        let (pool, shared) = pool(1);
        open(&pool, "a", Conn::new(1, &shared)).release();
        shared.stale.set(true);
        assert!(matches!(now(&pool, "a"), Checkout::Vacant(_)));
        assert_eq!((pool.open(), shared.alive.get()), (0, 0));
    }

    #[test]
    fn idle_timeout_discards_old_connections() {
        let shared = Rc::default();
        let pool = Pool::new(PoolConfig {
            max_connections: 0,
            idle_timeout: Some(Duration::ZERO),
        });
        open(&pool, "a", Conn::new(1, &shared)).release();
        std::thread::sleep(Duration::from_millis(1));
        assert!(matches!(now(&pool, "a"), Checkout::Vacant(_)));
    }

    #[test]
    fn idle_connection_of_another_key_makes_room() {
        let (pool, shared) = pool(1);
        open(&pool, "a", Conn::new(1, &shared)).release();
        let _lease = open(&pool, "b", Conn::new(2, &shared));
        assert_eq!((pool.open(), pool.idle(), shared.alive.get()), (1, 0, 1));
    }

    #[test]
    fn waiters_are_served_in_order() {
        let (pool, shared) = pool(1);
        let lease = open(&pool, "a", Conn::new(1, &shared));
        let mut first = pin!(pool.acquire(&"a"));
        let mut second = pin!(pool.acquire(&"b"));
        assert!(poll(first.as_mut()).is_pending());
        assert!(poll(second.as_mut()).is_pending());

        lease.release();
        assert!(poll(second.as_mut()).is_pending());
        let Poll::Ready(Checkout::Reused(lease)) = poll(first.as_mut()) else {
            panic!("first waiter did not get the connection");
        };
        assert_eq!(lease.conn.id, 1);

        // The second waits for another target, so the connection is closed.
        lease.release();
        assert!(matches!(
            poll(second.as_mut()),
            Poll::Ready(Checkout::Vacant(_))
        ));
        assert_eq!(shared.alive.get(), 0);
    }

    #[test]
    fn failed_request_passes_its_slot_to_a_waiter() {
        let (pool, shared) = pool(1);
        let lease = open(&pool, "a", Conn::new(1, &shared));
        let mut waiting = pin!(pool.acquire(&"a"));
        assert!(poll(waiting.as_mut()).is_pending());
        drop(lease);
        let Poll::Ready(Checkout::Vacant(_vacancy)) = poll(waiting.as_mut()) else {
            panic!("slot was not passed on");
        };
        assert_eq!(pool.open(), 1);
    }

    #[test]
    fn cancelled_waiters_do_not_leak() {
        let (pool, shared) = pool(1);
        let lease = open(&pool, "a", Conn::new(1, &shared));
        {
            // Cancelled before anything was granted.
            let mut waiting = pin!(pool.acquire(&"a"));
            assert!(poll(waiting.as_mut()).is_pending());
        }
        {
            // Cancelled after the grant, before noticing it.
            let mut waiting = pin!(pool.acquire(&"a"));
            assert!(poll(waiting.as_mut()).is_pending());
            lease.release();
            assert_eq!(pool.idle(), 0);
        }
        assert_eq!((pool.open(), pool.idle()), (1, 1));
    }

    #[test]
    fn dropping_the_pool_closes_idle_connections() {
        let (pool, shared) = pool(0);
        open(&pool, "a", Conn::new(1, &shared)).release();
        assert_eq!(shared.alive.get(), 1);
        drop(pool);
        assert_eq!(shared.alive.get(), 0);
    }
}
