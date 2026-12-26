//! Connections to one target, kept and shared between requests.
//!
//! The pool decides which connection a request uses. HTTP/1 connections carry
//! one request at a time and go back to the pool afterwards. An HTTP/2
//! connection is shared, and requests that arrive while it is being opened
//! wait for it.
//!
//! The connection policy limits how many requests a connection carries. They
//! are counted when they get the connection, because the last one has to tell
//! an HTTP/1 server that nothing follows it.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::client::conn::{http1, http2, TrySendError};
use hyper::rt::Executor;
use hyper::{Request, Response};
use netanvil_net::{Next, ReplyTimes, ReusePolicy, Uses};
use netanvil_types::{ExecutionError, FastOpen};

use crate::connect::Endpoint;
use crate::error::{self, Declined};
use crate::lifetime::{Lifetime, CLOSE_TIMEOUT};
use crate::progress::Progress;
use crate::stream::{CurrentBody, FastOpening, HttpStream, Peer, Traffic};
use crate::tasks::Tasks;

pub(crate) type HttpRequest = Request<Full<Bytes>>;

/// Do not trust a connection that was idle for longer. Middleboxes forget
/// about them without telling either side.
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// Requests on an HTTP/2 connection that may be given up in a row, without a
/// response to any request in between, before new ones get another connection.
const MAX_UNANSWERED: u32 = 3;

enum Sender {
    H1(http1::SendRequest<Full<Bytes>>),
    H2(http2::SendRequest<Full<Bytes>>),
}

impl Sender {
    fn is_closed(&self) -> bool {
        match self {
            Self::H1(sender) => sender.is_closed(),
            Self::H2(sender) => sender.is_closed(),
        }
    }
}

/// The requests that one connection may carry.
struct Allowance {
    uses: Cell<Uses>,
    is_used_up: Cell<bool>,
}

impl Allowance {
    fn new(policy: &ReusePolicy) -> Rc<Self> {
        Rc::new(Self {
            uses: Cell::new(policy.start()),
            is_used_up: Cell::default(),
        })
    }

    /// Count a request. Returns whether it is the last.
    fn claim(&self, policy: &ReusePolicy, asks_to_close: bool) -> bool {
        let mut uses = self.uses.get();
        let is_last = !policy.completed(&mut uses) || asks_to_close;
        self.uses.set(uses);
        self.is_used_up.set(is_last);
        is_last
    }
}

/// What the users of a connection and its tasks know about it.
struct Shared {
    allowance: Rc<Allowance>,
    traffic: Rc<Traffic>,
    /// Told about the body of each HTTP/1 request.
    body: Option<CurrentBody>,
    peer: Peer,
    fast_opening: Option<Rc<FastOpening>>,
    /// Why the connection ended, if no request was told.
    failure: RefCell<Option<ExecutionError>>,
    lifetime: Rc<Lifetime>,
    /// The server announced that it takes no more requests.
    is_leaving: Cell<bool>,
    /// Requests given up since the last response.
    unanswered: Cell<u32>,
}

/// Dropped by the last user of a connection.
struct Users(Rc<Shared>);

impl Drop for Users {
    fn drop(&mut self) {
        self.0.lifetime.close();
    }
}

/// The right to send requests on an open connection. The connection closes
/// when the last one is gone.
pub(crate) struct Conn {
    sender: Sender,
    users: Rc<Users>,
    /// The connection is not used again after this request.
    is_last: bool,
    /// A request was sent and its response has not arrived completely.
    is_busy: Cell<bool>,
    /// When it was opened or its last response had arrived. Only kept up to date
    /// for HTTP/1.
    idle_since: Cell<Instant>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        if !self.is_busy.get() {
            return;
        }
        // The request was given up.
        let shared = &self.users.0;
        match &self.sender {
            // Nothing else can happen on this connection.
            Sender::H1(_) => shared.lifetime.abort(),
            Sender::H2(_) => shared.unanswered.set(shared.unanswered.get() + 1),
        }
    }
}

/// A request without a response.
pub(crate) struct SendFailure {
    pub(crate) error: ExecutionError,
    pub(crate) retry: Retry,
}

/// Whether a failed request can be sent again without any risk that the server
/// acts on it twice.
pub(crate) enum Retry {
    No,
    /// It never left.
    Unsent,
    /// The connection ended, and the server said that it did not process it.
    Declined,
    /// The server refused this request, but not the connection.
    Refused,
}

impl Conn {
    /// Start HTTP on `stream`. The connection gives up `slot` once its socket
    /// is closed.
    async fn start(
        stream: HttpStream,
        is_h2: bool,
        slot: Slot,
        allowance: Rc<Allowance>,
    ) -> Result<Self, ExecutionError> {
        let shared = Rc::new(Shared {
            allowance,
            traffic: stream.traffic(),
            body: stream.body(),
            peer: stream.peer(),
            fast_opening: stream.fast_opening(),
            failure: RefCell::default(),
            lifetime: Rc::default(),
            is_leaving: Cell::default(),
            unanswered: Cell::default(),
        });
        let tasks = slot.0.tasks.clone();
        let executor = LocalExecutor {
            tasks: tasks.clone(),
            lifetime: shared.lifetime.clone(),
            slot: Rc::new(slot),
        };
        let state = shared.clone();
        let ended = move |result: hyper::Result<()>| {
            if let Err(e) = result {
                tracing::debug!("connection ended: {e:?}");
                state.failure.replace(Some(error::exchange(&e)));
            }
        };
        let sender = if is_h2 {
            let (sender, connection) = http2::Builder::new(executor.clone())
                // Until the server says how many it takes, which it does first
                // of all. More would be refused if it takes fewer.
                .initial_max_send_streams(1)
                .handshake(stream)
                .await
                .map_err(|e| error::exchange(&e))?;
            executor.execute(async move { ended(connection.await) });
            Sender::H2(sender)
        } else {
            let (sender, connection) = http1::handshake(stream)
                .await
                .map_err(|e| error::exchange(&e))?;
            executor.execute(async move { ended(connection.await) });
            Sender::H1(sender)
        };
        Ok(Self {
            sender,
            users: Rc::new(Users(shared)),
            is_last: false,
            is_busy: Cell::new(false),
            idle_since: Cell::new(netanvil_clock::now()),
        })
    }

    pub(crate) fn is_h2(&self) -> bool {
        matches!(self.sender, Sender::H2(_))
    }

    /// Whether the connection is not used again after this request.
    pub(crate) fn is_last(&self) -> bool {
        self.is_last
    }

    fn allowance(&self) -> &Rc<Allowance> {
        &self.users.0.allowance
    }

    /// Whether a request can be sent right now.
    fn is_ready(&self) -> bool {
        match &self.sender {
            Sender::H1(sender) => sender.is_ready(),
            Sender::H2(sender) => {
                let shared = &self.users.0;
                sender.is_ready()
                    && !shared.is_leaving.get()
                    && shared.unanswered.get() < MAX_UNANSWERED
            }
        }
    }

    /// Whether a connection that was not in use can take a request.
    ///
    /// The kernel is asked whether the server has closed it, however short a
    /// time ago the last response was processed: the connection task knows only
    /// what the runtime has collected, and a busy worker processes a response
    /// long after it arrived.
    fn is_reusable(&self) -> bool {
        if !self.is_ready() {
            return false;
        }
        match &self.sender {
            Sender::H1(_) if netanvil_clock::since(self.idle_since.get()) >= IDLE_TIMEOUT => {
                return false
            }
            // Others use it, so its end is about to be noticed anyway.
            Sender::H2(_) if Rc::strong_count(&self.users) > 1 => return true,
            _ => {}
        }
        !self.users.0.peer.has_closed()
    }

    /// Another handle to the same connection, which only HTTP/2 allows.
    fn share(&self) -> Option<Self> {
        match &self.sender {
            Sender::H1(_) => None,
            Sender::H2(sender) => Some(Self {
                sender: Sender::H2(sender.clone()),
                users: self.users.clone(),
                is_last: false,
                is_busy: Cell::new(false),
                idle_since: self.idle_since.clone(),
            }),
        }
    }

    /// Send a request, whose body is `body`, and wait for the head of the
    /// response.
    pub(crate) async fn send(
        &mut self,
        request: HttpRequest,
        body: Option<&Bytes>,
    ) -> Result<Response<Incoming>, SendFailure> {
        let shared = &self.users.0;
        self.is_busy.set(true);
        let result = match &mut self.sender {
            Sender::H1(sender) => {
                if let (Some(current), Some(body)) = (&shared.body, body) {
                    current.set(body);
                }
                sender.try_send_request(request).await
            }
            Sender::H2(sender) => sender.try_send_request(request).await,
        };
        let mut e: TrySendError<_> = match result {
            Ok(response) => {
                shared.unanswered.set(0);
                return Ok(response);
            }
            Err(e) => e,
        };
        if self.is_h2() {
            // The server answered, only not with a response.
            self.is_busy.set(false);
        }
        let request = e.take_message();
        let is_h2 = self.is_h2();
        let e = e.into_error();
        let declined = error::declined(&e);
        if declined == Some(Declined::Connection) {
            shared.is_leaving.set(true);
        }
        let retry = match request {
            Some(_) => Retry::Unsent,
            // hyper cancels requests whose stream was never opened.
            None if declined == Some(Declined::Stream) => Retry::Refused,
            None if declined.is_some() || (is_h2 && e.is_canceled()) => Retry::Declined,
            None => Retry::No,
        };
        // A connection that ended before it saw the request knows better why
        // than the request does.
        let failure = shared.failure.take();
        // With Fast Open, it can turn out this late that the server is not there.
        // Another connection would not get further.
        let never_open = shared.fast_opening.as_ref().and_then(|o| o.failure());
        Err(match never_open {
            Some(error) => SendFailure {
                error,
                retry: Retry::No,
            },
            None => SendFailure {
                error: failure.unwrap_or_else(|| error::exchange(&e)),
                retry,
            },
        })
    }

    /// What came of opening this connection with Fast Open. Told to one request
    /// that got a response.
    pub(crate) fn take_fast_open(&self) -> Option<FastOpen> {
        self.users.0.fast_opening.as_ref()?.take_outcome()
    }

    /// The response has arrived completely.
    fn complete(&self) {
        self.is_busy.set(false);
        self.idle_since.set(netanvil_clock::now());
    }

    /// Counts the bytes of HTTP on this connection.
    pub(crate) fn traffic(&self) -> Rc<Traffic> {
        self.users.0.traffic.clone()
    }
}

/// Runs the tasks of one connection on this core. The last of them to end
/// gives up its slot.
#[derive(Clone)]
struct LocalExecutor {
    tasks: Rc<Tasks>,
    lifetime: Rc<Lifetime>,
    slot: Rc<Slot>,
}

impl<F: Future<Output = ()> + 'static> hyper::rt::Executor<F> for LocalExecutor {
    fn execute(&self, future: F) {
        let slot = self.slot.clone();
        let limited = self.lifetime.clone().limit(future);
        self.tasks.spawn(async move {
            // Dropped after the future, which owns the socket.
            let _slot = slot;
            limited.await;
        });
    }
}

/// What a request gets to work with.
pub(crate) enum Checkout {
    /// A connection that was already there.
    Reused(Conn),
    /// Permission to open one.
    Open(Permit),
}

/// Permission to open one connection.
pub(crate) struct Permit {
    slot: Slot,
    lead: Option<Lead>,
    allowance: Rc<Allowance>,
    is_last: bool,
}

/// The connections to one target.
pub(crate) struct Origin {
    pub(crate) endpoint: Endpoint,
    /// Where connections run.
    tasks: Rc<Tasks>,
    /// 0 = unlimited.
    limit: usize,
    policy: Rc<ReusePolicy>,
    in_all: Rc<InAll>,
    /// Connections that exist or are being opened.
    open: Cell<usize>,
    /// Most recently used last.
    idle: RefCell<Vec<Conn>>,
    /// Requests waiting because of the limit.
    queue: Waiters,
    /// Serve the newest of them next, once.
    newest_next: Cell<bool>,
    /// How long replies take on connections that are not shared.
    replies: Rc<ReplyTimes>,
    /// The target is known to speak HTTP/2.
    is_h2: Cell<bool>,
    /// The HTTP/2 connection for all requests, until it is used up.
    h2: RefCell<Option<Conn>>,
    /// The one that a request is opening. More requests may join it.
    h2_opening: RefCell<Option<Rc<Opening>>>,
    /// Connections that stay open but are not used again.
    abandoned: RefCell<Vec<Conn>>,
    /// The executor is gone, so connections must not be kept.
    closed: Cell<bool>,
}

/// The same counters for the connections to all targets of an executor, also to
/// those that it has given up.
#[derive(Default)]
pub(crate) struct InAll {
    pub(crate) open: Cell<usize>,
    /// Requests waiting because of the limit.
    pub(crate) waiting: Cell<usize>,
}

/// A request that waits because of the limit, but not in the queue.
struct Counted<'a>(&'a InAll);

impl<'a> Counted<'a> {
    fn new(in_all: &'a InAll) -> Self {
        add(&in_all.waiting, 1);
        Self(in_all)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        add(&self.0.waiting, -1);
    }
}

fn add(count: &Cell<usize>, more: isize) {
    count.set(count.get().saturating_add_signed(more));
}

/// An HTTP/2 connection to come.
struct Opening {
    allowance: Rc<Allowance>,
    /// Requests that have a place on it.
    waiters: Waiters,
    /// Whether it may be opened. Before that, all of them wait because of the limit.
    has_slot: Cell<bool>,
}

impl Origin {
    pub(crate) fn new(
        endpoint: Endpoint,
        limit: usize,
        policy: Rc<ReusePolicy>,
        is_h2: bool,
        tasks: Rc<Tasks>,
        in_all: Rc<InAll>,
    ) -> Rc<Self> {
        Rc::new(Self {
            endpoint,
            tasks,
            limit,
            policy,
            in_all,
            open: Cell::default(),
            idle: RefCell::default(),
            queue: Waiters::default(),
            newest_next: Cell::default(),
            replies: Rc::default(),
            is_h2: Cell::new(is_h2),
            h2: RefCell::default(),
            h2_opening: RefCell::default(),
            abandoned: RefCell::default(),
            closed: Cell::default(),
        })
    }

    /// Whether the target is known to speak HTTP/2.
    pub(crate) fn is_h2(&self) -> bool {
        self.is_h2.get()
    }

    /// Close idle connections, now and in the future.
    pub(crate) fn close(&self) {
        self.closed.set(true);
        self.idle.take();
        self.h2.take();
        self.abandoned.take();
    }

    /// Count a request on a connection. Returns whether it is the last. If so,
    /// no other request finds the connection from now on.
    fn claim(&self, allowance: &Rc<Allowance>, asks_to_close: bool) -> bool {
        let is_last = allowance.claim(&self.policy, asks_to_close);
        if is_last {
            let is_this = |other: &Rc<Allowance>| Rc::ptr_eq(allowance, other);
            let mut h2 = self.h2.borrow_mut();
            if h2.as_ref().is_some_and(|conn| is_this(conn.allowance())) {
                *h2 = None;
            }
            let mut opening = self.h2_opening.borrow_mut();
            if opening.as_ref().is_some_and(|o| is_this(&o.allowance)) {
                *opening = None;
            }
        }
        is_last
    }

    fn reuse(&self, mut conn: Conn, asks_to_close: bool) -> Checkout {
        conn.is_last = self.claim(conn.allowance(), asks_to_close);
        Checkout::Reused(conn)
    }

    fn permit(&self, slot: Slot, asks_to_close: bool) -> Checkout {
        let allowance = Allowance::new(&self.policy);
        let is_last = self.claim(&allowance, asks_to_close);
        Checkout::Open(Permit {
            slot,
            lead: None,
            allowance,
            is_last,
        })
    }

    /// Get a connection for one request, waiting for it if necessary. If the
    /// request `asks_to_close` the connection, no other will use it afterwards.
    pub(crate) async fn acquire(
        self: &Rc<Self>,
        progress: &Progress,
        asks_to_close: bool,
    ) -> Result<Checkout, ExecutionError> {
        loop {
            if self.is_h2.get() {
                if let Some(conn) = self.shared_h2() {
                    self.has_connection(progress);
                    return Ok(self.reuse(conn, asks_to_close));
                }
                let opening = self.h2_opening.borrow().clone();
                let Some(opening) = opening else {
                    let allowance = Allowance::new(&self.policy);
                    let is_last = self.claim(&allowance, asks_to_close);
                    // Nobody has to wait for a connection that is not shared.
                    let lead = (!is_last).then(|| Lead::new(self, allowance.clone()));
                    let slot = self.slot(progress).await?;
                    if let Some(lead) = &lead {
                        lead.got_slot();
                    }
                    self.has_connection(progress);
                    return Ok(Checkout::Open(Permit {
                        slot,
                        lead,
                        allowance,
                        is_last,
                    }));
                };
                let is_last = self.claim(&opening.allowance, asks_to_close);
                match self.wait_for_opening(&opening, progress).await? {
                    Grant::Conn(mut conn) => {
                        conn.is_last = is_last;
                        return Ok(Checkout::Reused(conn));
                    }
                    Grant::Failed(e) => return Err(e),
                    Grant::Slot(_) | Grant::Retry => continue,
                }
            }
            let checkout = if let Some(conn) = self.take_idle() {
                self.reuse(conn, asks_to_close)
            } else if let Some(slot) = Slot::try_new(self) {
                self.permit(slot, asks_to_close)
            } else {
                match self.wait_for_room(progress).await? {
                    // It may have closed before this request got to run.
                    Grant::Conn(conn) if conn.is_reusable() => self.reuse(conn, asks_to_close),
                    Grant::Slot(slot) => self.permit(slot, asks_to_close),
                    Grant::Conn(_) | Grant::Failed(_) | Grant::Retry => continue,
                }
            };
            self.has_connection(progress);
            return Ok(checkout);
        }
    }

    /// The request uses a connection from now on, or waits until it is open. How that ends
    /// says something about the target.
    fn has_connection(&self, progress: &Progress) {
        // Without a limit, nobody will ever have to wait.
        if self.limit > 0 {
            progress.wait.has_connection(&self.replies);
        }
    }

    /// Wait for a connection, or permission to open one.
    ///
    /// Fails if the request got it too late for a reply. Sent all the same, it
    /// would time out and cost the connection, and with more requests than the
    /// connections can carry, hardly any would be answered.
    async fn wait_for_room(&self, progress: &Progress) -> Result<Grant, ExecutionError> {
        self.will_serve(progress.wait.begins(self.limit, &self.replies));
        let grant = self.wait(&self.queue).await;
        match progress.wait.ends(&self.replies) {
            Ok(next) => {
                self.will_serve(next);
                Ok(grant)
            }
            Err(e) => {
                // A slot goes to the next in line by being dropped.
                if let Grant::Conn(conn) = grant {
                    self.release(conn);
                }
                Err(e)
            }
        }
    }

    /// Wait for a connection that another request opens. As long as that one has to wait for
    /// a slot, so does this one, and the target has no part in it.
    async fn wait_for_opening(
        &self,
        opening: &Opening,
        progress: &Progress,
    ) -> Result<Grant, ExecutionError> {
        let mut wait = self.wait(&opening.waiters);
        if opening.has_slot.get() {
            self.has_connection(progress);
            return Ok(wait.await);
        }
        self.will_serve(progress.wait.begins(self.limit, &self.replies));
        let counted = Counted::new(&self.in_all);
        let grant = poll_fn(|cx| match Pin::new(&mut wait).poll(cx) {
            Poll::Ready(grant) => Poll::Ready(Some(grant)),
            Poll::Pending if opening.has_slot.get() => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        });
        let grant = grant.await;
        drop(counted);
        self.will_serve(progress.wait.ends(&self.replies)?);
        if !matches!(grant, Some(Grant::Failed(_) | Grant::Retry)) {
            self.has_connection(progress);
        }
        match grant {
            Some(grant) => Ok(grant),
            None => Ok(wait.await),
        }
    }

    /// Who gets the next free connection.
    fn will_serve(&self, next: Next) {
        if next == Next::Newest {
            self.newest_next.set(true);
        }
    }

    /// There is a connection for everybody.
    fn wake_queue(&self) {
        let count = self.queue.0.borrow().len();
        add(&self.in_all.waiting, -(count as isize));
        self.queue.wake_all(|| Grant::Retry);
    }

    /// The request to serve now.
    fn next_waiter(&self) -> Option<Rc<Waiter>> {
        let mut queue = self.queue.0.borrow_mut();
        let next = match !queue.is_empty() && self.newest_next.replace(false) {
            true => queue.pop_back(),
            false => queue.pop_front(),
        };
        if next.is_some() {
            add(&self.in_all.waiting, -1);
        }
        next
    }

    /// Get permission to open a connection, whatever is in the pool.
    async fn slot(self: &Rc<Self>, progress: &Progress) -> Result<Slot, ExecutionError> {
        loop {
            if let Some(slot) = Slot::try_new(self) {
                return Ok(slot);
            }
            // An idle connection could keep its slot forever. Close it.
            drop(self.idle.borrow_mut().pop());
            match self.wait_for_room(progress).await? {
                Grant::Slot(slot) => return Ok(slot),
                // Not wanted here; dropping it makes room.
                Grant::Conn(_) | Grant::Failed(_) | Grant::Retry => {}
            }
        }
    }

    /// Whether these wait because of the limit, and not for a connection that is
    /// being opened.
    fn is_queue(&self, line: &Waiters) -> bool {
        std::ptr::eq(line, &self.queue)
    }

    /// Wait in line until given something.
    fn wait<'a>(&'a self, line: &'a Waiters) -> Wait<'a> {
        let waiter = Rc::<Waiter>::default();
        line.0.borrow_mut().push_back(waiter.clone());
        if self.is_queue(line) {
            add(&self.in_all.waiting, 1);
        }
        Wait {
            origin: self,
            line,
            waiter,
            is_served: false,
        }
    }

    fn take_idle(&self) -> Option<Conn> {
        let mut idle = self.idle.borrow_mut();
        while let Some(conn) = idle.pop() {
            if conn.is_reusable() {
                return Some(conn);
            }
        }
        None
    }

    fn shared_h2(&self) -> Option<Conn> {
        let mut h2 = self.h2.borrow_mut();
        if !h2.as_ref()?.is_reusable() {
            *h2 = None;
        }
        h2.as_ref()?.share()
    }

    /// Make a new connection available to others as far as its protocol allows
    /// and return the handle to use.
    pub(crate) fn opened(self: &Rc<Self>, conn: Conn, lead: Option<Lead>) -> Conn {
        self.is_h2.set(conn.is_h2());
        let Some(ours) = conn.share() else {
            // HTTP/1 after all. Dropping the lead sends everyone back to look
            // for a connection of their own, so they do not count here.
            if let Some(lead) = lead {
                conn.allowance().uses.set(lead.uses);
            }
            return conn;
        };
        if self.closed.get() {
            return ours;
        }
        // Several connections may have been opened before the protocol was
        // known. One is enough.
        if let Some(mut existing) = self.shared_h2() {
            existing.is_last = self.claim(existing.allowance(), false);
            return existing;
        }
        if !conn.allowance().is_used_up.get() {
            self.h2.replace(Some(conn));
        }
        if let Some(lead) = lead {
            lead.finish(|| Grant::Conn(ours.share().expect("HTTP/2")));
        }
        self.wake_queue();
        ours
    }

    /// Take back a connection whose response was read completely. HTTP/2
    /// connections are shared, so there is nothing more to do.
    pub(crate) fn finished(self: &Rc<Self>, conn: Conn) {
        conn.complete();
        if conn.is_h2() || conn.is_last || conn.sender.is_closed() {
            return;
        }
        if conn.is_ready() {
            self.release(conn);
            return;
        }
        // The connection task has yet to notice that it is done or that the
        // server wants to close. Or the server answered early, and the rest of
        // the request is still being sent. It may never read that.
        let origin = self.clone();
        self.tasks.spawn(async move {
            let mut conn = conn;
            let Sender::H1(sender) = &mut conn.sender else {
                return;
            };
            match netanvil_clock::timeout(CLOSE_TIMEOUT, sender.ready()).await {
                Ok(Ok(())) => origin.release(conn),
                Ok(Err(_closed)) => {}
                Err(_elapsed) => conn.users.0.lifetime.abort(),
            }
        });
    }

    /// Hand an unused HTTP/1 connection to the next request.
    fn release(&self, conn: Conn) {
        if self.closed.get() || conn.is_h2() {
            return;
        }
        if let Some(waiter) = self.next_waiter() {
            waiter.give(Grant::Conn(conn));
        } else {
            self.idle.borrow_mut().push(conn);
        }
    }

    /// Leave a connection open without ever using it again.
    pub(crate) fn abandon(&self, conn: Conn) {
        if self.closed.get() {
            return;
        }
        conn.complete();
        let mut abandoned = self.abandoned.borrow_mut();
        // Forget those that the server closed, but do not look every time.
        if abandoned.len() == abandoned.capacity() {
            abandoned.retain(|conn| !conn.sender.is_closed());
        }
        abandoned.push(conn);
    }
}

impl Permit {
    /// Open the connection. The slot is given back if that fails.
    pub(crate) async fn open(
        self,
        origin: &Rc<Origin>,
        connect: impl Future<Output = Result<(HttpStream, bool), ExecutionError>>,
    ) -> Result<Conn, ExecutionError> {
        let Permit {
            slot,
            lead,
            allowance,
            is_last,
        } = self;
        let opened = async {
            let (stream, is_h2) = connect.await?;
            Conn::start(stream, is_h2, slot, allowance).await
        };
        match opened.await {
            Ok(mut conn) if is_last => {
                conn.is_last = true;
                Ok(conn)
            }
            Ok(conn) => Ok(origin.opened(conn, lead)),
            Err(e) => {
                if let Some(lead) = lead {
                    lead.finish(|| Grant::Failed(e.clone()));
                }
                Err(e)
            }
        }
    }
}

/// Place of one connection under the limit. Dropping it lets the next request
/// in line open one.
pub(crate) struct Slot(Rc<Origin>);

impl Slot {
    fn try_new(origin: &Rc<Origin>) -> Option<Self> {
        let open = origin.open.get();
        if origin.limit > 0 && open >= origin.limit {
            return None;
        }
        origin.open.set(open + 1);
        add(&origin.in_all.open, 1);
        Some(Self(origin.clone()))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        match self.0.next_waiter() {
            Some(waiter) => waiter.give(Grant::Slot(Slot(self.0.clone()))),
            None => {
                self.0.open.set(self.0.open.get() - 1);
                add(&self.0.in_all.open, -1);
            }
        }
    }
}

/// Held by the request that opens the HTTP/2 connection others wait for. If
/// that request is cancelled, one of the others takes over.
pub(crate) struct Lead {
    origin: Rc<Origin>,
    opening: Rc<Opening>,
    /// Without those who wait.
    uses: Uses,
}

impl Lead {
    fn new(origin: &Rc<Origin>, allowance: Rc<Allowance>) -> Self {
        let uses = allowance.uses.get();
        let opening = Rc::new(Opening {
            allowance,
            waiters: Waiters::default(),
            has_slot: Cell::new(false),
        });
        origin.h2_opening.replace(Some(opening.clone()));
        Self {
            origin: origin.clone(),
            opening,
            uses,
        }
    }

    /// From now on, the others wait for the server.
    fn got_slot(&self) {
        self.opening.has_slot.set(true);
        for waiter in self.opening.waiters.0.borrow().iter() {
            if let Some(waker) = waiter.waker.take() {
                waker.wake();
            }
        }
    }

    fn finish(self, grant: impl Fn() -> Grant) {
        self.end(grant);
    }

    fn end(&self, grant: impl Fn() -> Grant) {
        let mut opening = self.origin.h2_opening.borrow_mut();
        // Another request may be opening the next one already.
        if opening
            .as_ref()
            .is_some_and(|o| Rc::ptr_eq(o, &self.opening))
        {
            *opening = None;
        }
        self.opening.waiters.wake_all(grant);
    }
}

impl Drop for Lead {
    fn drop(&mut self) {
        self.end(|| Grant::Retry);
    }
}

/// What a waiting request is given.
enum Grant {
    Conn(Conn),
    Slot(Slot),
    /// The connection could not be opened.
    Failed(ExecutionError),
    /// Circumstances changed; look again.
    Retry,
}

/// Requests waiting in order of arrival.
#[derive(Default)]
struct Waiters(RefCell<VecDeque<Rc<Waiter>>>);

#[derive(Default)]
struct Waiter {
    grant: RefCell<Option<Grant>>,
    waker: RefCell<Option<Waker>>,
}

impl Waiter {
    fn give(&self, grant: Grant) {
        self.grant.replace(Some(grant));
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

impl Waiters {
    fn wake_all(&self, grant: impl Fn() -> Grant) {
        for waiter in self.0.take() {
            waiter.give(grant());
        }
    }
}

struct Wait<'a> {
    origin: &'a Origin,
    line: &'a Waiters,
    waiter: Rc<Waiter>,
    is_served: bool,
}

impl Future for Wait<'_> {
    type Output = Grant;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Grant> {
        let grant = self.waiter.grant.take();
        match grant {
            Some(grant) => {
                self.is_served = true;
                Poll::Ready(grant)
            }
            None => {
                self.waiter.waker.replace(Some(cx.waker().clone()));
                Poll::Pending
            }
        }
    }
}

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        if self.is_served {
            return;
        }
        // Cancelled. If it was given something at the last moment, the next in
        // line gets it. A slot does that by itself when it is dropped.
        match self.waiter.grant.take() {
            Some(Grant::Conn(conn)) => self.origin.release(conn),
            Some(_) => {}
            None => {
                let mut line = self.line.0.borrow_mut();
                line.retain(|waiter| !Rc::ptr_eq(waiter, &self.waiter));
                if self.origin.is_queue(self.line) {
                    add(&self.origin.in_all.waiting, -1);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect::Connector;
    use crate::HttpConfig;
    use netanvil_types::{ConnectionPolicy, CountDistribution};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{channel, Sender as Hangup};
    use std::sync::Arc;

    /// A server that says nothing but what opens an HTTP/2 connection, until
    /// told to hang up.
    struct Server {
        port: u16,
        hang_up: Hangup<()>,
    }

    fn server() -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (hang_up, told) = channel::<()>();
        std::thread::spawn(move || {
            let mut streams = Vec::new();
            listener.set_nonblocking(true).unwrap();
            while told.recv_timeout(Duration::from_millis(1)).is_err() {
                if let Ok((stream, _)) = listener.accept() {
                    stream.set_nonblocking(true).unwrap();
                    streams.push(stream);
                }
                for stream in &mut streams {
                    let mut request = [0; 1024];
                    let is_read = stream.read(&mut request).is_ok();
                    if is_read && request.starts_with(b"PRI * HTTP/2.0") {
                        // Empty SETTINGS.
                        stream.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0]).unwrap();
                    }
                }
            }
        });
        Server { port, hang_up }
    }

    struct Pool {
        connector: Connector,
        origin: Rc<Origin>,
    }

    impl Pool {
        fn new(port: u16, limit: usize) -> Self {
            Self::with_policy(port, limit, ConnectionPolicy::KeepAlive)
        }

        fn with_policy(port: u16, limit: usize, policy: ConnectionPolicy) -> Self {
            let policy = Rc::new(ReusePolicy::new(policy));
            let tasks = Rc::<Tasks>::default();
            let endpoint = Endpoint {
                https: false,
                host: "127.0.0.1".into(),
                port,
            };
            Self {
                connector: Connector::new(Arc::default(), None, None, tasks.clone()),
                origin: Origin::new(endpoint, limit, policy, false, tasks, Rc::default()),
            }
        }

        fn permit(&self) -> Permit {
            let slot = Slot::try_new(&self.origin).unwrap();
            match self.origin.permit(slot, false) {
                Checkout::Open(permit) => permit,
                Checkout::Reused(_) => unreachable!(),
            }
        }

        async fn open(&self, permit: Permit) -> Conn {
            let progress = Progress::new(Duration::from_secs(30));
            let connect = self.connector.connect(&self.origin.endpoint, &progress);
            permit.open(&self.origin, connect).await.unwrap()
        }

        /// Whether a new request would get an open connection.
        async fn acquire(&self) -> (Conn, bool) {
            match self
                .origin
                .acquire(&Progress::new(Duration::from_secs(30)), false)
                .await
                .unwrap()
            {
                Checkout::Reused(conn) => (conn, true),
                Checkout::Open(permit) => (self.open(permit).await, false),
            }
        }

        async fn put_back(&self, conn: Conn) {
            self.origin.finished(conn);
            turn(10).await;
        }
    }

    async fn turn(ms: u64) {
        compio::time::sleep(Duration::from_millis(ms)).await;
    }

    #[compio::test]
    async fn only_usable_connections_are_reused() {
        let server = server();
        let pool = Pool::new(server.port, 0);
        let (conn, is_reused) = pool.acquire().await;
        assert!(!is_reused);
        pool.put_back(conn).await;
        let (conn, is_reused) = pool.acquire().await;
        assert!(is_reused);

        pool.put_back(conn).await;
        let long_ago = Instant::now().checked_sub(IDLE_TIMEOUT).unwrap();
        pool.origin.idle.borrow_mut()[0].idle_since.set(long_ago);
        let (conn, is_reused) = pool.acquire().await;
        assert!(!is_reused, "it was idle for too long");

        pool.put_back(conn).await;
        server.hang_up.send(()).unwrap();
        turn(50).await;
        assert_eq!(pool.origin.idle.borrow().len(), 1);
        assert!(pool.origin.take_idle().is_none(), "the server closed it");
    }

    /// The end of a connection is not collected while the thread is held up.
    #[compio::test]
    async fn a_connection_closed_meanwhile_is_not_reused() {
        let server = server();
        let pool = Pool::new(server.port, 0);
        let (idle, _) = pool.acquire().await;
        let (released, _) = pool.acquire().await;
        let idle_peer = idle.users.0.peer.clone();
        pool.put_back(idle).await;
        let peer = released.users.0.peer.clone();
        assert!(!peer.has_closed());
        let fds = [&idle_peer, &peer].map(|peer| peer.0.get().unwrap());
        let sockets = fds.map(|fd| std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap());

        // The response arrives, and the thread is held up before the
        // connection is back in the pool.
        released.complete();
        server.hang_up.send(()).unwrap();
        while !peer.has_closed() {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(20));
        pool.origin.release(released);
        assert_eq!(pool.origin.idle.borrow().len(), 2);
        assert!(pool.origin.idle.borrow().iter().all(Conn::is_ready));
        assert!(pool.origin.take_idle().is_none());

        turn(50).await;
        assert_eq!(pool.origin.open.get(), 0);
        assert!(peer.0.get().is_none(), "the stream is gone");
        // So is everything that owned a part of the sockets, such as the
        // futures for reading and writing.
        for entry in std::fs::read_dir("/proc/self/fd").unwrap() {
            let open = std::fs::read_link(entry.unwrap().path());
            assert!(!open.is_ok_and(|open| sockets.contains(&open)));
        }
    }

    /// A request can outlive the interest in its connection.
    #[compio::test]
    async fn nothing_is_kept_once_the_pool_is_closed() {
        let server = server();
        let pool = Pool::new(server.port, 0);
        let (conn, _) = pool.acquire().await;
        let (other, _) = pool.acquire().await;
        pool.origin.close();
        pool.put_back(conn).await;
        pool.origin.abandon(other);
        assert!(pool.origin.idle.borrow().is_empty());
        assert!(pool.origin.abandoned.borrow().is_empty());
        for _ in 0..200 {
            if pool.origin.open.get() == 0 {
                return;
            }
            turn(10).await;
        }
        panic!("{} connections are still open", pool.origin.open.get());
    }

    #[compio::test]
    async fn a_waiting_request_is_not_given_a_closed_connection() {
        let first = server();
        let pool = Pool::new(first.port, 1);
        let (conn, _) = pool.acquire().await;
        let progress = Progress::new(Duration::from_secs(30));
        let mut waiting = std::pin::pin!(pool.origin.acquire(&progress, false));
        assert!(futures_util::poll!(waiting.as_mut()).is_pending());
        pool.origin.release(conn);
        first.hang_up.send(()).unwrap();
        turn(50).await;
        // Not the connection, but permission to open another.
        let next = waiting.await.unwrap();
        assert!(matches!(next, Checkout::Open(_)));
    }

    /// Each of these leaves the queue in a way of its own.
    #[compio::test]
    async fn requests_that_wait_are_counted() {
        let server = server();
        let pool = Pool::new(server.port, 1);
        let in_all = pool.origin.in_all.clone();
        let counts = || (in_all.open.get(), in_all.waiting.get());
        let (conn, _) = pool.acquire().await;
        assert_eq!(counts(), (1, 0));
        let progress = [(); 4].map(|_| Progress::new(Duration::from_secs(30)));
        let acquire = |i: usize| Box::pin(pool.origin.acquire(&progress[i], false));
        let mut waiting = [0, 1, 2, 3].map(acquire);
        for request in &mut waiting {
            assert!(futures_util::poll!(request.as_mut()).is_pending());
        }
        assert_eq!(counts(), (1, 4));
        let [first, second, third, fourth] = waiting;
        drop(second);
        assert_eq!(counts(), (1, 3));
        pool.origin.release(conn);
        assert_eq!(counts(), (1, 2));
        let Checkout::Reused(conn) = first.await.unwrap() else {
            panic!("it was returned");
        };
        // Its slot goes to the next one.
        drop(conn);
        let Checkout::Open(permit) = third.await.unwrap() else {
            panic!("it was closed");
        };
        assert_eq!(counts(), (1, 1));
        // They all share it from now on.
        pool.origin.is_h2.set(true);
        pool.origin.wake_queue();
        drop((permit, fourth));
        assert_eq!(counts(), (0, 0));
    }

    #[compio::test]
    async fn an_idle_connection_makes_room_for_a_new_one() {
        let server = server();
        let pool = Pool::new(server.port, 1);
        let (conn, _) = pool.acquire().await;
        pool.put_back(conn).await;
        let progress = Progress::new(Duration::from_secs(30));
        // It is of no use if the server turns out to speak HTTP/2.
        pool.origin.is_h2.set(true);
        let acquire = pool.origin.acquire(&progress, false);
        let result = compio::time::timeout(Duration::from_secs(5), acquire).await;
        assert!(matches!(result, Ok(Ok(Checkout::Open(_)))));
        assert_eq!(pool.origin.open.get(), 1);
    }

    #[compio::test]
    async fn abandoned_connections_are_forgotten_once_closed() {
        let server = server();
        let pool = Pool::new(server.port, 0);
        for _ in 0..4 {
            let conn = pool.open(pool.permit()).await;
            pool.origin.abandon(conn);
        }
        let abandoned = || pool.origin.abandoned.borrow().len();
        assert_eq!(abandoned(), 4);
        server.hang_up.send(()).unwrap();
        turn(50).await;
        let fresh = self::server();
        let other = Pool::new(fresh.port, 0);
        let capacity = pool.origin.abandoned.borrow().capacity();
        for _ in 0..capacity {
            let (conn, _) = other.acquire().await;
            pool.origin.abandon(conn);
        }
        assert_eq!(abandoned(), capacity, "the first four are gone");
    }

    /// Several requests may open connections before it is known that the
    /// server speaks HTTP/2.
    #[compio::test]
    async fn one_http2_connection_is_enough() {
        let server = server();
        let config = HttpConfig {
            http_version: netanvil_types::HttpVersion::Http2c,
            ..Default::default()
        };
        let mut pool = Pool::new(server.port, 0);
        let tasks = pool.origin.tasks.clone();
        pool.connector = Connector::new(Arc::new(config), None, None, tasks);
        let (first, second) = (pool.permit(), pool.permit());
        let first = pool.open(first).await;
        let second = pool.open(second).await;
        assert!(Rc::ptr_eq(&first.users, &second.users));
        drop((first, second));
        for _ in 0..200 {
            if pool.origin.open.get() == 1 {
                break;
            }
            turn(10).await;
        }
        assert_eq!(pool.origin.open.get(), 1);
        assert!(pool.origin.shared_h2().is_some());
    }

    /// A request that moves to the connection of another counts there.
    #[compio::test]
    async fn an_http2_connection_is_used_up_by_all_its_requests() {
        let server = server();
        let config = HttpConfig {
            http_version: netanvil_types::HttpVersion::Http2c,
            ..Default::default()
        };
        let policy = ConnectionPolicy::Mixed {
            persistent_ratio: 1.0,
            connection_lifetime: Some(CountDistribution::Fixed(2)),
        };
        let mut pool = Pool::with_policy(server.port, 0, policy);
        let tasks = pool.origin.tasks.clone();
        pool.connector = Connector::new(Arc::new(config), None, None, tasks);
        // The protocol is not known yet, so each opens a connection.
        let permits = [pool.permit(), pool.permit(), pool.permit()];
        let mut conns = vec![];
        for permit in permits {
            conns.push(pool.open(permit).await);
        }
        assert!(Rc::ptr_eq(&conns[0].users, &conns[1].users));
        assert!(!Rc::ptr_eq(&conns[1].users, &conns[2].users));
        let is_last: Vec<_> = conns.iter().map(Conn::is_last).collect();
        assert_eq!(is_last, [false, true, false]);
    }

    /// Those that wait for an HTTP/2 connection go elsewhere if it turns out
    /// to be HTTP/1, and must not use up its requests.
    #[compio::test]
    async fn only_requests_on_the_connection_count() {
        let server = server();
        let policy = ConnectionPolicy::Mixed {
            persistent_ratio: 1.0,
            connection_lifetime: Some(CountDistribution::Fixed(3)),
        };
        let pool = Pool::with_policy(server.port, 0, policy);
        pool.origin.is_h2.set(true);
        let progress = Progress::new(Duration::from_secs(30));
        let Checkout::Open(permit) = pool.origin.acquire(&progress, false).await.unwrap() else {
            panic!("there is no connection yet");
        };
        let mut waiting = std::pin::pin!(pool.origin.acquire(&progress, false));
        assert!(futures_util::poll!(waiting.as_mut()).is_pending());
        let conn = pool.open(permit).await;
        assert!(!conn.is_last());
        assert!(matches!(waiting.await.unwrap(), Checkout::Open(_)));
        pool.put_back(conn).await;
        let (conn, is_reused) = pool.acquire().await;
        assert!(is_reused && !conn.is_last());
        pool.put_back(conn).await;
        let (conn, is_reused) = pool.acquire().await;
        assert!(is_reused && conn.is_last());
    }
}
