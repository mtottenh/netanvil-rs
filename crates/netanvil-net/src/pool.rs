//! Keyed connection pool.
//!
//! The pool is generic over the connection so that its accounting can be
//! tested without sockets. It performs no I/O except for closing connections:
//! it hands out either an idle one or the right to open one.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::hash::Hash;
use std::net::SocketAddr;
use std::pin::Pin;
use std::rc::Rc;
use std::time::{Duration, Instant};

use compio::runtime::Runtime;
use netanvil_types::{ConnectionUse, ExecutionError};

use crate::attempt::Attempt;
use crate::oneshot::{oneshot, Receiver, Sender};
use crate::reply_times::ReplyTimes;
use crate::wait::Next;

/// A connection that can sit idle in a [`Pool`].
pub trait Reusable: 'static {
    /// Whether an idle connection can still carry a request: not closed by the
    /// peer, and at a message boundary. Asked each time the connection is
    /// about to be handed out.
    fn is_reusable(&self) -> bool;

    /// Close the connection. Returns what to wait for if that takes longer:
    /// an operation that was just cancelled uses the socket until the kernel
    /// has confirmed it. See [`close_socket`](crate::close_socket).
    fn close(self) -> Option<Closing>
    where
        Self: Sized,
    {
        None
    }
}

/// Resolves once a connection no longer has a file descriptor.
pub type Closing = Pin<Box<dyn Future<Output = ()>>>;

/// What connections are looked up by.
pub trait Key: Eq + Clone + 'static {
    /// Where the connection leads. Limits and fairness are about targets;
    /// connections to one target may still be of different kinds.
    type Target: Eq + Hash + Clone;

    fn target(&self) -> Self::Target;
}

impl Key for SocketAddr {
    type Target = SocketAddr;

    fn target(&self) -> SocketAddr {
        *self
    }
}

/// How many releases may pass over a request that cannot use the released
/// connection in favour of one that can use it as it is.
///
/// Strict FIFO order would close and reopen connections all the time when
/// requests of different keys queue together. No bound would starve a key
/// whose connections are all gone.
const MAX_BYPASS: usize = 32;

/// Limits of a [`Pool`]. 0 = unlimited.
#[derive(Debug, Clone, Default)]
pub struct PoolConfig {
    /// Connections that may exist at once per [target](Key::Target), idle or
    /// in use.
    pub max_connections: usize,
    /// Connections that may exist at once over all targets.
    pub max_total: usize,
    /// Discard connections that sat idle for longer than this.
    pub idle_timeout: Option<Duration>,
}

/// Per-core pool of connections, looked up by key.
///
/// When a target is at its limit, requests queue for a connection to be
/// returned or closed. They are served in FIFO order, except that a returned
/// connection goes to the first request with a matching key, which may
/// overtake others a limited number of times. An idle connection for a
/// different key is closed to make room rather than letting requests wait.
///
/// When all targets together are at the total limit, a slot that becomes free
/// goes to the waiting target with the fewest connections, and a target can
/// only be made to give up connections while it has more than its share. A
/// target that stalls and hoards connections thus delays the others until some
/// of its requests time out, but cannot shut them out.
pub struct Pool<K: Key, C: Reusable>(Rc<Shared<K, C>>);

type Targets<K, C> = HashMap<<K as Key>::Target, Rc<Target<K, C>>>;

struct Shared<K: Key, C: Reusable> {
    config: PoolConfig,
    targets: RefCell<Targets<K, C>>,
    /// Slots taken over all targets.
    open: Cell<usize>,
    /// Requests that are queued and still interested.
    waiting: Cell<usize>,
    /// Numbers waiters in order of arrival.
    arrivals: Cell<u64>,
    /// Times a target without any connection was passed over.
    bypassed: Cell<usize>,
}

struct Target<K: Key, C: Reusable> {
    /// Oldest first.
    idle: RefCell<VecDeque<Idle<K, C>>>,
    /// Slots taken: idle, leased, and being opened.
    open: Cell<usize>,
    waiters: RefCell<VecDeque<Waiter<K, C>>>,
    /// Times the request at the head of the queue was passed over.
    bypassed: Cell<usize>,
    /// The next request to serve is the last in line, not the first.
    newest_next: Cell<bool>,
    /// Do not keep idle connections.
    retired: Cell<bool>,
    /// Of requests that [`Pool::acquire_for`] served.
    replies: Rc<ReplyTimes>,
}

struct Idle<K, C> {
    key: K,
    conn: C,
    since: Instant,
}

struct Waiter<K: Key, C: Reusable> {
    key: K,
    arrival: u64,
    grant: Sender<Checkout<K, C>>,
}

/// What [`Pool::acquire`] hands out.
pub enum Checkout<K: Key, C: Reusable> {
    /// An idle connection.
    Reused(Lease<K, C>),
    /// Permission to open a new connection.
    Vacant(Vacancy<K, C>),
}

/// The right to one connection to a target. Freed on drop, or passed on to
/// the next request in line.
struct Slot<K: Key, C: Reusable> {
    /// `None` once the slot was handed to an idle connection.
    owner: Option<Owner<K, C>>,
}

struct Owner<K: Key, C: Reusable> {
    pool: Rc<Shared<K, C>>,
    target: Rc<Target<K, C>>,
}

/// The right to open one connection. Dropping it gives the slot back.
///
/// A socket opened with it has to be [put into it](Self::fill) at once, before
/// waiting for the connection to be established. If the request is cancelled
/// meanwhile, the slot must not be free while the socket still exists.
pub struct Vacancy<K: Key, C: Reusable> {
    /// `None` once taken apart.
    parts: Option<(K, Slot<K, C>)>,
    /// The connection that had the slot before, until it is closed.
    closing: Option<Closing>,
}

/// A connection in use.
///
/// Dropping the lease closes the connection, so a request that fails, times
/// out or is cancelled can neither leak its slot nor pass a connection in an
/// unknown state on to the next request. Reuse has to be asked for with
/// [`Lease::release`].
///
/// The slot is freed once the connection is really closed. Otherwise the file
/// descriptors of many requests that time out together, and those of the
/// requests that take their place, would exist at once.
pub struct Lease<K: Key, C: Reusable> {
    /// `None` once taken apart.
    parts: Option<(C, K, Slot<K, C>)>,
}

impl<K: Key, C: Reusable> Pool<K, C> {
    pub fn new(config: PoolConfig) -> Self {
        Self(Rc::new(Shared {
            config,
            targets: RefCell::default(),
            open: Cell::new(0),
            waiting: Cell::new(0),
            arrivals: Cell::new(0),
            bypassed: Cell::new(0),
        }))
    }

    /// Connections idle in the pool.
    pub fn idle(&self) -> usize {
        let targets = self.0.targets.borrow();
        targets.values().map(|t| t.idle.borrow().len()).sum()
    }

    /// Connections that exist or are being opened, idle ones included.
    pub fn open(&self) -> usize {
        self.0.open.get()
    }

    /// Requests waiting for a connection.
    pub fn waiting(&self) -> usize {
        self.0.waiting.get()
    }

    /// Both numbers, and whether the limit over all targets is what lets requests
    /// wait.
    pub fn connection_use(&self) -> ConnectionUse {
        ConnectionUse {
            open: self.open() as u64,
            waiting: self.waiting() as u64,
            at_file_limit: self.waiting() > 0 && self.0.is_full(),
            has_streams: false,
        }
    }

    /// Get an idle connection for `key`, or permission to open one, waiting
    /// for a slot if a limit is reached. The wait is unbounded; callers apply
    /// their request timeout.
    pub async fn acquire(&self, key: &K) -> Checkout<K, C> {
        let target = self.target(key);
        if let Some(checkout) = self.take_or_open(&target, key) {
            return checkout.ready().await;
        }
        let (grant, granted) = oneshot();
        let pool = &*self.0;
        let arrival = pool.arrivals.get();
        pool.arrivals.set(arrival + 1);
        pool.waiting.set(pool.waiting.get() + 1);
        target.waiters.borrow_mut().push_back(Waiter {
            key: key.clone(),
            arrival,
            grant,
        });
        drop(target);
        let granted = Granted {
            checkout: granted,
            waiting: &pool.waiting,
        };
        let checkout = granted
            .wait()
            .await
            .expect("waiters are only dropped with the pool");
        match checkout {
            // Handed over straight after its last request; the server may have
            // closed it with that response.
            Checkout::Reused(lease) if !lease.is_reusable() => {
                Checkout::Vacant(lease.close().await)
            }
            checkout => checkout.ready().await,
        }
    }

    /// Of all requests to the target of `key` that wait when it gets the next
    /// slot, serve the one that has waited for the shortest time.
    pub fn serve_newest_next(&self, key: &K) {
        self.target(key).newest_next.set(true);
    }

    /// Like [`acquire`](Self::acquire), but `None` instead of waiting for a
    /// slot.
    pub async fn try_acquire(&self, key: &K) -> Option<Checkout<K, C>> {
        let checkout = self.take_or_open(&self.target(key), key)?;
        Some(checkout.ready().await)
    }

    /// Like [`acquire`](Self::acquire), for a request that is sent as soon as
    /// it has a connection.
    ///
    /// Fails with [`PoolExhausted`](netanvil_types::ClientError) if it got one so late that a
    /// reply is not to be expected before it times out. Sent all the same, it
    /// would keep the connection from requests that can still be answered, and
    /// cost the connection when it times out.
    pub async fn acquire_for(
        &self,
        key: &K,
        attempt: &Attempt,
    ) -> Result<Checkout<K, C>, ExecutionError> {
        let target = self.target(key);
        if let Some(checkout) = self.take_or_open(&target, key) {
            let checkout = checkout.ready().await;
            attempt.wait().has_connection(&target.replies);
            return Ok(checkout);
        }
        let (wait, replies) = (attempt.wait(), &target.replies);
        target.will_serve(wait.begins(self.exhausted_limit(key), replies));
        let checkout = self.acquire(key).await;
        match wait.ends(replies) {
            Ok(next) => target.will_serve(next),
            Err(e) => {
                checkout.pass_on();
                return Err(e);
            }
        }
        wait.has_connection(replies);
        Ok(checkout)
    }

    /// The limit that a request for `key` has to wait for.
    pub fn exhausted_limit(&self, key: &K) -> usize {
        if self.0.has_room(&self.target(key)) {
            self.0.config.max_total
        } else {
            self.0.config.max_connections
        }
    }

    /// Close the connections to all targets for which `keep` is false: idle
    /// ones now, the others after the requests that use them or already wait
    /// for them. A later request to such a target is served as usual.
    pub fn retire(&self, keep: impl Fn(&K::Target) -> bool) {
        let mut retired = Vec::new();
        self.0.targets.borrow_mut().retain(|name, target| {
            if keep(name) {
                return true;
            }
            target.retired.set(true);
            retired.push(target.clone());
            // The rest of the pool does not need to know about it any more
            // once nothing uses it.
            target.open.get() > target.idle.borrow().len() || !target.waiters.borrow().is_empty()
        });
        for target in retired {
            // Not in a `while let`, which would keep the borrow for the body.
            loop {
                let Some(idle) = target.idle.borrow_mut().pop_front() else {
                    break;
                };
                drop(self.lease(idle, &target));
            }
        }
    }

    fn target(&self, key: &K) -> Rc<Target<K, C>> {
        let mut targets = self.0.targets.borrow_mut();
        targets.entry(key.target()).or_default().clone()
    }

    fn lease(&self, idle: Idle<K, C>, target: &Rc<Target<K, C>>) -> Lease<K, C> {
        Lease::new(idle.conn, idle.key, Slot::of(&self.0, target))
    }

    fn take_or_open(&self, target: &Rc<Target<K, C>>, key: &K) -> Option<Checkout<K, C>> {
        target.retired.set(false);
        while let Some(idle) = target.pop_idle(key) {
            let limit = self.0.config.idle_timeout;
            let expired = limit.is_some_and(|limit| netanvil_clock::since(idle.since) > limit);
            let lease = self.lease(idle, target);
            if !expired && lease.is_reusable() {
                return Some(Checkout::Reused(lease));
            }
            // Dropping the lease closes the stale connection.
        }

        let mut evicted = None;
        if !self.0.has_room(target) {
            // The slot of the evicted connection is reused.
            evicted = Some(target.idle.borrow_mut().pop_front()?);
        } else {
            if self.0.is_full() {
                let (loser, idle) = self.0.evict_for(target)?;
                evicted = Some(idle);
                self.0.vacate(&loser);
            }
            self.0.occupy(target);
        }
        let mut vacancy = Vacancy::new(key.clone(), Slot::of(&self.0, target));
        vacancy.closing = evicted.and_then(|idle| idle.conn.close());
        Some(Checkout::Vacant(vacancy))
    }
}

/// An idle connection and the target it leads to.
type Evicted<K, C> = (Rc<Target<K, C>>, Idle<K, C>);

impl<K: Key, C: Reusable> Shared<K, C> {
    fn occupy(&self, target: &Target<K, C>) {
        self.open.set(self.open.get() + 1);
        target.open.set(target.open.get() + 1);
    }

    fn vacate(&self, target: &Target<K, C>) {
        self.open.set(self.open.get() - 1);
        target.open.set(target.open.get() - 1);
    }

    /// Whether `target` is below its own limit.
    fn has_room(&self, target: &Target<K, C>) -> bool {
        let limit = self.config.max_connections;
        limit == 0 || target.open.get() < limit
    }

    /// Whether the total limit is reached.
    fn is_full(&self) -> bool {
        let limit = self.config.max_total;
        limit > 0 && self.open.get() >= limit
    }

    /// Whether `from` has to give up a connection it does not use to `to`.
    fn yields(&self, from: &Target<K, C>, to: &Target<K, C>) -> bool {
        let (from, to) = (from.open.get(), to.open.get());
        let share = self.config.max_total / self.targets.borrow().len();
        to < from || from > share
    }

    /// Take an idle connection so that `target` can open one.
    fn evict_for(&self, target: &Rc<Target<K, C>>) -> Option<Evicted<K, C>> {
        let own = target.idle.borrow_mut().pop_front();
        if let Some(own) = own {
            return Some((target.clone(), own));
        }
        let targets = self.targets.borrow();
        let richest = targets
            .values()
            .filter(|t| !t.idle.borrow().is_empty() && self.yields(t, target))
            .max_by_key(|t| t.open.get())?;
        let idle = richest.idle.borrow_mut().pop_front()?;
        Some((richest.clone(), idle))
    }

    /// The target that should get the next free slot of the total: of those
    /// with a waiting request, the one with the fewest connections. Among
    /// equals, the one that has waited longest.
    fn neediest(&self, except: Option<&Rc<Target<K, C>>>) -> Option<Rc<Target<K, C>>> {
        let targets = self.targets.borrow();
        let waiting = targets.values().filter_map(|t| {
            if except.is_some_and(|e| Rc::ptr_eq(e, t)) || !self.has_room(t) {
                return None;
            }
            Some(((t.open.get(), t.longest_waiting()?), t))
        });
        let (_, neediest) = waiting.min_by_key(|(need, _)| *need)?;
        Some(neediest.clone())
    }

    /// Whether another target needs the slot of a connection to `target` that
    /// is about to be returned more than `target` does.
    fn wanted_elsewhere(&self, target: &Rc<Target<K, C>>) -> bool {
        if self.waiting.get() == 0 || !self.is_full() || self.targets.borrow().len() < 2 {
            return false;
        }
        let Some(other) = self.neediest(Some(target)) else {
            return false;
        };
        if target.longest_waiting().is_none() {
            return self.yields(target, &other);
        }
        // Moving a connection costs a new one, so only do it to even out.
        if other.open.get() + 1 < target.open.get() {
            return true;
        }
        if other.open.get() > 0 {
            return false;
        }
        // More targets than connections: take turns.
        let bypassed = self.bypassed.get() + 1;
        self.bypassed.set(bypassed % MAX_BYPASS);
        bypassed == MAX_BYPASS
    }
}

/// Returns a grant that arrives after the waiting request was cancelled.
struct Granted<'a, K: Key, C: Reusable> {
    checkout: Receiver<Checkout<K, C>>,
    waiting: &'a Cell<usize>,
}

impl<K: Key, C: Reusable> Granted<'_, K, C> {
    async fn wait(mut self) -> Option<Checkout<K, C>> {
        (&mut self.checkout).await
    }
}

impl<K: Key, C: Reusable> Drop for Granted<'_, K, C> {
    fn drop(&mut self) {
        if self.checkout.is_pending() {
            // Its entry in the queue does not count from now on.
            self.waiting.set(self.waiting.get() - 1);
        }
        if let Some(Checkout::Reused(lease)) = self.checkout.take() {
            lease.release();
        }
        // An unused vacancy frees its slot by being dropped.
    }
}

impl<K: Key, C: Reusable> Default for Target<K, C> {
    fn default() -> Self {
        Self {
            idle: RefCell::default(),
            open: Cell::new(0),
            waiters: RefCell::default(),
            bypassed: Cell::new(0),
            newest_next: Cell::new(false),
            retired: Cell::new(false),
            replies: Rc::default(),
        }
    }
}

impl<K: Key, C: Reusable> Target<K, C> {
    /// Who to serve when a slot becomes free.
    fn will_serve(&self, next: Next) {
        if next == Next::Newest {
            self.newest_next.set(true);
        }
    }

    fn pop_idle(&self, key: &K) -> Option<Idle<K, C>> {
        let mut idle = self.idle.borrow_mut();
        let at = idle.iter().position(|idle| idle.key == *key)?;
        idle.remove(at)
    }

    /// Arrival of the first request in line that is still interested.
    fn longest_waiting(&self) -> Option<u64> {
        let mut waiters = self.waiters.borrow_mut();
        while waiters.front()?.grant.is_abandoned() {
            waiters.pop_front();
            self.bypassed.set(0);
        }
        Some(waiters.front()?.arrival)
    }

    /// Next request in line that is still interested.
    fn next_waiter(&self) -> Option<Waiter<K, C>> {
        self.longest_waiting()?;
        if self.newest_next.replace(false) {
            let mut waiters = self.waiters.borrow_mut();
            while waiters.back()?.grant.is_abandoned() {
                waiters.pop_back();
            }
            return waiters.pop_back();
        }
        self.bypassed.set(0);
        self.waiters.borrow_mut().pop_front()
    }

    /// The request to serve with a connection for `key`: the first that can
    /// use it, unless the head of the queue has been passed over too often.
    fn next_waiter_for(&self, key: &K) -> Option<Waiter<K, C>> {
        self.longest_waiting()?;
        if self.bypassed.get() < MAX_BYPASS {
            let mut waiters = self.waiters.borrow_mut();
            let matches = |w: &Waiter<K, C>| w.key == *key && !w.grant.is_abandoned();
            if let Some(at @ 1..) = waiters.iter().position(matches) {
                self.bypassed.set(self.bypassed.get() + 1);
                return waiters.remove(at);
            }
        }
        self.next_waiter()
    }
}

impl<K: Key, C: Reusable> Slot<K, C> {
    fn free_after(self, closing: Closing) {
        // Without a runtime, nothing can use a slot any more.
        let _ = Runtime::try_with_current(|runtime| {
            let task = runtime.spawn(async move {
                closing.await;
                drop(self);
            });
            task.detach();
        });
    }

    fn of(pool: &Rc<Shared<K, C>>, target: &Rc<Target<K, C>>) -> Self {
        Self {
            owner: Some(Owner {
                pool: pool.clone(),
                target: target.clone(),
            }),
        }
    }
}

impl<K: Key, C: Reusable> Drop for Slot<K, C> {
    fn drop(&mut self) {
        let Some(Owner { pool, target }) = self.owner.take() else {
            return;
        };
        let was_full = pool.is_full();
        pool.vacate(&target);
        if pool.waiting.get() == 0 {
            target.waiters.borrow_mut().clear(); // all abandoned
            return;
        }
        let next = if was_full {
            pool.neediest(None)
        } else {
            // Others only wait for their own limit.
            Some(target)
        };
        let Some((next, waiter)) = next.and_then(|t| t.next_waiter().map(|w| (t, w))) else {
            return;
        };
        pool.occupy(&next);
        let slot = Slot::of(&pool, &next);
        waiter.grant(&pool, |key| Checkout::Vacant(Vacancy::new(key, slot)));
    }
}

impl<K: Key, C: Reusable> Waiter<K, C> {
    fn grant(self, pool: &Shared<K, C>, checkout: impl FnOnce(K) -> Checkout<K, C>) {
        pool.waiting.set(pool.waiting.get() - 1);
        // Cannot fail: the waiter was checked and nothing ran since. Were it
        // to, dropping the checkout would serve the next one.
        let _ = self.grant.send(checkout(self.key));
    }
}

impl<K: Key, C: Reusable> Checkout<K, C> {
    /// Let the next request in line have it.
    pub(crate) fn pass_on(self) {
        match self {
            Self::Reused(lease) => lease.release(),
            // Frees its slot by being dropped.
            Self::Vacant(vacancy) => drop(vacancy),
        }
    }

    /// Wait until the connection that had the slot before is closed.
    async fn ready(mut self) -> Self {
        if let Self::Vacant(vacancy) = &mut self {
            vacancy.closed().await;
        }
        self
    }
}

impl<K: Key, C: Reusable> Vacancy<K, C> {
    fn new(key: K, slot: Slot<K, C>) -> Self {
        Self {
            parts: Some((key, slot)),
            closing: None,
        }
    }

    /// If this is cancelled, `closing` is still there.
    async fn closed(&mut self) {
        if let Some(closing) = &mut self.closing {
            closing.await;
            self.closing = None;
        }
    }

    /// Put a newly opened connection into the slot.
    pub fn fill(mut self, conn: C) -> Lease<K, C> {
        let (key, slot) = self.parts.take().expect("only taken apart when consumed");
        Lease::new(conn, key, slot)
    }

    /// Give the slot back once `closing` is done. For something other than a
    /// connection of this pool that took its place.
    pub fn free_after(mut self, closing: Option<Closing>) {
        self.closing = closing;
    }
}

impl<K: Key, C: Reusable> Drop for Vacancy<K, C> {
    fn drop(&mut self) {
        if let (Some((_, slot)), Some(closing)) = (self.parts.take(), self.closing.take()) {
            slot.free_after(closing);
        }
    }
}

impl<K: Key, C: Reusable> Lease<K, C> {
    fn new(conn: C, key: K, slot: Slot<K, C>) -> Self {
        Self {
            parts: Some((conn, key, slot)),
        }
    }

    fn take(mut self) -> (C, K, Slot<K, C>) {
        self.parts.take().expect("only taken apart when consumed")
    }

    fn is_reusable(&self) -> bool {
        let parts = self.parts.as_ref();
        parts.is_some_and(|(conn, ..)| conn.is_reusable())
    }

    pub fn conn(&mut self) -> &mut C {
        let parts = self.parts.as_mut();
        &mut parts.expect("only taken apart when consumed").0
    }

    /// The new connection is open, and `attempt` is about to send something on it.
    ///
    /// Fails if it took all of the timeout until now. Then others can have the connection
    /// as it is, if it `may_be_reused`.
    pub fn in_time(self, attempt: &Attempt, may_be_reused: bool) -> Result<Self, ExecutionError> {
        match attempt.wait().may_send(netanvil_clock::now()) {
            Ok(()) => Ok(self),
            Err(e) => {
                if may_be_reused {
                    self.release();
                }
                Err(e)
            }
        }
    }

    /// Return the connection for reuse. Only correct at a message boundary.
    pub fn release(self) {
        let (conn, key, mut slot) = self.take();
        let owner = slot.owner.take().expect("a lease holds its slot");
        let waiter = if owner.pool.wanted_elsewhere(&owner.target) {
            slot.owner = Some(owner);
            drop(Lease::new(conn, key, slot)); // passes the slot on
            return;
        } else if owner.pool.waiting.get() > 0 {
            owner.target.next_waiter_for(&key)
        } else {
            None
        };
        let Some(waiter) = waiter else {
            if owner.target.retired.get() {
                slot.owner = Some(owner);
                drop(Lease::new(conn, key, slot));
                return;
            }
            // The slot stays taken, now by the idle connection.
            owner.target.idle.borrow_mut().push_back(Idle {
                key,
                conn,
                since: netanvil_clock::now(),
            });
            return;
        };
        let pool = owner.pool.clone();
        slot.owner = Some(owner);
        waiter.grant(&pool, |wanted| {
            if wanted == key {
                Checkout::Reused(Lease::new(conn, key, slot))
            } else {
                // The slot is needed for another kind of connection.
                let mut vacancy = Vacancy::new(wanted, slot);
                vacancy.closing = conn.close();
                Checkout::Vacant(vacancy)
            }
        });
    }

    /// Close the connection, but keep the right to have one.
    pub async fn close(self) -> Vacancy<K, C> {
        let (conn, key, slot) = self.take();
        let mut vacancy = Vacancy::new(key, slot);
        vacancy.closing = conn.close();
        vacancy.closed().await;
        vacancy
    }
}

impl<K: Key, C: Reusable> Drop for Lease<K, C> {
    fn drop(&mut self) {
        let Some((conn, _, slot)) = self.parts.take() else {
            return;
        };
        if let Some(closing) = conn.close() {
            slot.free_after(closing);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netanvil_clock::{blocking, sim};
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    #[derive(Default)]
    struct Socket {
        alive: Cell<usize>,
        stale: Cell<bool>,
        /// The kernel needs a moment to close connections.
        slow_close: Cell<bool>,
    }

    struct Conn {
        id: u32,
        shared: Rc<Socket>,
    }

    impl Conn {
        fn new(id: u32, shared: &Rc<Socket>) -> Self {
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

        fn close(self) -> Option<Closing> {
            let slow = self.shared.slow_close.get();
            slow.then(|| -> Closing {
                Box::pin(async move {
                    netanvil_clock::sleep(std::time::Duration::from_millis(20)).await;
                    drop(self);
                })
            })
        }
    }

    /// The first character is the target.
    impl Key for &'static str {
        type Target = char;

        fn target(&self) -> char {
            self.chars().next().unwrap()
        }
    }

    type TestPool = Pool<&'static str, Conn>;

    fn pool(max_connections: usize) -> (TestPool, Rc<Socket>) {
        pool_with_total(max_connections, 0)
    }

    fn pool_with_total(max_connections: usize, max_total: usize) -> (TestPool, Rc<Socket>) {
        let pool = Pool::new(PoolConfig {
            max_connections,
            max_total,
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
            Checkout::Reused(mut l) => panic!("reused connection {}", l.conn().id),
        }
    }

    #[test]
    fn connections_are_reused_only_for_their_key() {
        let (pool, shared) = pool(0);
        open(&pool, "a", Conn::new(1, &shared)).release();
        assert!(matches!(now(&pool, "b"), Checkout::Vacant(_)));
        match now(&pool, "a") {
            Checkout::Reused(mut l) => assert_eq!(l.conn().id, 1),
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

    /// Everything that is there already is looked at before a request times out, but it
    /// must not begin something new then. Nobody would wait for the reply.
    #[compio::test]
    async fn a_request_whose_time_is_over_does_not_take_a_connection() {
        const TIMEOUT: Duration = Duration::from_millis(5);
        let (pool, shared) = pool(1);
        let mut used = open(&pool, "a", Conn::new(1, &shared));
        let now = std::time::Instant::now();
        let context = netanvil_types::RequestContext {
            request_id: 1,
            intended_time: now,
            sent_time: now,
            actual_time: now,
            dispatch_time: now,
            core_id: 0,
            is_sampled: false,
            session_id: None,
        };
        let attempt = Attempt::start();
        let is_sent = Cell::new(false);
        let mut request = pin!(attempt.run(&context, TIMEOUT, async {
            let _checkout = pool.acquire_for(&"a", &attempt).await?;
            is_sent.set(true);
            std::future::pending().await
        }));
        assert!(futures::poll!(request.as_mut()).is_pending());
        std::thread::sleep(2 * TIMEOUT);
        used.conn().id = 7;
        used.release();
        let result = request.await;
        assert!(!is_sent.get());
        let error = result.error.unwrap().to_string();
        assert!(error.contains("pool exhausted"), "{error}");
        assert!(result.timing.connection_wait >= TIMEOUT);
        // The next one can use it.
        assert!(matches!(self::now(&pool, "a"), Checkout::Reused(_)));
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
        let _sim = sim::Sim::start();
        let shared = Rc::default();
        let pool = Pool::new(PoolConfig {
            max_connections: 0,
            max_total: 0,
            idle_timeout: Some(Duration::ZERO),
        });
        open(&pool, "a", Conn::new(1, &shared)).release();
        blocking::sleep(Duration::from_millis(1));
        assert!(matches!(now(&pool, "a"), Checkout::Vacant(_)));
    }

    #[test]
    fn recently_used_connections_survive_the_idle_timeout() {
        let shared = Rc::default();
        let pool = Pool::new(PoolConfig {
            max_connections: 0,
            max_total: 0,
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
    fn targets_do_not_compete_for_their_own_limits() {
        let (pool, shared) = pool(1);
        let _busy = open(&pool, "a", Conn::new(1, &shared));
        let mut waiting = pin!(pool.acquire(&"a"));
        assert!(poll(waiting.as_mut()).is_pending());

        // Neither blocked by the other target, nor taken away from it.
        for _ in 0..3 {
            match now(&pool, "b") {
                Checkout::Vacant(v) => v.fill(Conn::new(2, &shared)).release(),
                Checkout::Reused(l) => l.release(),
            }
            assert!(poll(waiting.as_mut()).is_pending());
        }
        assert_eq!((pool.open(), pool.idle()), (2, 1));
    }

    /// Otherwise, there are more connections than allowed when many requests
    /// time out together.
    #[test]
    fn an_evicted_connection_is_closed_before_its_slot_is_used() {
        sim::run(async {
            for (max_connections, max_total) in [(1, 0), (0, 1)] {
                let (pool, shared) = pool_with_total(max_connections, max_total);
                shared.slow_close.set(true);
                open(&pool, "a", Conn::new(1, &shared)).release();
                let Checkout::Vacant(vacancy) = pool.acquire(&"a2").await else {
                    panic!("reused for another key");
                };
                assert_eq!((shared.alive.get(), pool.open()), (0, 1));

                // Also if the request does not live to see it.
                vacancy.fill(Conn::new(2, &shared)).release();
                assert!(poll(pin!(pool.acquire(&"a3"))).is_pending());
                assert_eq!((shared.alive.get(), pool.open()), (1, 1));
                let _next = pool.acquire(&"a3").await;
                assert_eq!((shared.alive.get(), pool.open()), (0, 1));
            }
        });
    }

    /// The same if the connection was in use, and a request waits that needs
    /// another kind.
    #[test]
    fn a_connection_of_another_kind_is_closed_before_its_slot_is_used() {
        sim::run(async {
            let (pool, shared) = pool(1);
            shared.slow_close.set(true);
            let lease = open(&pool, "a", Conn::new(1, &shared));
            let mut other = pin!(pool.acquire(&"a2"));
            assert!(poll(other.as_mut()).is_pending());
            lease.release();
            assert!(poll(other.as_mut()).is_pending());
            assert_eq!((shared.alive.get(), pool.open()), (1, 1));
            assert!(matches!(other.await, Checkout::Vacant(_)));
            assert_eq!(shared.alive.get(), 0);
        });
    }

    #[test]
    fn slot_is_free_once_the_connection_is_really_closed() {
        sim::run(async {
            let (pool, shared) = pool(1);
            shared.slow_close.set(true);
            drop(open(&pool, "a", Conn::new(1, &shared)));
            assert_eq!((pool.open(), shared.alive.get()), (1, 1));
            let vacancy = pool.acquire(&"a").await;
            assert!(matches!(vacancy, Checkout::Vacant(_)));
            assert_eq!((pool.open(), shared.alive.get()), (1, 0));
            drop(vacancy);

            // The same for a stale connection that is replaced.
            open(&pool, "a", Conn::new(2, &shared)).release();
            shared.stale.set(true);
            let vacancy = pool.acquire(&"a").await;
            assert!(matches!(vacancy, Checkout::Vacant(_)));
            assert_eq!((pool.open(), shared.alive.get()), (1, 0));
            drop(vacancy);

            // And if it was handed to a waiting request, but closed by the server
            // before that ran.
            shared.stale.set(false);
            let lease = open(&pool, "a", Conn::new(3, &shared));
            let mut waiting = pin!(pool.acquire(&"a"));
            assert!(poll(waiting.as_mut()).is_pending());
            lease.release();
            shared.stale.set(true);
            assert!(matches!(waiting.await, Checkout::Vacant(_)));
            assert_eq!(shared.alive.get(), 0);
        });
    }

    /// Nobody waits for a slot any more, and the next in line is still served.
    #[test]
    fn cancelled_waiter_is_not_counted() {
        let (pool, shared) = pool(1);
        let lease = open(&pool, "a", Conn::new(1, &shared));
        let mut first = Box::pin(pool.acquire(&"a"));
        let mut second = Box::pin(pool.acquire(&"a"));
        assert!(poll(first.as_mut()).is_pending());
        assert!(poll(second.as_mut()).is_pending());
        assert_eq!(pool.waiting(), 2);
        drop(first);
        assert_eq!(pool.waiting(), 1);
        lease.release();
        assert!(poll(second.as_mut()).is_ready());
        assert_eq!(pool.waiting(), 0);
    }

    /// More connections to each target only help if there can be more of them at all.
    #[test]
    fn it_is_known_which_limit_lets_requests_wait() {
        for (max_connections, max_total) in [(1, 9), (9, 1), (1, 1)] {
            let (pool, shared) = pool_with_total(max_connections, max_total);
            let lease = open(&pool, "a", Conn::new(1, &shared));
            let of = |waiting, at_file_limit| ConnectionUse {
                open: 1,
                waiting,
                at_file_limit,
                has_streams: false,
            };
            assert_eq!(pool.connection_use(), of(0, false));
            let mut waiting = Box::pin(pool.acquire(&"a"));
            assert!(poll(waiting.as_mut()).is_pending());
            assert_eq!(pool.connection_use(), of(1, max_total == 1));
            drop((waiting, lease));
        }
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
            let Poll::Ready(Checkout::Reused(mut next)) = poll(waiting.remove(0).as_mut()) else {
                panic!("first waiter did not get the connection");
            };
            assert_eq!(next.conn().id, 1);
            assert!(waiting.iter_mut().all(|w| poll(w.as_mut()).is_pending()));
            lease = next;
        }
    }

    #[test]
    fn the_newest_request_can_be_served_next() {
        let (pool, shared) = pool(1);
        let lease = open(&pool, "a", Conn::new(1, &shared));
        let mut waiting: Vec<_> = (0..4).map(|_| Box::pin(pool.acquire(&"a"))).collect();
        assert!(waiting.iter_mut().all(|w| poll(w.as_mut()).is_pending()));
        drop(waiting.pop());
        pool.serve_newest_next(&"a");
        lease.release();
        // Only once, then it is the turn of the others.
        for i in [2, 0, 0] {
            let mut served = waiting.remove(i);
            let Poll::Ready(Checkout::Reused(lease)) = poll(served.as_mut()) else {
                panic!("not served");
            };
            assert!(waiting.iter_mut().all(|w| poll(w.as_mut()).is_pending()));
            lease.release();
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
    fn total_limit_holds_across_targets_and_evicts_idle_connections_first() {
        let (pool, shared) = pool_with_total(2, 3);
        let _a1 = open(&pool, "a", Conn::new(1, &shared));
        let a2 = open(&pool, "a", Conn::new(2, &shared));
        let _b = open(&pool, "b", Conn::new(3, &shared));
        assert!(pool.take_or_open(&pool.target(&"c"), &"c").is_none());
        assert_eq!(pool.exhausted_limit(&"c"), 3);
        assert_eq!(pool.exhausted_limit(&"a"), 2);
        a2.release();
        let _c = open(&pool, "c", Conn::new(4, &shared));
        assert_eq!((pool.open(), pool.idle(), shared.alive.get()), (3, 0, 3));
    }

    #[test]
    fn free_slots_go_to_the_target_with_the_fewest_connections() {
        let (pool, shared) = pool_with_total(0, 4);
        let mut stalled: Vec<_> = (0..4)
            .map(|i| open(&pool, "s", Conn::new(i, &shared)))
            .collect();
        let mut more_stalled = pin!(pool.acquire(&"s"));
        assert!(poll(more_stalled.as_mut()).is_pending());
        let mut healthy = pin!(pool.acquire(&"h"));
        assert!(poll(healthy.as_mut()).is_pending());
        assert_eq!(pool.waiting(), 2);

        // Closed, as after a timeout. The later request is served first.
        drop(stalled.pop());
        let Poll::Ready(Checkout::Vacant(vacancy)) = poll(healthy.as_mut()) else {
            panic!("the target without a connection was not served");
        };
        assert!(poll(more_stalled.as_mut()).is_pending());
        assert_eq!(pool.waiting(), 1);

        // And it keeps the connection between requests, being below its share.
        vacancy.fill(Conn::new(9, &shared)).release();
        assert!(poll(more_stalled.as_mut()).is_pending());
        assert!(pool.take_or_open(&pool.target(&"s"), &"s").is_none());
        assert!(matches!(now(&pool, "h"), Checkout::Reused(_)));
    }

    #[test]
    fn busy_target_shares_reusable_connections_with_a_waiting_one() {
        let (pool, shared) = pool_with_total(0, 2);
        let first = open(&pool, "a", Conn::new(1, &shared));
        let _second = open(&pool, "a", Conn::new(2, &shared));
        let mut own = pin!(pool.acquire(&"a"));
        assert!(poll(own.as_mut()).is_pending());
        let mut other = pin!(pool.acquire(&"b"));
        assert!(poll(other.as_mut()).is_pending());
        first.release();
        assert!(matches!(
            poll(other.as_mut()),
            Poll::Ready(Checkout::Vacant(_))
        ));
        assert!(poll(own.as_mut()).is_ready());
    }

    #[test]
    fn more_targets_than_connections_take_turns() {
        let (pool, shared) = pool_with_total(0, 1);
        let mut lease = open(&pool, "a", Conn::new(1, &shared));
        let mut other = pin!(pool.acquire(&"b"));
        assert!(poll(other.as_mut()).is_pending());
        for _ in 1..MAX_BYPASS {
            let mut same = pin!(pool.acquire(&"a"));
            assert!(poll(same.as_mut()).is_pending());
            lease.release();
            let Poll::Ready(Checkout::Reused(next)) = poll(same.as_mut()) else {
                panic!("connection was not kept");
            };
            lease = next;
        }
        let mut same = pin!(pool.acquire(&"a"));
        assert!(poll(same.as_mut()).is_pending());
        lease.release();
        assert!(poll(other.as_mut()).is_ready());
        assert_eq!(shared.alive.get(), 0);
    }

    #[test]
    fn retired_targets_lose_their_connections() {
        let (pool, shared) = pool_with_total(0, 3);
        open(&pool, "gone", Conn::new(1, &shared)).release();
        let busy = open(&pool, "going", Conn::new(2, &shared));
        // Both start with "g", so this is a third connection to that target.
        let used = open(&pool, "going", Conn::new(3, &shared));
        used.release();
        let mut other = pin!(pool.acquire(&"kept"));
        assert!(poll(other.as_mut()).is_ready());
        pool.retire(|target| *target == 'k');
        assert_eq!((pool.idle(), shared.alive.get()), (0, 1));

        // In use at the time: closed instead of being kept.
        busy.release();
        assert_eq!((pool.open(), pool.idle(), shared.alive.get()), (0, 0, 0));

        // Chosen again, e.g. by another update.
        open(&pool, "going", Conn::new(4, &shared)).release();
        assert_eq!(pool.idle(), 1);
    }

    #[test]
    fn retiring_a_target_serves_requests_that_wait_for_the_total() {
        let (pool, shared) = pool_with_total(0, 1);
        open(&pool, "a", Conn::new(1, &shared)).release();
        // "b" takes the idle connection over, then waits with it in use.
        let lease = open(&pool, "b", Conn::new(2, &shared));
        let mut waiting = pin!(pool.acquire(&"c"));
        assert!(poll(waiting.as_mut()).is_pending());
        pool.retire(|target| *target != 'b');
        lease.release();
        assert!(poll(waiting.as_mut()).is_ready());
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
