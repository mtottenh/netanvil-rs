//! The byte stream between hyper, which polls, and io_uring, which owns
//! buffers until an operation completes.
//!
//! compio has an adapter for this, but its `poll_flush` never completes once
//! `poll_close` has started. hyper calls both until the shutdown is done, so
//! with that adapter a closed connection would keep its task, its socket and
//! the runtime's ring alive forever. Here, reading, writing and shutting down
//! are independent states, and shutting down begins with flushing.

use std::cell::Cell;
use std::future::{poll_fn, Future};
use std::io::{self, IoSlice};
use std::os::fd::{AsRawFd, RawFd};
use std::pin::Pin;
use std::rc::Rc;
use std::task::{ready, Context, Poll};

use compio::buf::BufResult;
use compio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use compio::net::TcpStream;
use futures_rustls::client::TlsStream;

use crate::observed::Observer;
use crate::tasks::Sockets;
use crate::throttle::MaybeThrottled;

/// First size of a connection's read buffer.
const MIN_READ: usize = 8 * 1024;
/// The read buffer doubles up to this size while reads fill it.
const MAX_READ: usize = 64 * 1024;
/// Bytes accepted from hyper before it has to wait for the socket.
const MAX_PENDING_WRITE: usize = 64 * 1024;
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

/// The receiving side of a socket: throttled and sampled as configured.
pub(crate) struct SocketReader {
    stream: MaybeThrottled<TcpStream>,
    observer: Option<Observer>,
}

impl SocketReader {
    pub(crate) fn new(stream: MaybeThrottled<TcpStream>, observer: Option<Observer>) -> Self {
        Self { stream, observer }
    }

    fn is_throttled(&self) -> bool {
        matches!(self.stream, MaybeThrottled::Throttled(_))
    }

    async fn read(&mut self, buf: Vec<u8>) -> BufResult<usize, Vec<u8>> {
        let result = self.stream.read(buf).await;
        if let Some(observer) = &mut self.observer {
            observer.after_read(self.stream.get_ref());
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

    reads: Series<Vec<u8>, BufResult<usize, Vec<u8>>>,
    read_buf: Vec<u8>,
    read_pos: usize,
    is_throttled: bool,
    eof: bool,

    socket: TcpStream,
    /// Accepted, but not yet given to the kernel.
    pending: Vec<u8>,
    writes: Series<Vec<u8>, BufResult<(), Vec<u8>>>,

    shutdown_op: Option<Op<io::Result<()>>>,
    is_shut_down: bool,
    sockets: Rc<Sockets>,
}

impl Drop for SocketIo {
    fn drop(&mut self) {
        if crate::ports::are_chosen() {
            if let Ok(addr) = self.socket.local_addr() {
                crate::ports::give_back(addr.port(), false);
            }
        }
        self.sockets.release(&self.socket);
    }
}

impl SocketIo {
    pub(crate) fn new(mut reader: SocketReader, socket: TcpStream, sockets: Rc<Sockets>) -> Self {
        let mut writer = socket.clone();
        Self {
            peer: PeerOwner(Peer(Rc::new(Cell::new(Some(socket.as_raw_fd()))))),
            is_throttled: reader.is_throttled(),
            reads: Series::new(async move |buf| reader.read(buf).await),
            read_buf: Vec::with_capacity(MIN_READ),
            read_pos: 0,
            eof: false,
            socket,
            pending: Vec::new(),
            writes: Series::new(async move |buf| writer.write_all(buf).await),
            shutdown_op: None,
            is_shut_down: false,
            sockets,
        }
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
            let BufResult(result, buf) = ready!(self.writes.poll(cx));
            result?;
            // Reuse the allocation.
            if self.pending.is_empty() {
                self.pending = buf;
                self.pending.clear();
            }
        }
        Poll::Ready(Ok(()))
    }

    /// Give everything accepted so far to the kernel.
    fn start_write(&mut self) {
        self.writes.start(std::mem::take(&mut self.pending));
    }

    /// Wait until more bytes can be accepted; returns how many.
    fn poll_room(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        if self.pending.len() >= MAX_PENDING_WRITE {
            ready!(self.poll_write_op(cx))?;
            self.start_write();
            // An operation is only submitted once it is polled.
            if let Poll::Ready(result) = self.poll_write_op(cx) {
                result?;
            }
        }
        Poll::Ready(Ok(MAX_PENDING_WRITE - self.pending.len()))
    }

    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            ready!(self.poll_write_op(cx))?;
            if self.pending.is_empty() {
                return Poll::Ready(Ok(()));
            }
            self.start_write();
        }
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
        self.pending.extend_from_slice(&buf[..n]);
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
            self.pending.extend_from_slice(&buf[..n]);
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

enum Transport {
    Plain(SocketIo),
    Tls(Box<TlsStream<SocketIo>>),
}

/// What hyper reads HTTP from and writes it to.
pub(crate) struct HttpStream {
    transport: Transport,
    written: Rc<Cell<u64>>,
}

impl HttpStream {
    pub(crate) fn plain(io: SocketIo) -> Self {
        Self::new(Transport::Plain(io))
    }

    pub(crate) fn tls(stream: TlsStream<SocketIo>) -> Self {
        Self::new(Transport::Tls(Box::new(stream)))
    }

    fn new(transport: Transport) -> Self {
        Self {
            transport,
            written: Rc::default(),
        }
    }

    /// Counts the bytes of HTTP written to this stream, before encryption.
    pub(crate) fn written(&self) -> Rc<Cell<u64>> {
        self.written.clone()
    }

    pub(crate) fn peer(&self) -> Peer {
        let io = match &self.transport {
            Transport::Plain(io) => io,
            Transport::Tls(stream) => stream.get_ref().0,
        };
        io.peer.0.clone()
    }

    fn count(&self, result: Poll<io::Result<usize>>) -> Poll<io::Result<usize>> {
        if let Poll::Ready(Ok(n)) = &result {
            self.written.set(self.written.get() + *n as u64);
        }
        result
    }
}

impl hyper::rt::Read for HttpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut self.transport {
            Transport::Plain(io) => {
                let received = ready!(io.poll_received(cx))?;
                let n = received.len().min(buf.remaining());
                buf.put_slice(&received[..n]);
                io.read_pos += n;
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
            }
        }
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
            Transport::Plain(io) => futures_util::AsyncWrite::poll_write(Pin::new(io), cx, buf),
            Transport::Tls(tls) => futures_util::AsyncWrite::poll_write(Pin::new(tls), cx, buf),
        };
        self.count(result)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        use futures_util::AsyncWrite;
        let result = match &mut self.transport {
            Transport::Plain(io) => Pin::new(io).poll_write_vectored(cx, bufs),
            Transport::Tls(tls) => Pin::new(tls).poll_write_vectored(cx, bufs),
        };
        self.count(result)
    }

    /// Bodies are then passed on as they are, not copied behind the head first.
    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.transport {
            Transport::Plain(io) => futures_util::AsyncWrite::poll_flush(Pin::new(io), cx),
            Transport::Tls(tls) => futures_util::AsyncWrite::poll_flush(Pin::new(tls), cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.transport {
            Transport::Plain(io) => futures_util::AsyncWrite::poll_close(Pin::new(io), cx),
            Transport::Tls(tls) => futures_util::AsyncWrite::poll_close(Pin::new(tls), cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::AsyncWriteExt as _;
    use std::io::Read;

    /// The kernel may take less than it is offered.
    #[compio::test]
    async fn short_writes_are_continued() {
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
        let mut io = SocketIo::new(reader, tcp, Rc::default());
        let data: Vec<u8> = (0..1_000_000u32).map(|n| n as u8).collect();
        io.write_all(&data).await.unwrap();
        io.close().await.unwrap();
        drop(io);
        assert!(received.join().unwrap() == data);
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
