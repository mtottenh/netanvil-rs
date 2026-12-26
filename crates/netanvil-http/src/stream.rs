//! The byte stream between hyper, which polls, and io_uring, which owns
//! buffers until an operation completes.
//!
//! compio has an adapter for this, but its `poll_flush` never completes once
//! `poll_close` has started. hyper calls both until the shutdown is done, so
//! with that adapter a closed connection would keep its task, its socket and
//! the runtime's ring alive forever. Here, reading, writing and shutting down
//! are independent states, and shutting down begins with flushing.

use std::cell::{Cell, RefCell};
use std::future::{poll_fn, Future};
use std::io::{self, IoSlice};
use std::os::fd::{AsRawFd, RawFd};
use std::pin::Pin;
use std::rc::Rc;
use std::task::{ready, Context, Poll};

use bytes::Bytes;
use compio::buf::{BufResult, IoVectoredBuf};
use compio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use compio::net::TcpStream;
use futures_rustls::client::TlsStream;
use netanvil_net::{fast_open_outcome, was_never_open, write_opening, BufferCache};
use netanvil_types::{ExecutionError, FastOpen};

use crate::error;
use crate::observed::Observer;
use crate::tasks::Sockets;
use crate::throttle::MaybeThrottled;

/// First size of a connection's read buffer.
const MIN_READ: usize = 8 * 1024;
/// The read buffer doubles up to this size while reads fill it.
const MAX_READ: usize = 64 * 1024;
/// Bytes accepted from hyper before it has to wait for the socket.
pub(crate) const MAX_PENDING_WRITE: usize = 64 * 1024;
/// Request bodies are shared with the kernel from this size on. Below it, a copy
/// costs no more than handing over a second buffer.
const SHARE_FROM: usize = 16 * 1024;
/// rustls returns at most one record per read.
const TLS_RECORD: usize = 16 * 1024;

type Op<T> = Pin<Box<dyn Future<Output = T>>>;

/// Performs one operation after the other in the same future, so that only the
/// first of them allocates one.
struct Series<I, O> {
    slots: Rc<Slots<I, O>>,
    future: Op<()>,
    is_running: bool,
}

struct Slots<I, O> {
    input: Cell<Option<I>>,
    output: Cell<Option<O>>,
}

impl<I: 'static, O: 'static> Series<I, O> {
    fn new(mut operation: impl AsyncFnMut(I) -> O + 'static) -> Self {
        let slots = Rc::new(Slots {
            input: Cell::default(),
            output: Cell::default(),
        });
        let ends = slots.clone();
        let future = Box::pin(async move {
            loop {
                // Polled only when there is an operation, so nothing has to
                // wake it.
                let input = poll_fn(|_| ends.input.take().map_or(Poll::Pending, Poll::Ready)).await;
                ends.output.set(Some(operation(input).await));
            }
        });
        Self {
            slots,
            future,
            is_running: false,
        }
    }

    /// Begins with the next poll.
    fn start(&mut self, input: I) {
        debug_assert!(!self.is_running);
        self.slots.input.set(Some(input));
        self.is_running = true;
    }

    /// The result of the operation that was started last.
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<O> {
        let _never_ends = self.future.as_mut().poll(cx);
        let output = ready!(self.slots.output.take().map_or(Poll::Pending, Poll::Ready));
        self.is_running = false;
        Poll::Ready(output)
    }
}

/// Bytes on their way to the kernel: a copy, followed by a part of a body that
/// is shared with the request.
#[derive(Default)]
struct Outgoing {
    copied: Vec<u8>,
    shared: Option<Bytes>,
}

impl Outgoing {
    fn is_empty(&self) -> bool {
        self.copied.is_empty() && self.shared.is_none()
    }

    /// Whether nothing can follow until this has been written.
    fn is_full(&self) -> bool {
        self.copied.len() >= MAX_PENDING_WRITE || self.shared.is_some()
    }

    /// Write everything. The buffer comes back for the next write.
    async fn write_to(self, socket: &mut TcpStream) -> BufResult<(), Vec<u8>> {
        let write = async |this: Self| this.write_once(socket).await;
        let BufResult(result, this) = write_opening(self, write).await;
        BufResult(result, this.copied)
    }

    async fn write_once(mut self, socket: &mut TcpStream) -> BufResult<(), Self> {
        if self.shared.is_some() {
            return socket.write_vectored_all(self).await;
        }
        let BufResult(result, copied) = socket.write_all(self.copied).await;
        self.copied = copied;
        BufResult(result, self)
    }
}

impl IoVectoredBuf for Outgoing {
    fn iter_slice(&self) -> impl Iterator<Item = &[u8]> {
        [&self.copied[..], self.shared.as_deref().unwrap_or_default()].into_iter()
    }
}

/// The body of the request that a connection is about to send.
///
/// hyper lends the bytes it wants to have written, but io_uring has to own
/// them. For those that belong to this body, no copy is needed.
#[derive(Clone, Default)]
pub(crate) struct CurrentBody(Rc<RefCell<Bytes>>);

impl CurrentBody {
    pub(crate) fn set(&self, body: &Bytes) {
        if body.len() >= SHARE_FROM {
            self.0.replace(body.clone());
        }
    }

    fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }

    /// The same bytes as `part`, if they lie within the body.
    fn share(&self, part: &[u8]) -> Option<Bytes> {
        let mut body = self.0.borrow_mut();
        let start = (part.as_ptr() as usize).checked_sub(body.as_ptr() as usize)?;
        let end = start.checked_add(part.len())?;
        if end > body.len() {
            return None;
        }
        let shared = body.slice(start..end);
        if end == body.len() {
            // An idle connection does not keep it.
            *body = Bytes::new();
        }
        Some(shared)
    }
}

/// What is found out about a connection opened with TCP Fast Open while it is
/// used.
#[derive(Default)]
pub(crate) struct FastOpening {
    outcome: Cell<Option<FastOpen>>,
    failure: RefCell<Option<ExecutionError>>,
}

impl FastOpening {
    /// What came of the data in the SYN. Known once something has arrived, and
    /// only told once, so that no connection counts for two requests.
    pub(crate) fn take_outcome(&self) -> Option<FastOpen> {
        self.outcome.take()
    }

    /// Why the connection was never open, if so. This explains whatever errors
    /// follow from that: it must not look as if the server had broken off.
    pub(crate) fn failure(&self) -> Option<ExecutionError> {
        self.failure.borrow().clone()
    }

    /// Reading has ended or writing has failed.
    fn check<T>(&self, socket: &TcpStream, result: &io::Result<T>) {
        if was_never_open(socket) {
            let e = result.as_ref().err().and_then(io::Error::raw_os_error);
            let e = e.map_or(
                io::ErrorKind::NotConnected.into(),
                io::Error::from_raw_os_error,
            );
            self.failure.borrow_mut().get_or_insert(error::connect(e));
        }
    }
}

/// The receiving side of a socket: throttled and sampled as configured.
pub(crate) struct SocketReader {
    stream: MaybeThrottled<TcpStream>,
    observer: Option<Observer>,
    /// Until something has arrived.
    fast_opening: Option<Rc<FastOpening>>,
}

impl SocketReader {
    pub(crate) fn new(stream: MaybeThrottled<TcpStream>, observer: Option<Observer>) -> Self {
        Self {
            stream,
            observer,
            fast_opening: None,
        }
    }

    /// The socket was opened with TCP Fast Open.
    pub(crate) fn with_fast_open(mut self) -> Self {
        self.fast_opening = Some(Rc::default());
        self
    }

    fn is_throttled(&self) -> bool {
        matches!(self.stream, MaybeThrottled::Throttled(_))
    }

    async fn read(&mut self, buf: Vec<u8>) -> BufResult<usize, Vec<u8>> {
        let result = self.stream.read(buf).await;
        let socket = self.stream.get_ref();
        if let Some(observer) = &mut self.observer {
            observer.after_read(socket);
        }
        if let Some(opening) = &self.fast_opening {
            if matches!(result.0, Ok(1..)) {
                opening.outcome.set(fast_open_outcome(socket));
                self.fast_opening = None;
            } else {
                opening.check(socket, &result.0);
            }
        }
        result
    }
}

/// Tells whether the server has closed a connection, for as long as the
/// connection has a socket.
#[derive(Clone)]
pub(crate) struct Peer(pub(crate) Rc<Cell<Option<RawFd>>>);

impl Peer {
    /// Ask the kernel. What compio knows is as old as the last turn of the event
    /// loop.
    pub(crate) fn has_closed(&self) -> bool {
        let Some(fd) = self.0.get() else {
            return true;
        };
        let mut poll = libc::pollfd {
            fd,
            // Unlike reading, this also works behind data that has not been
            // read, such as the goodbye of TLS.
            events: libc::POLLRDHUP,
            revents: 0,
        };
        // SAFETY: `poll` is one valid entry. The descriptor is open: the stream
        // that owns the socket takes it out of here when it is dropped.
        //
        // If the call fails (-1), the connection counts as open.
        unsafe { libc::poll(&mut poll, 1, 0) == 1 }
    }
}

/// Clears the descriptor when the stream is dropped.
struct PeerOwner(Peer);

impl Drop for PeerOwner {
    fn drop(&mut self) {
        self.0 .0.set(None);
    }
}

/// A TCP socket as a poll-based stream.
///
/// Every operation owns what it needs, so nothing here refers to itself, and
/// dropping the stream cancels whatever is in progress.
pub(crate) struct SocketIo {
    /// First, so that it is cleared before the socket is closed. The socket
    /// stays open at least until the operations and the field below are dropped.
    peer: PeerOwner,
    fast_opening: Option<Rc<FastOpening>>,
    /// See [`await_request`](Self::await_request).
    awaits_request: bool,

    reads: Series<Vec<u8>, BufResult<usize, Vec<u8>>>,
    read_buf: Vec<u8>,
    read_pos: usize,
    is_throttled: bool,
    eof: bool,

    socket: TcpStream,
    /// Accepted, but not yet given to the kernel.
    pending: Outgoing,
    /// Takes the place of the buffer in `pending` while that is with the kernel.
    /// Only allocated for more than fits into one of them.
    spare: Vec<u8>,
    /// Where large ones are while the connection has nothing to send.
    spares: Rc<BufferCache>,
    writes: Series<Outgoing, BufResult<(), Vec<u8>>>,

    shutdown_op: Option<Op<io::Result<()>>>,
    is_shut_down: bool,
    sockets: Rc<Sockets>,
}

impl Drop for SocketIo {
    fn drop(&mut self) {
        self.sockets.release(&self.socket);
    }
}

impl SocketIo {
    /// `spares` has buffers of [`MAX_PENDING_WRITE`].
    pub(crate) fn new(
        mut reader: SocketReader,
        socket: TcpStream,
        sockets: Rc<Sockets>,
        spares: Rc<BufferCache>,
    ) -> Self {
        let mut writer = socket.clone();
        let fast_opening = reader.fast_opening.clone();
        let opening = fast_opening.clone();
        let write = async move |out: Outgoing| {
            let result = out.write_to(&mut writer).await;
            if let (Some(opening), Err(_)) = (&opening, &result.0) {
                opening.check(&writer, &result.0);
            }
            result
        };
        Self {
            fast_opening,
            awaits_request: false,
            peer: PeerOwner(Peer(Rc::new(Cell::new(Some(socket.as_raw_fd()))))),
            is_throttled: reader.is_throttled(),
            reads: Series::new(async move |buf| reader.read(buf).await),
            read_buf: Vec::with_capacity(MIN_READ),
            read_pos: 0,
            eof: false,
            socket,
            pending: Outgoing::default(),
            spare: Vec::new(),
            spares,
            writes: Series::new(write),
            shutdown_op: None,
            is_shut_down: false,
            sockets,
        }
    }

    /// None if the connection was opened as usual.
    pub(crate) fn fast_opening(&self) -> Option<Rc<FastOpening>> {
        self.fast_opening.clone()
    }

    /// Do not send what HTTP/2 begins a connection with before the first request
    /// had a chance to join it. hyper would have that wait for a write of its
    /// own, and with it for the end of the handshake.
    pub(crate) fn await_request(&mut self) {
        self.awaits_request = true;
    }

    /// Received bytes that were not consumed yet; empty at the end of the
    /// stream.
    fn poll_received(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<&[u8]>> {
        while self.read_pos == self.read_buf.len() && !self.eof {
            if !self.reads.is_running {
                let mut buf = std::mem::take(&mut self.read_buf);
                // The last read filled the buffer, so there was probably more.
                // A throttled connection keeps reading in small steps.
                let capacity = buf.capacity();
                if buf.len() == capacity && capacity < MAX_READ && !self.is_throttled {
                    buf = Vec::with_capacity(MIN_READ.max(capacity * 2));
                }
                buf.clear();
                self.read_pos = 0;
                self.reads.start(buf);
            }
            let BufResult(result, buf) = ready!(self.reads.poll(cx));
            self.read_buf = buf;
            match result {
                Ok(n) => self.eof = n == 0,
                Err(e) => {
                    self.read_buf.clear();
                    return Poll::Ready(Err(e));
                }
            }
        }
        Poll::Ready(Ok(&self.read_buf[self.read_pos..]))
    }

    /// Finish the write in progress, if any.
    fn poll_write_op(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.writes.is_running {
            let BufResult(result, mut buf) = ready!(self.writes.poll(cx));
            result?;
            // Reuse the allocation.
            buf.clear();
            if self.pending.copied.capacity() == 0 {
                self.pending.copied = buf;
            } else {
                self.spare = buf;
            }
        }
        Poll::Ready(Ok(()))
    }

    /// Give everything accepted so far to the kernel.
    fn start_write(&mut self) {
        let next = Outgoing {
            copied: std::mem::take(&mut self.spare),
            shared: None,
        };
        self.writes
            .start(std::mem::replace(&mut self.pending, next));
    }

    /// Wait until more bytes can be accepted; returns how many.
    fn poll_room(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        if self.pending.is_full() {
            ready!(self.poll_write_op(cx))?;
            // Not needed after a shared part, which the kernel takes from where
            // it is.
            if self.pending.shared.is_none() && self.spare.capacity() < MAX_PENDING_WRITE {
                self.spare = self.spares.take();
            }
            self.start_write();
            // An operation is only submitted once it is polled.
            if let Poll::Ready(result) = self.poll_write_op(cx) {
                result?;
            }
        }
        Poll::Ready(Ok(MAX_PENDING_WRITE - self.pending.copied.len()))
    }

    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if std::mem::take(&mut self.awaits_request) {
            // The request is there already, but has another task to go through.
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        loop {
            ready!(self.poll_write_op(cx))?;
            if self.pending.is_empty() {
                if self.spare.capacity() >= SHARE_FROM {
                    self.spares.give(std::mem::take(&mut self.spare));
                }
                return Poll::Ready(Ok(()));
            }
            self.start_write();
        }
    }

    /// Like `poll_write_vectored`, but does not copy large parts of `body`.
    fn poll_write_sharing(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
        body: &CurrentBody,
    ) -> Poll<io::Result<usize>> {
        let room = ready!(self.poll_room(cx))?;
        let mut left = room;
        for buf in bufs {
            let part = &buf[..left.min(buf.len())];
            if part.is_empty() {
                continue;
            }
            left -= part.len();
            if let Some(shared) = body.share(part) {
                self.pending.shared = Some(shared);
                break;
            }
            self.pending.copied.extend_from_slice(part);
        }
        Poll::Ready(Ok(room - left))
    }
}

impl futures_util::AsyncRead for SocketIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let received = ready!(self.poll_received(cx))?;
        let n = received.len().min(buf.len());
        buf[..n].copy_from_slice(&received[..n]);
        self.read_pos += n;
        Poll::Ready(Ok(n))
    }
}

impl futures_util::AsyncWrite for SocketIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let room = ready!(self.poll_room(cx))?;
        let n = room.min(buf.len());
        self.pending.copied.extend_from_slice(&buf[..n]);
        Poll::Ready(Ok(n))
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let room = ready!(self.poll_room(cx))?;
        let mut left = room;
        for buf in bufs {
            let n = left.min(buf.len());
            self.pending.copied.extend_from_slice(&buf[..n]);
            left -= n;
        }
        Poll::Ready(Ok(room - left))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_drain(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        ready!(this.poll_drain(cx))?;
        if !this.is_shut_down {
            let socket = &this.socket;
            let op = this.shutdown_op.get_or_insert_with(|| {
                let mut socket = socket.clone();
                Box::pin(async move { socket.shutdown().await })
            });
            let result = ready!(op.as_mut().poll(cx));
            this.shutdown_op = None;
            this.is_shut_down = true;
            result?;
        }
        Poll::Ready(Ok(()))
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "moved only when a connection opens, and a box would cost every read and write"
)]
enum Transport {
    Plain(SocketIo, CurrentBody),
    Tls(Box<TlsStream<SocketIo>>),
}

/// Bytes of HTTP that a connection has carried, without what TLS adds, until
/// someone takes them.
#[derive(Default)]
pub(crate) struct Traffic {
    pub(crate) written: Cell<u64>,
    pub(crate) read: Cell<u64>,
}

/// What hyper reads HTTP from and writes it to.
pub(crate) struct HttpStream {
    transport: Transport,
    traffic: Rc<Traffic>,
}

impl HttpStream {
    pub(crate) fn plain(io: SocketIo) -> Self {
        Self::new(Transport::Plain(io, CurrentBody::default()))
    }

    pub(crate) fn tls(stream: TlsStream<SocketIo>) -> Self {
        Self::new(Transport::Tls(Box::new(stream)))
    }

    fn new(transport: Transport) -> Self {
        Self {
            transport,
            traffic: Rc::default(),
        }
    }

    /// Counts what is written to and read from this stream.
    pub(crate) fn traffic(&self) -> Rc<Traffic> {
        self.traffic.clone()
    }

    /// Where to announce bodies that shall be written without a copy. None for
    /// TLS, which encrypts them into new memory.
    pub(crate) fn body(&self) -> Option<CurrentBody> {
        match &self.transport {
            Transport::Plain(_, body) => Some(body.clone()),
            Transport::Tls(_) => None,
        }
    }

    pub(crate) fn peer(&self) -> Peer {
        self.io().peer.0.clone()
    }

    /// None if the connection was opened as usual.
    pub(crate) fn fast_opening(&self) -> Option<Rc<FastOpening>> {
        self.io().fast_opening()
    }

    fn io(&self) -> &SocketIo {
        match &self.transport {
            Transport::Plain(io, _) => io,
            Transport::Tls(stream) => stream.get_ref().0,
        }
    }

    fn count_written(&self, result: Poll<io::Result<usize>>) -> Poll<io::Result<usize>> {
        if let Poll::Ready(Ok(n)) = &result {
            add(&self.traffic.written, *n);
        }
        result
    }
}

fn add(counter: &Cell<u64>, bytes: usize) {
    counter.set(counter.get() + bytes as u64);
}

impl hyper::rt::Read for HttpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        let n = match &mut self.transport {
            Transport::Plain(io, _) => {
                let received = ready!(io.poll_received(cx))?;
                let n = received.len().min(buf.remaining());
                buf.put_slice(&received[..n]);
                io.read_pos += n;
                n
            }
            Transport::Tls(stream) => {
                let len = buf.remaining().min(TLS_RECORD);
                // SAFETY: only initialized bytes are written through the
                // slice: first the zeros, then what `poll_read` stores.
                let slice = unsafe {
                    let uninit = &mut buf.as_mut()[..len];
                    uninit.fill(std::mem::MaybeUninit::new(0));
                    std::slice::from_raw_parts_mut(uninit.as_mut_ptr().cast::<u8>(), len)
                };
                let read = futures_util::AsyncRead::poll_read(Pin::new(stream), cx, slice);
                // The end without a goodbye in TLS is an error. If the response
                // has no length, it may be a part that somebody cut off. If it
                // has one, hyper does not read on after the last byte.
                let n = ready!(read)?;
                // SAFETY: the first `n` bytes were initialized above.
                unsafe { buf.advance(n) };
                n
            }
        };
        add(&self.traffic.read, n);
        Poll::Ready(Ok(()))
    }
}

impl hyper::rt::Write for HttpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = match &mut self.transport {
            Transport::Plain(io, _) => futures_util::AsyncWrite::poll_write(Pin::new(io), cx, buf),
            Transport::Tls(tls) => futures_util::AsyncWrite::poll_write(Pin::new(tls), cx, buf),
        };
        self.count_written(result)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        use futures_util::AsyncWrite;
        let result = match &mut self.transport {
            Transport::Plain(io, body) if !body.is_empty() => io.poll_write_sharing(cx, bufs, body),
            Transport::Plain(io, _) => Pin::new(io).poll_write_vectored(cx, bufs),
            Transport::Tls(tls) => Pin::new(tls).poll_write_vectored(cx, bufs),
        };
        self.count_written(result)
    }

    /// Bodies are then passed on as they are, not copied behind the head first.
    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.transport {
            Transport::Plain(io, _) => futures_util::AsyncWrite::poll_flush(Pin::new(io), cx),
            Transport::Tls(tls) => futures_util::AsyncWrite::poll_flush(Pin::new(tls), cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.transport {
            Transport::Plain(io, _) => futures_util::AsyncWrite::poll_close(Pin::new(io), cx),
            Transport::Tls(tls) => futures_util::AsyncWrite::poll_close(Pin::new(tls), cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::AsyncWriteExt as _;
    use std::io::Read;

    /// A socket that takes little at a time, and what its server receives.
    fn narrow_socket() -> (SocketIo, std::thread::JoinHandle<Vec<u8>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        socket2::SockRef::from(&client)
            .set_send_buffer_size(1)
            .unwrap();
        let received = std::thread::spawn(move || {
            let mut received = Vec::new();
            server.read_to_end(&mut received).unwrap();
            received
        });
        let tcp = TcpStream::from_std(client).unwrap();
        let reader = SocketReader::new(MaybeThrottled::Direct(tcp.clone()), None);
        let spares = Rc::new(BufferCache::new(MAX_PENDING_WRITE));
        let io = SocketIo::new(reader, tcp, Rc::default(), spares);
        (io, received)
    }

    /// The kernel may take less than it is offered.
    #[compio::test]
    async fn short_writes_are_continued() {
        let (mut io, received) = narrow_socket();
        let data: Vec<u8> = (0..1_000_000u32).map(|n| n as u8).collect();
        io.write_all(&data).await.unwrap();
        io.close().await.unwrap();
        drop(io);
        assert!(received.join().unwrap() == data);
    }

    /// There can be thousands of idle connections.
    #[compio::test]
    async fn an_idle_connection_keeps_only_one_buffer() {
        let (mut io, received) = narrow_socket();
        let data = vec![b'x'; 5 * MAX_PENDING_WRITE / 2];
        for _ in 0..3 {
            io.write_all(&data).await.unwrap();
            io.flush().await.unwrap();
            assert_eq!(io.spare.capacity(), 0);
            assert!(io.pending.copied.capacity() <= 2 * MAX_PENDING_WRITE);
        }
        drop(io);
        assert_eq!(received.join().unwrap().len(), 3 * data.len());
    }

    /// The parts of a body that hyper asks for go out in order, whether they
    /// are shared or not, and whatever the kernel takes at a time.
    #[compio::test]
    async fn bodies_are_shared_without_losing_a_byte() {
        let data: Bytes = (0..1_000_000u32).map(|n| (n % 251) as u8).collect();
        for announced in [data.clone(), Bytes::from_static(&[1; SHARE_FROM])] {
            let (mut io, received) = narrow_socket();
            let body = CurrentBody::default();
            body.set(&announced);
            let mut rest = [b"head".as_slice(), &data];
            while !rest[1].is_empty() {
                let bufs = rest.map(IoSlice::new);
                let mut n = poll_fn(|cx| io.poll_write_sharing(cx, &bufs, &body))
                    .await
                    .unwrap();
                assert!((1..=MAX_PENDING_WRITE).contains(&n));
                for part in &mut rest {
                    let some = n.min(part.len());
                    *part = &part[some..];
                    n -= some;
                }
            }
            io.close().await.unwrap();
            drop(io);
            assert!(received.join().unwrap() == [b"head", &data[..]].concat());
            // Nothing keeps the memory of a body that was sent.
            assert_eq!(body.is_empty(), announced == data);
        }
    }

    #[test]
    fn a_closed_peer_is_noticed_behind_unread_data() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        let peer = Peer(Rc::new(Cell::new(Some(client.as_raw_fd()))));
        assert!(!peer.has_closed());
        std::io::Write::write_all(&mut server, b"goodbye").unwrap();
        assert!(!peer.has_closed(), "it only sent something");
        drop(server);
        assert!(peer.has_closed());
    }
}
