//! A UDP socket shared by concurrent requests to one target.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io;
use std::os::fd::AsRawFd;
use std::rc::Rc;

use bytes::Bytes;
use compio::buf::BufResult;
use compio::net::UdpSocket;
use compio::runtime::JoinHandle;
use netanvil_net::{oneshot, Receiver, Sender, MAX_DATAGRAM};

use crate::loss_tracker::{LossTracker, Receipt};

/// Sequence number that starts every datagram, in both directions.
///
/// Big-endian, so that the first byte on the wire stays 0: the test server
/// takes a first byte of 0xF0 and up for one of its protocol headers.
pub(crate) const SEQ_LEN: usize = 8;

/// Datagrams to take from the socket without going back to the event loop.
const BURST: usize = 64;

/// The same when a request is about to end without a reply. More than usually fit
/// into a socket, but a flood must not keep this thread busy for ever.
const LAST_LOOK: usize = 4096;

/// How the wait for a reply ended.
pub(crate) enum Reply {
    /// Size of the datagram, sequence number included, and its content without
    /// that if the channel keeps it.
    Received(usize, Option<Bytes>),
    /// The socket reported an error, e.g. that the port is unreachable.
    Failed(io::Error),
}

/// A connected socket with one task that reads all replies.
///
/// Every reply carries the sequence number of the datagram it answers, and the
/// reader hands it to the request waiting for that number. Requests must not
/// read from the socket themselves: they would receive each other's replies.
pub(crate) struct Channel {
    state: Rc<State>,
    /// Cancelled on drop, which releases the socket.
    _reader: JoinHandle<()>,
}

struct State {
    socket: UdpSocket,
    waiting: RefCell<HashMap<u64, Sender<Reply>>>,
    tracker: Rc<RefCell<LossTracker>>,
    keep_bodies: bool,
    /// Latest error that no waiting request was told about.
    error: RefCell<Option<io::Error>>,
    /// The reader stopped; nothing will be received any more.
    closed: Cell<bool>,
    /// For [`Channel::receive_queued`]. The reader has its own.
    buf: RefCell<Vec<u8>>,
}

impl Channel {
    pub fn open(socket: UdpSocket, tracker: Rc<RefCell<LossTracker>>, keep_bodies: bool) -> Self {
        let state = Rc::new(State {
            socket,
            waiting: RefCell::default(),
            tracker,
            keep_bodies,
            error: RefCell::default(),
            closed: Cell::new(false),
            buf: RefCell::default(),
        });
        Self {
            _reader: compio::runtime::spawn(read_replies(state.clone())),
            state,
        }
    }

    pub fn socket(&self) -> &UdpSocket {
        &self.state.socket
    }

    /// Announce interest in the reply to `seq`. Call before sending.
    pub fn expect(&self, seq: u64) -> Expectation {
        let (tx, rx) = oneshot();
        self.state.waiting.borrow_mut().insert(seq, tx);
        Expectation {
            state: self.state.clone(),
            seq,
            reply: rx,
        }
    }

    pub fn is_closed(&self) -> bool {
        self.state.closed.get()
    }

    /// Hand over the replies that are in the socket already.
    ///
    /// The reader only takes some at a time. If this thread was held up, there can be
    /// more, and the requests they are for must not end without them. The receive
    /// operation of the reader may already have taken one more, which only the reader
    /// gets, in the next turn of the event loop.
    pub fn receive_queued(&self) {
        let mut buf = self.state.buf.borrow_mut();
        buf.clear();
        buf.reserve(MAX_DATAGRAM);
        self.state.take_queued(&mut buf, LAST_LOOK);
    }

    #[cfg(test)]
    pub fn close(&self) {
        self.state.closed.set(true);
    }

    /// The target refused datagrams sent earlier, but not the one numbered
    /// `except`.
    pub fn refused(&self, error: &io::Error, except: Option<u64>) {
        self.state.fail_waiting(error, except);
    }

    /// An error caused by datagrams nobody expects a reply to.
    pub fn take_error(&self) -> Option<io::Error> {
        self.state.error.take()
    }
}

/// Interest in one reply, withdrawn on drop.
pub(crate) struct Expectation {
    state: Rc<State>,
    seq: u64,
    reply: Receiver<Reply>,
}

impl Expectation {
    pub async fn reply(&mut self) -> Reply {
        (&mut self.reply)
            .await
            .expect("entries are answered before they are removed")
    }
}

impl Drop for Expectation {
    fn drop(&mut self) {
        self.state.waiting.borrow_mut().remove(&self.seq);
    }
}

impl State {
    /// Handle up to `max` datagrams that are in the socket.
    fn take_queued(&self, buf: &mut Vec<u8>, max: usize) {
        for _ in 0..max {
            match recv_now(&self.socket, buf) {
                Some(Ok(n)) => self.on_datagram(&buf[..n]),
                // The kernel reports it once, so the reader would not see it.
                Some(Err(e)) => return self.on_error(&e),
                None => return,
            }
        }
    }

    fn on_error(&self, error: &io::Error) {
        // Set first: requests woken by the error must not come back.
        if error.kind() != io::ErrorKind::ConnectionRefused {
            self.closed.set(true);
        }
        self.fail_waiting(error, None);
    }

    fn on_datagram(&self, datagram: &[u8]) {
        let Some(seq) = datagram.get(..SEQ_LEN) else {
            tracing::debug!(
                len = datagram.len(),
                "ignoring reply without sequence number"
            );
            return;
        };
        let seq = u64::from_be_bytes(seq.try_into().expect("sliced to this length"));
        let receipt = self.tracker.borrow_mut().on_receive(seq);
        if receipt == Receipt::Unknown {
            tracing::debug!(seq, "ignoring reply with a sequence number never sent");
        }
        if let Some(waiter) = self.waiting.borrow_mut().remove(&seq) {
            // An abandoned request has already been accounted for.
            let body = || Bytes::copy_from_slice(&datagram[SEQ_LEN..]);
            let body = self.keep_bodies.then(body);
            let _ = waiter.send(Reply::Received(datagram.len(), body));
        }
    }

    /// The kernel does not say which datagram an ICMP error answers. It does
    /// say that nothing listens on the target port, so none of the outstanding
    /// ones will be answered.
    fn fail_waiting(&self, error: &io::Error, except: Option<u64>) {
        let mut waiting = self.waiting.take();
        if let Some((seq, waiter)) = except.and_then(|seq| waiting.remove_entry(&seq)) {
            self.waiting.borrow_mut().insert(seq, waiter);
        }
        if waiting.is_empty() {
            self.error.replace(Some(duplicate(error)));
        }
        for (_, waiter) in waiting {
            let _ = waiter.send(Reply::Failed(duplicate(error)));
        }
    }
}

fn duplicate(error: &io::Error) -> io::Error {
    match error.raw_os_error() {
        Some(code) => io::Error::from_raw_os_error(code),
        None => io::Error::new(error.kind(), error.to_string()),
    }
}

async fn read_replies(state: Rc<State>) {
    let mut buf = Vec::with_capacity(MAX_DATAGRAM);
    loop {
        let BufResult(result, returned) = state.socket.recv(buf).await;
        buf = returned;
        match result {
            Ok(n) => {
                state.on_datagram(&buf[..n]);
                // Empty the socket buffer while we are here. One event loop
                // iteration per datagram lets it overflow during bursts, and
                // the drops would be reported as loss on the network.
                state.take_queued(&mut buf, BURST);
            }
            Err(e) => state.on_error(&e),
        }
        if state.closed.get() {
            return;
        }
    }
}

/// Receive a datagram, or an error that an earlier one caused, if there is one.
fn recv_now(socket: &UdpSocket, buf: &mut Vec<u8>) -> Option<io::Result<usize>> {
    // SAFETY: the pointer and capacity describe memory owned by `buf`.
    let n = unsafe {
        libc::recv(
            socket.as_raw_fd(),
            buf.as_mut_ptr().cast(),
            buf.capacity(),
            libc::MSG_DONTWAIT,
        )
    };
    let Ok(n) = usize::try_from(n) else {
        let error = io::Error::last_os_error();
        let is_none = matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
        );
        return (!is_none).then_some(Err(error));
    };
    // SAFETY: the kernel initialised the first `n` bytes.
    unsafe { buf.set_len(n) };
    Some(Ok(n))
}

#[cfg(test)]
mod tests {
    use futures::FutureExt;

    use super::*;

    #[compio::test]
    async fn refusal_spares_the_datagram_that_was_not_refused() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let channel = Channel::open(socket, Rc::default(), false);
        let mut earlier = channel.expect(1);
        let mut current = channel.expect(2);
        let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
        channel.refused(&refused, Some(2));

        assert!(matches!(earlier.reply().await, Reply::Failed(_)));
        channel.state.on_datagram(&2u64.to_be_bytes());
        assert!(matches!(
            current.reply().await,
            Reply::Received(SEQ_LEN, None)
        ));
        assert!(channel.take_error().is_none());
    }

    /// Whoever looks into the socket first, the requests hear about it.
    #[compio::test]
    async fn an_error_in_the_socket_reaches_the_requests() {
        let gone = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.connect(gone.local_addr().unwrap()).unwrap();
        drop(gone);
        let sender = socket.try_clone().unwrap();
        let channel = Channel::open(UdpSocket::from_std(socket).unwrap(), Rc::default(), false);
        let mut expected = channel.expect(1);
        // The reader does not run before the next `await`.
        sender.send(b"ping").unwrap();
        channel.receive_queued();
        let reply = expected.reply().now_or_never();
        assert!(matches!(reply, Some(Reply::Failed(_))));
    }

    #[compio::test]
    async fn all_replies_in_the_socket_are_handed_over() {
        const REPLIES: u64 = 3 * BURST as u64;
        let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = socket.local_addr().unwrap();
        let tracker = Rc::new(RefCell::new(LossTracker::new()));
        let channel = Channel::open(socket, tracker.clone(), false);
        for _ in 0..REPLIES {
            let seq = tracker.borrow_mut().reserve();
            server.send_to(&seq.to_be_bytes(), client).unwrap();
        }
        // The reader does not run before the next `await`.
        channel.receive_queued();
        assert_eq!(tracker.borrow_mut().take_deltas().received, REPLIES);
    }

    /// Left to the event loop one by one, queued replies would come in more
    /// slowly than a busy server sends them.
    #[compio::test]
    async fn queued_replies_are_received_in_one_go() {
        let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = socket.local_addr().unwrap();
        let tracker = Rc::new(RefCell::new(LossTracker::new()));
        let channel = Channel::open(socket, tracker.clone(), false);
        let mut expected: Vec<_> = (0..BURST as u64)
            .map(|_| channel.expect(tracker.borrow_mut().reserve()))
            .collect();
        for e in &expected {
            server.send_to(&e.seq.to_be_bytes(), client).unwrap();
        }
        expected.remove(0).reply().await;
        let received = tracker.borrow_mut().take_deltas().received;
        assert_eq!(received, BURST as u64);
    }
}
