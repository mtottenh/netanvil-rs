//! A pooled TCP connection and what the server at the other end expects.

use std::cell::Cell;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::Once;

use compio::buf::BufResult;
use compio::io::AsyncRead;
use compio::net::TcpStream;
use compio::runtime::JoinHandle;
use netanvil_net::{close_socket, probe, Closing, Key, Reusable, SocketState, StreamReader, Uses};

use crate::spec::TcpTestMode;

/// Everything that is fixed for the lifetime of a connection. A request may
/// only use a connection opened with the same agreement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Agreement {
    pub target: SocketAddr,
    pub mode: TcpTestMode,
    /// The server's output is read and discarded in the background.
    pub drained: bool,
    pub rr_sizes: RrSizes,
    pub latency_us: Option<u32>,
    pub error_rate: Option<u32>,
}

impl Key for Agreement {
    type Target = SocketAddr;

    fn target(&self) -> SocketAddr {
        self.target
    }
}

/// How the server learns the sizes of an RR transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RrSizes {
    /// Not an RR connection.
    NotApplicable,
    /// Once, in the connection header: `(request, response)`.
    Fixed(u16, u32),
    /// With each request.
    PerRequest,
}

/// A connection owned by the pool.
pub(crate) struct TcpConn {
    pub stream: TcpStream,
    pub inbound: Inbound,
    pub uses: Uses,
    /// Opened with TCP Fast Open.
    pub fast_open: bool,
}

/// What happens with data sent by the server.
pub(crate) enum Inbound {
    /// Consumed by the request it answers.
    Replies(StreamReader),
    /// An endless stream; each request consumes a chunk of it.
    Stream(StreamReader),
    /// Discarded by a background task.
    Drained(Drain),
}

impl Reusable for TcpConn {
    fn is_reusable(&self) -> bool {
        match &self.inbound {
            // Data that no request is waiting for would be mistaken for the
            // next reply.
            Inbound::Replies(reader) => {
                let state = probe(&self.stream);
                if state == SocketState::Readable {
                    warn_unrequested();
                }
                reader.buffered().is_empty() && state == SocketState::Quiet
            }
            Inbound::Stream(_) => probe(&self.stream) != SocketState::Dead,
            Inbound::Drained(drain) => !drain.is_closed(),
        }
    }

    fn close(self) -> Option<Closing> {
        // The task of a drain uses the socket as well.
        drop(self.inbound);
        close_socket(self.stream)
    }
}

/// A server that sends more than it was asked for costs a connection per
/// request, which must not go unnoticed. Too late to fail the request the data
/// belongs to.
fn warn_unrequested() {
    static WARNED: Once = Once::new();
    WARNED.call_once(|| {
        tracing::warn!(
            "the server sent data after a complete reply; such connections are replaced. \
             Check that --framing matches its protocol"
        );
    });
}

/// Reads and counts everything the server sends.
///
/// Without it, a server that answers requests nobody reads the answers to
/// would eventually block on its full send buffer, stop reading, and stall the
/// client's writes.
pub(crate) struct Drain {
    progress: Rc<DrainProgress>,
    /// Dropping the handle cancels the task, which holds the second reference
    /// to the socket. Detaching it would keep the socket open for as long as
    /// the server does.
    _task: JoinHandle<()>,
}

#[derive(Default)]
struct DrainProgress {
    unreported: Cell<u64>,
    closed: Cell<bool>,
}

impl Drain {
    pub fn spawn(stream: &TcpStream) -> Self {
        let progress = Rc::new(DrainProgress::default());
        let shared = progress.clone();
        let mut stream = stream.clone();
        let task = compio::runtime::spawn(async move {
            let mut buf = Vec::with_capacity(64 * 1024);
            loop {
                let BufResult(result, returned) = stream.read(buf).await;
                buf = returned;
                match result {
                    Ok(n) if n > 0 => shared.unreported.set(shared.unreported.get() + n as u64),
                    _ => break,
                }
            }
            shared.closed.set(true);
        });
        Self {
            progress,
            _task: task,
        }
    }

    /// Bytes received since the last call.
    pub fn take_received(&self) -> u64 {
        self.progress.unreported.take()
    }

    /// Whether the server closed the connection.
    pub fn is_closed(&self) -> bool {
        self.progress.closed.get()
    }
}
