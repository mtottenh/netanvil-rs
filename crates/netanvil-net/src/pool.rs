//! Keyed connection pool.
//!
//! The pool is generic over the connection so that its accounting can be
//! tested without sockets. It never performs I/O: it hands out either an idle
//! connection or the right to open one.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::attempt::Attempt;
use crate::oneshot::{oneshot, Receiver, Sender};

/// A connection that can sit idle in a [`Pool`].
pub trait Reusable {
    /// Whether an idle connection can still carry a request: not closed by the
    /// peer, and at a message boundary. Asked each time the connection is
    /// about to be handed out.
    fn is_reusable(&self) -> bool;
}

/// What connections are looked up by.
pub trait Key: Eq + Clone {
    /// What the connection limit applies to, typically the target address.
    /// Connections of one scope compete for its slots; scopes do not affect
    /// each other.
    type Scope: Eq + Hash + Clone;

    fn scope(&self) -> Self::Scope;
}

impl Key for SocketAddr {
    type Scope = SocketAddr;

    fn scope(&self) -> SocketAddr {
        *self
    }
}

/// How many releases may pass over the request at the head of the queue in
/// favour of one that can use the released connection as it is.
///
/// Strict FIFO order would close and reopen connections all the time when
/// requests of different keys queue in one scope. No bound would starve a key
/// whose connections are all gone.
const MAX_BYPASS: usize = 32;

/// Limits of a [`Pool`].
#[derive(Debug, Clone, Default)]
pub struct PoolConfig {
    /// Connections that may exist at once per [scope](Key::Scope), idle or in
    /// use. 0 = unlimited.
    pub max_connections: usize,
    /// Discard connections that sat idle for longer than this.
    pub idle_timeout: Option<Duration>,
}

/// Per-core pool of connections, looked up by key.
///
/// When a scope is at its limit, requests queue for a connection to be
/// returned or closed. They are served in FIFO order, except that a returned
/// connection goes to the first request with a matching key, which may
/// overtake others a limited number of times. An idle connection for a
/// different key is closed to make room rather than letting requests wait.
pub struct Pool<K: Key, C: Reusable> {
    config: PoolConfig,
    scopes: RefCell<Scopes<K, C>>,
}

type Scopes<K, C> = HashMap<<K as Key>::Scope, Rc<Scope<K, C>>>;

/// Connections that share one limit.
struct Scope<K: Key, C: Reusable> {
    /// Oldest first.
    idle: RefCell<VecDeque<Idle<K, C>>>,
    /// Slots taken: idle, leased, and being opened.
    open: Cell<usize>,
    waiters: RefCell<VecDeque<Waiter<K, C>>>,
    /// Times the request at the head of the queue was passed over.
    bypassed: Cell<usize>,
}

struct Idle<K, C> {
    key: K,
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

/// One slot of a scope's limit. Freed on drop, or passed on to the next
/// request in line.
struct Slot<K: Key, C: Reusable> {
    /// `None` once the slot was handed to an idle connection.
    scope: Option<Rc<Scope<K, C>>>,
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
        Self {
            config,
            scopes: RefCell::default(),
        }
    }

    /// The configured connection limit per scope (0 = unlimited).
    pub fn limit(&self) -> usize {
        self.config.max_connections
    }

    /// Connections idle in the pool.
    pub fn idle(&self) -> usize {
        let scopes = self.scopes.borrow();
        scopes.values().map(|s| s.idle.borrow().len()).sum()
    }

    /// Connections that exist or are being opened, idle ones included.
    pub fn open(&self) -> usize {
        self.scopes.borrow().values().map(|s| s.open.get()).sum()
    }

    /// Get an idle connection for `key`, or permission to open one, waiting
    /// for a slot if its scope is at the limit. The wait is unbounded; callers
    /// apply their request timeout.
    pub async fn acquire(&self, key: &K) -> Checkout<K, C> {
        let scope = self.scope(key);
        if let Some(checkout) = self.take_or_open(&scope, key) {
            return checkout;
        }
        let (grant, granted) = oneshot();
        scope.waiters.borrow_mut().push_back(Waiter {
            key: key.clone(),
            grant,
        });
        drop(scope);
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

    /// Like [`acquire`](Self::acquire), but `None` instead of waiting.
    pub fn try_acquire(&self, key: &K) -> Option<Checkout<K, C>> {
        self.take_or_open(&self.scope(key), key)
    }

    /// Like [`acquire`](Self::acquire), reporting a wait to `attempt`.
    pub async fn acquire_for(&self, key: &K, attempt: &Attempt) -> Checkout<K, C> {
        if let Some(checkout) = self.try_acquire(key) {
            return checkout;
        }
        attempt.queued(self.limit());
        let checkout = self.acquire(key).await;
        attempt.dequeued();
        checkout
    }

    fn scope(&self, key: &K) -> Rc<Scope<K, C>> {
        let mut scopes = self.scopes.borrow_mut();
        scopes.entry(key.scope()).or_default().clone()
    }

    fn take_or_open(&self, scope: &Rc<Scope<K, C>>, key: &K) -> Option<Checkout<K, C>> {
        while let Some(idle) = scope.pop_idle(key) {
            let lease = Lease {
                conn: idle.conn,
                key: idle.key,
                slot: Slot::new(scope),
            };
            let limit = self.config.idle_timeout;
            let expired = limit.is_some_and(|limit| idle.since.elapsed() > limit);
            if !expired && lease.conn.is_reusable() {
                return Some(Checkout::Reused(lease));
            }
            // Dropping the lease closes the stale connection.
        }

        let limit = self.config.max_connections;
        if limit > 0 && scope.open.get() >= limit {
            let evicted = scope.idle.borrow_mut().pop_front()?;
            drop(evicted); // its slot is reused below
        } else {
            scope.open.set(scope.open.get() + 1);
        }
        Some(Checkout::Vacant(Vacancy {
            key: key.clone(),
            slot: Slot::new(scope),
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

impl<K: Key, C: Reusable> Default for Scope<K, C> {
    fn default() -> Self {
        Self {
            idle: RefCell::default(),
            open: Cell::new(0),
            waiters: RefCell::default(),
            bypassed: Cell::new(0),
        }
    }
}

impl<K: Key, C: Reusable> Scope<K, C> {
    fn pop_idle(&self, key: &K) -> Option<Idle<K, C>> {
        let mut idle = self.idle.borrow_mut();
        let at = idle.iter().position(|idle| idle.key == *key)?;
        idle.remove(at)
    }

    /// Next request in line that is still interested.
    fn next_waiter(&self) -> Option<Waiter<K, C>> {
        let mut waiters = self.waiters.borrow_mut();
        self.bypassed.set(0);
        while let Some(waiter) = waiters.pop_front() {
            if !waiter.grant.is_abandoned() {
                return Some(waiter);
            }
        }
        None
    }

    /// The request to serve with a connection for `key`: the first that can
    /// use it, unless the head of the queue has been passed over too often.
    fn next_waiter_for(&self, key: &K) -> Option<Waiter<K, C>> {
        let mut waiters = self.waiters.borrow_mut();
        while waiters.front().is_some_and(|w| w.grant.is_abandoned()) {
            waiters.pop_front();
            self.bypassed.set(0);
        }
        if self.bypassed.get() < MAX_BYPASS {
            let matches = |w: &Waiter<K, C>| w.key == *key && !w.grant.is_abandoned();
            if let Some(at @ 1..) = waiters.iter().position(matches) {
                self.bypassed.set(self.bypassed.get() + 1);
                return waiters.remove(at);
            }
        }
        drop(waiters);
        self.next_waiter()
    }
}

impl<K: Key, C: Reusable> Slot<K, C> {
    fn new(scope: &Rc<Scope<K, C>>) -> Self {
        Self {
            scope: Some(scope.clone()),
        }
    }
}

impl<K: Key, C: Reusable> Drop for Slot<K, C> {
    fn drop(&mut self) {
        let Some(scope) = self.scope.take() else {
            return;
        };
        match scope.next_waiter() {
            Some(Waiter { key, grant }) => {
                let vacancy = Vacancy {
                    key,
                    slot: Slot::new(&scope),
                };
                // Cannot fail: the waiter was checked and nothing ran since.
                // Were it to, dropping the vacancy would serve the next one.
                let _ = grant.send(Checkout::Vacant(vacancy));
            }
            None => scope.open.set(scope.open.get() - 1),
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
        let scope = slot.scope.take().expect("a lease holds its slot");
        let Some(waiter) = scope.next_waiter_for(&key) else {
            // The slot stays taken, now by the idle connection.
            scope.idle.borrow_mut().push_back(Idle {
                key,
                conn,
                since: Instant::now(),
            });
            return;
        };
        slot.scope = Some(scope);
        let checkout = if waiter.key == key {
            Checkout::Reused(Lease { conn, key, slot })
        } else {
            // The slot is needed for another kind of connection.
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

    /// The first character is the scope.
    impl Key for &'static str {
        type Scope = char;

        fn scope(&self) -> char {
            self.chars().next().unwrap()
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
    fn recently_used_connections_survive_the_idle_timeout() {
        let shared = Rc::default();
        let pool = Pool::new(PoolConfig {
            max_connections: 0,
            idle_timeout: Some(Duration::from_secs(3600)),
        });
        open(&pool, "a", Conn::new(1, &shared)).release();
        assert!(matches!(now(&pool, "a"), Checkout::Reused(_)));
    }

    #[test]
    fn oldest_idle_connection_makes_room_for_another_key() {
        let (pool, shared) = pool(2);
        let first = open(&pool, "a1", Conn::new(1, &shared));
        open(&pool, "a2", Conn::new(2, &shared)).release();
        first.release();
        let _lease = open(&pool, "a3", Conn::new(3, &shared));
        assert_eq!((pool.open(), pool.idle(), shared.alive.get()), (2, 1, 2));
        assert!(matches!(now(&pool, "a1"), Checkout::Reused(_)));
    }

    #[test]
    fn scopes_do_not_compete() {
        let (pool, shared) = pool(1);
        let _busy = open(&pool, "a", Conn::new(1, &shared));
        let mut waiting = pin!(pool.acquire(&"a"));
        assert!(poll(waiting.as_mut()).is_pending());

        // Neither blocked by the other scope, nor taken away from it.
        for _ in 0..3 {
            match now(&pool, "b") {
                Checkout::Vacant(v) => v.fill(Conn::new(2, &shared)).release(),
                Checkout::Reused(l) => l.release(),
            }
            assert!(poll(waiting.as_mut()).is_pending());
        }
        assert_eq!((pool.open(), pool.idle()), (2, 1));
    }

    #[test]
    fn waiters_are_served_in_order() {
        let (pool, shared) = pool(1);
        let mut lease = open(&pool, "a", Conn::new(1, &shared));
        let mut waiting: Vec<_> = (0..3).map(|_| Box::pin(pool.acquire(&"a"))).collect();
        for w in &mut waiting {
            assert!(poll(w.as_mut()).is_pending());
        }
        while !waiting.is_empty() {
            lease.release();
            let Poll::Ready(Checkout::Reused(next)) = poll(waiting.remove(0).as_mut()) else {
                panic!("first waiter did not get the connection");
            };
            assert_eq!(next.conn.id, 1);
            assert!(waiting.iter_mut().all(|w| poll(w.as_mut()).is_pending()));
            lease = next;
        }
    }

    #[test]
    fn released_connection_prefers_its_own_key_but_does_not_starve_others() {
        let (pool, shared) = pool(1);
        let mut lease = open(&pool, "a1", Conn::new(1, &shared));
        let mut other = pin!(pool.acquire(&"a2"));
        assert!(poll(other.as_mut()).is_pending());

        for _ in 0..MAX_BYPASS {
            let mut same = pin!(pool.acquire(&"a1"));
            assert!(poll(same.as_mut()).is_pending());
            lease.release();
            assert!(poll(other.as_mut()).is_pending());
            let Poll::Ready(Checkout::Reused(next)) = poll(same.as_mut()) else {
                panic!("connection was not kept");
            };
            lease = next;
        }

        let mut same = pin!(pool.acquire(&"a1"));
        assert!(poll(same.as_mut()).is_pending());
        lease.release();
        assert!(poll(same.as_mut()).is_pending());
        let Poll::Ready(Checkout::Vacant(_vacancy)) = poll(other.as_mut()) else {
            panic!("passed over too often");
        };
        assert_eq!((pool.open(), shared.alive.get()), (1, 0));
    }

    #[test]
    fn connection_that_went_stale_on_handover_is_replaced() {
        let (pool, shared) = pool(1);
        let lease = open(&pool, "a", Conn::new(1, &shared));
        let mut waiting = pin!(pool.acquire(&"a"));
        assert!(poll(waiting.as_mut()).is_pending());
        lease.release();
        shared.stale.set(true);
        let Poll::Ready(Checkout::Vacant(_vacancy)) = poll(waiting.as_mut()) else {
            panic!("stale connection was handed out");
        };
        assert_eq!((pool.open(), shared.alive.get()), (1, 0));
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
