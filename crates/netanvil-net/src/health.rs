//! Non-blocking inspection of idle sockets.

use std::os::fd::{AsRawFd, RawFd};

/// What an idle socket has waiting for us.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketState {
    /// Nothing to read, no pending error.
    Quiet,
    /// Unread data, or a datagram.
    Readable,
    /// Closed by the peer, or carrying a pending error.
    Dead,
}

/// Peek at a stream socket without consuming anything or blocking.
///
/// One syscall. It lets a pool notice that the server closed an idle
/// connection before a request is spent on finding out.
pub fn probe(socket: &impl AsRawFd) -> SocketState {
    match peek(socket.as_raw_fd()) {
        Ok(0) => SocketState::Dead,
        Ok(_) => SocketState::Readable,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => SocketState::Quiet,
        Err(_) => SocketState::Dead,
    }
}

/// The same for a UDP socket, where a datagram can be empty and nothing says
/// that the peer is gone.
pub fn probe_datagram(socket: &impl AsRawFd) -> SocketState {
    match peek(socket.as_raw_fd()) {
        Ok(_) => SocketState::Readable,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => SocketState::Quiet,
        Err(_) => SocketState::Dead,
    }
}

fn peek(fd: RawFd) -> std::io::Result<usize> {
    let mut byte = 0u8;
    // SAFETY: `fd` is open for the duration of the call (borrowed from its
    // owner) and the buffer is one valid, writable byte.
    let n = unsafe {
        libc::recv(
            fd,
            (&mut byte as *mut u8).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    usize::try_from(n).map_err(|_| std::io::Error::last_os_error())
}
