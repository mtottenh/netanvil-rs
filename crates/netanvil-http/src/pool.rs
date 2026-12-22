//! Connections to one target, kept and shared between requests.
//!
//! The pool decides which connection a request uses. HTTP/1 connections carry
//! one request at a time and go back to the pool afterwards. An HTTP/2
//! connection is shared, and requests that arrive while it is being opened
//! wait for it.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::client::conn::{http1, http2, TrySendError};
use hyper::{Request, Response};
use netanvil_types::ExecutionError;

use crate::connect::Endpoint;
use crate::error;
use crate::progress::Progress;
use crate::stream::HttpStream;
use crate::tasks::Tasks;

pub(crate) type HttpRequest = Request<Full<Bytes>>;

/// Do not trust a connection that was idle for longer. Middleboxes forget
/// about them without telling either side.
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);

enum Sender {
    H1(http1::SendRequest<Full<Bytes>>),
    H2(http2::SendRequest<Full<Bytes>>),
}

/// The part of a connection that outlives a single use of it.
struct Shared {
    written: Rc<Cell<u64>>,
    /// Why the connection ended, if no request was told.
    failure: RefCell<Option<ExecutionError>>,
}

/// The right to send requests on an open connection. The connection closes
/// when the last sender is gone and all responses are complete.
pub(crate) struct Conn {
    sender: Sender,
    shared: Rc<Shared>,
}

impl Conn {
    /// Start HTTP on `stream`. The connection gives up `slot` once its socket
    /// is closed.
    pub(crate) async fn start(
        stream: HttpStream,
        is_h2: bool,
        slot: Slot,
    ) -> Result<Self, ExecutionError> {
        let shared = Rc::new(Shared {
            written: stream.written(),
            failure: RefCell::default(),
        });
        let state = shared.clone();
        // The slot is dropped after the connection, which owns the socket.
        async fn drive(
            slot: Slot,
            state: Rc<Shared>,
            connection: impl Future<Output = hyper::Result<()>>,
        ) {
            let _slot = slot;
            if let Err(e) = connection.await {
                tracing::debug!("connection ended: {e:?}");
                state.failure.replace(Some(error::exchange(&e)));
            }
        }
        let tasks = slot.0.tasks.clone();
        let sender = if is_h2 {
            let (sender, connection) = http2::Builder::new(LocalExecutor(tasks.clone()))
                .handshake(stream)
                .await
                .map_err(|e| error::exchange(&e))?;
            tasks.spawn(drive(slot, state, connection));
            Sender::H2(sender)
        } else {
            let (sender, connection) = http1::handshake(stream)
                .await
                .map_err(|e| error::exchange(&e))?;
            tasks.spawn(drive(slot, state, connection));
            Sender::H1(sender)
        };
        Ok(Self { sender, shared })
    }

    pub(crate) fn is_h2(&self) -> bool {
        matches!(self.sender, Sender::H2(_))
    }

    /// Whether a request can be sent right now.
    fn is_ready(&self) -> bool {
        match &self.sender {
            Sender::H1(sender) => sender.is_ready(),
            Sender::H2(sender) => sender.is_ready(),
        }
    }

    /// Another handle to the same connection, which only HTTP/2 allows.
    fn share(&self) -> Option<Self> {
        match &self.sender {
            Sender::H1(_) => None,
            Sender::H2(sender) => Some(Self {
                sender: Sender::H2(sender.clone()),
                shared: self.shared.clone(),
            }),
        }
    }

    /// Send a request and wait for the head of the response. The request comes
    /// back with the error if nothing of it was sent.
    pub(crate) async fn send(
        &mut self,
        request: HttpRequest,
    ) -> Result<Response<Incoming>, (ExecutionError, Option<HttpRequest>)> {
        let result = match &mut self.sender {
            Sender::H1(sender) => sender.try_send_request(request).await,
            Sender::H2(sender) => sender.try_send_request(request).await,
        };
        result.map_err(|mut e: TrySendError<_>| {
            let request = e.take_message();
            // A connection that ended before it saw the request knows better
            // why than the request does.
            let failure = self.shared.failure.take();
            (
                failure.unwrap_or_else(|| error::exchange(&e.into_error())),
                request,
            )
        })
    }

    /// Counts the bytes of HTTP written to this connection.
    pub(crate) fn written(&self) -> Rc<Cell<u64>> {
        self.shared.written.clone()
    }
}

/// Runs the background tasks of HTTP/2 connections on this core.
#[derive(Clone)]
struct LocalExecutor(Rc<Tasks>);

impl<F: Future<Output = ()> + 'static> hyper::rt::Executor<F> for LocalExecutor {
    fn execute(&self, future: F) {
        self.0.spawn(future);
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
}

/// The connections to one target.
pub(crate) struct Origin {
    pub(crate) endpoint: Endpoint,
    /// Where connections run.
    tasks: Rc<Tasks>,
    /// 0 = unlimited.
    limit: usize,
    /// Connections that exist or are being opened.
    open: Cell<usize>,
    /// Most recently used last.
    idle: RefCell<Vec<Idle>>,
    /// Requests waiting because of the limit.
    queue: Waiters,
    /// The target is known to speak HTTP/2.
    is_h2: Cell<bool>,
    /// The HTTP/2 connection for all requests.
    h2: RefCell<Option<Conn>>,
    /// A request is opening the HTTP/2 connection.
    h2_opening: Cell<bool>,
    /// Requests waiting for it.
    h2_waiters: Waiters,
    /// Connections that stay open but are not used again.
    abandoned: RefCell<Vec<Conn>>,
    /// The executor is gone, so connections must not be kept.
    closed: Cell<bool>,
}

struct Idle {
    conn: Conn,
    since: Instant,
}

impl Origin {
    pub(crate) fn new(endpoint: Endpoint, limit: usize, is_h2: bool, tasks: Rc<Tasks>) -> Rc<Self> {
        Rc::new(Self {
            endpoint,
            tasks,
            limit,
            open: Cell::default(),
            idle: RefCell::default(),
            queue: Waiters::default(),
            is_h2: Cell::new(is_h2),
            h2: RefCell::default(),
            h2_opening: Cell::default(),
            h2_waiters: Waiters::default(),
            abandoned: RefCell::default(),
            closed: Cell::default(),
        })
    }

    /// Close idle connections, now and in the future.
    pub(crate) fn close(&self) {
        self.closed.set(true);
        self.idle.take();
        self.h2.take();
        self.abandoned.take();
    }

    /// Get a connection for one request, waiting for it if necessary.
    pub(crate) async fn acquire(
        self: &Rc<Self>,
        progress: &Progress,
    ) -> Result<Checkout, ExecutionError> {
        loop {
            if self.is_h2.get() {
                if let Some(conn) = self.shared_h2() {
                    return Ok(Checkout::Reused(conn));
                }
                if !self.h2_opening.get() {
                    let lead = Some(Lead::new(self));
                    let slot = self.slot(progress).await;
                    return Ok(Checkout::Open(Permit { slot, lead }));
                }
                match self.wait(&self.h2_waiters).await {
                    Grant::Conn(conn) => return Ok(Checkout::Reused(conn)),
                    Grant::Failed(e) => return Err(e),
                    Grant::Slot(_) | Grant::Retry => continue,
                }
            }
            if let Some(conn) = self.take_idle() {
                return Ok(Checkout::Reused(conn));
            }
            if let Some(slot) = Slot::try_new(self) {
                return Ok(Checkout::Open(Permit { slot, lead: None }));
            }
            progress.queued(self.limit);
            let grant = self.wait(&self.queue).await;
            progress.dequeued();
            match grant {
                // It was idle for no time at all, but may have closed before
                // this request got to run.
                Grant::Conn(conn) if conn.is_ready() => return Ok(Checkout::Reused(conn)),
                Grant::Slot(slot) => return Ok(Checkout::Open(Permit { slot, lead: None })),
                Grant::Conn(_) | Grant::Failed(_) | Grant::Retry => continue,
            }
        }
    }

    /// Get a connection that no other request will use afterwards. Takes one
    /// from the pool if there is one.
    pub(crate) async fn acquire_last_use(self: &Rc<Self>, progress: &Progress) -> Checkout {
        let shared = self.h2.take().filter(Conn::is_ready);
        match shared.or_else(|| self.take_idle()) {
            Some(conn) => Checkout::Reused(conn),
            None => self.acquire_new(progress).await,
        }
    }

    /// Get permission to open a connection, whatever is in the pool.
    pub(crate) async fn acquire_new(self: &Rc<Self>, progress: &Progress) -> Checkout {
        Checkout::Open(Permit {
            slot: self.slot(progress).await,
            lead: None,
        })
    }

    async fn slot(self: &Rc<Self>, progress: &Progress) -> Slot {
        loop {
            if let Some(slot) = Slot::try_new(self) {
                return slot;
            }
            // An idle connection could keep its slot forever. Close it.
            drop(self.idle.borrow_mut().pop());
            progress.queued(self.limit);
            let grant = self.wait(&self.queue).await;
            progress.dequeued();
            match grant {
                Grant::Slot(slot) => return slot,
                // Not wanted here; dropping it makes room.
                Grant::Conn(_) | Grant::Failed(_) | Grant::Retry => {}
            }
        }
    }

    /// Wait in line until given something.
    fn wait<'a>(&'a self, line: &'a Waiters) -> Wait<'a> {
        let waiter = Rc::<Waiter>::default();
        line.0.borrow_mut().push_back(waiter.clone());
        Wait {
            origin: self,
            line,
            waiter,
            is_served: false,
        }
    }

    fn take_idle(&self) -> Option<Conn> {
        let mut idle = self.idle.borrow_mut();
        while let Some(Idle { conn, since }) = idle.pop() {
            if conn.is_ready() && since.elapsed() < IDLE_TIMEOUT {
                return Some(conn);
            }
        }
        None
    }

    fn shared_h2(&self) -> Option<Conn> {
        let mut h2 = self.h2.borrow_mut();
        if !h2.as_ref()?.is_ready() {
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
            // for a connection of their own.
            drop(lead);
            return conn;
        };
        if self.closed.get() {
            return ours;
        }
        // Several connections may have been opened before the protocol was
        // known. One is enough.
        if let Some(existing) = self.shared_h2() {
            return existing;
        }
        self.h2.replace(Some(conn));
        if let Some(lead) = lead {
            lead.finish(|| Grant::Conn(ours.share().expect("HTTP/2")));
        }
        self.queue.wake_all(|| Grant::Retry);
        ours
    }

    /// Take back an HTTP/1 connection whose response was read completely. HTTP/2
    /// connections are shared, so there is nothing to take back.
    pub(crate) fn finished(self: &Rc<Self>, conn: Conn) {
        let Sender::H1(sender) = &conn.sender else {
            return;
        };
        if sender.is_ready() {
            self.release(conn);
        } else if !sender.is_closed() {
            // The connection task has yet to notice that it is done, or that
            // the server wants to close.
            let origin = self.clone();
            compio::runtime::spawn(async move {
                let mut conn = conn;
                if let Sender::H1(sender) = &mut conn.sender {
                    if sender.ready().await.is_ok() {
                        origin.release(conn);
                    }
                }
            })
            .detach();
        }
    }

    /// Hand an unused HTTP/1 connection to the next request.
    fn release(&self, conn: Conn) {
        if self.closed.get() || conn.is_h2() {
            return;
        }
        if let Some(waiter) = self.queue.next() {
            waiter.give(Grant::Conn(conn));
        } else {
            self.idle.borrow_mut().push(Idle {
                conn,
                since: Instant::now(),
            });
        }
    }

    /// Leave a connection open without ever using it again.
    pub(crate) fn abandon(&self, conn: Conn) {
        if self.closed.get() {
            return;
        }
        let mut abandoned = self.abandoned.borrow_mut();
        // Forget those that the server closed, but do not look every time.
        if abandoned.len() == abandoned.capacity() {
            abandoned.retain(|conn| match &conn.sender {
                Sender::H1(sender) => !sender.is_closed(),
                Sender::H2(sender) => !sender.is_closed(),
            });
        }
        abandoned.push(conn);
    }
}

impl Permit {
    /// Open the connection. The slot is given back if that fails.
    pub(crate) async fn open(
        self,
        origin: &Rc<Origin>,
        exclusive: bool,
        connect: impl Future<Output = Result<(HttpStream, bool), ExecutionError>>,
    ) -> Result<Conn, ExecutionError> {
        let Permit { slot, lead } = self;
        let opened = async {
            let (stream, is_h2) = connect.await?;
            Conn::start(stream, is_h2, slot).await
        };
        match opened.await {
            Ok(conn) if exclusive => Ok(conn),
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
        Some(Self(origin.clone()))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        match self.0.queue.next() {
            Some(waiter) => waiter.give(Grant::Slot(Slot(self.0.clone()))),
            None => self.0.open.set(self.0.open.get() - 1),
        }
    }
}

/// Held by the request that opens the HTTP/2 connection others wait for. If
/// that request is cancelled, one of the others takes over.
pub(crate) struct Lead(Rc<Origin>);

impl Lead {
    fn new(origin: &Rc<Origin>) -> Self {
        origin.h2_opening.set(true);
        Self(origin.clone())
    }

    fn finish(self, grant: impl Fn() -> Grant) {
        self.0.h2_opening.set(false);
        self.0.h2_waiters.wake_all(grant);
    }
}

impl Drop for Lead {
    fn drop(&mut self) {
        self.0.h2_opening.set(false);
        self.0.h2_waiters.wake_all(|| Grant::Retry);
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
    fn next(&self) -> Option<Rc<Waiter>> {
        self.0.borrow_mut().pop_front()
    }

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
            }
        }
    }
}
