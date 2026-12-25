//! TCP Fast Open (RFC 7413): the first data of a connection leaves together with
//! the SYN, which saves a round trip.
//!
//! With `TCP_FASTOPEN_CONNECT`, connecting returns at once if the kernel has a
//! cookie of the server, and the SYN waits for the first write. Nothing else has
//! to know about it, whether that is HTTP, a TLS handshake or a command to
//! Redis. Without a cookie, the kernel connects as usual and asks for one.
//!
//! The price is that it is only known later whether the server is there at all:
//! that the kernel has taken the data says nothing. So this is not for requests
//! that do not wait for a reply.

use std::io;
use std::mem::offset_of;
use std::os::fd::AsRawFd;

use compio::buf::BufResult;
use netanvil_types::{ExecutionError, FastOpen};
use socket2::Socket;

/// `tcpi_options`: the server acknowledged the data in the SYN.
const TCPI_OPT_SYN_DATA: u8 = 0x20;

/// Let the first write open the connection.
pub(crate) fn enable(socket: &Socket) -> io::Result<()> {
    let on: libc::c_int = 1;
    // SAFETY: the pointer is to an integer of the given size.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_FASTOPEN_CONNECT,
            std::ptr::from_ref(&on).cast(),
            size_of_val(&on) as libc::socklen_t,
        )
    };
    if result == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    let why = format!("TCP Fast Open: {e}; it has to be on in net.ipv4.tcp_fastopen");
    Err(io::Error::new(e.kind(), why))
}

/// `TCP_INFO`, as far as it is of interest here.
struct Info([u8; size_of::<libc::tcp_info>()]);

impl Info {
    /// Of `socket`. All 0 where the kernel says nothing.
    fn of(socket: &impl AsRawFd) -> io::Result<Self> {
        let mut info = [0; size_of::<libc::tcp_info>()];
        let mut len = size_of_val(&info) as libc::socklen_t;
        // SAFETY: the kernel writes at most `len` bytes to `info`, which has as
        // many.
        let result = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_INFO,
                info.as_mut_ptr().cast(),
                &mut len,
            )
        };
        match result {
            0 => Ok(Self(info)),
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn fast_open(&self) -> FastOpen {
        if self.0[offset_of!(libc::tcp_info, tcpi_options)] & TCPI_OPT_SYN_DATA != 0 {
            return FastOpen::Accepted;
        }
        // `tcpi_fastopen_client_fail`, which `libc` does not have: two bits
        // behind the one for `tcpi_delivery_rate_app_limited`.
        match self.0[offset_of!(libc::tcp_info, tcpi_rto) - 1] >> 1 & 3 {
            // TFO_DATA_NOT_ACKED
            2 => FastOpen::Ignored,
            // TFO_SYN_RETRANSMITTED
            3 => FastOpen::Lost,
            // TFO_COOKIE_UNAVAILABLE, or nothing was tried
            _ => FastOpen::NoCookie,
        }
    }

    /// The SYN counts as a byte.
    fn bytes_acked(&self) -> u64 {
        let at = offset_of!(libc::tcp_info, tcpi_bytes_acked);
        u64::from_ne_bytes(self.0[at..at + 8].try_into().expect("8 bytes"))
    }
}

/// What came of the data in the SYN of `socket`, which was opened with
/// [`ConnectOptions::fast_open`](crate::ConnectOptions::fast_open). To be asked
/// once something has arrived; the answer does not change after that.
pub fn fast_open_outcome(socket: &impl AsRawFd) -> Option<FastOpen> {
    Info::of(socket).ok().map(|info| info.fast_open())
}

/// Whether a connection that failed had never been accepted by the server.
pub fn was_never_open(socket: &impl AsRawFd) -> bool {
    Info::of(socket).is_ok_and(|info| info.bytes_acked() == 0)
}

/// The meaning of `error`, with which the first request on a connection failed
/// that was opened with
/// [`ConnectOptions::fast_open`](crate::ConnectOptions::fast_open).
///
/// If the connection was refused, that is found out by whoever uses it. It must
/// not look as if the server had given up on a request.
pub fn classify_fast_open(socket: &impl AsRawFd, error: ExecutionError) -> ExecutionError {
    match error {
        ExecutionError::Protocol(why) if was_never_open(socket) => ExecutionError::Connect(why),
        other => other,
    }
}

/// Write with `write`, which may have to be done twice if it is the first on a
/// connection: the kernel had a cookie when connecting, but has lost it since.
/// It has then begun to connect as usual, and taken nothing of `data`.
pub async fn write_opening<T>(
    data: T,
    mut write: impl AsyncFnMut(T) -> BufResult<(), T>,
) -> BufResult<(), T> {
    let BufResult(result, data) = write(data).await;
    match result {
        Err(e) if e.raw_os_error() == Some(libc::EINPROGRESS) => write(data).await,
        result => BufResult(result, data),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(set: impl FnOnce(&mut [u8])) -> Info {
        let mut info = Info([0; size_of::<libc::tcp_info>()]);
        set(&mut info.0);
        info
    }

    /// The numbers are those of `struct tcp_info` in linux/tcp.h.
    #[test]
    fn the_kernel_tells_what_came_of_it() {
        for (options, byte_7, expected) in [
            (0x27, 0, FastOpen::Accepted),
            (0x07, 1 << 1, FastOpen::NoCookie),
            (0x07, 2 << 1 | 1, FastOpen::Ignored),
            (0x07, 3 << 1, FastOpen::Lost),
            (0x07, 1, FastOpen::NoCookie),
        ] {
            let info = info(|bytes| {
                bytes[5] = options;
                bytes[7] = byte_7;
            });
            assert_eq!(info.fast_open(), expected);
        }
        assert_eq!(info(|bytes| bytes[120] = 3).bytes_acked(), 3);
    }

    #[test]
    fn only_a_server_that_accepted_can_break_its_promise() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let broken = || ExecutionError::Protocol("read: broken".into());
        let open = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let error = classify_fast_open(&open, broken());
        assert!(matches!(error, ExecutionError::Protocol(_)));

        let never_open = Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        let error = classify_fast_open(&never_open, broken());
        assert!(matches!(error, ExecutionError::Connect(why) if why == "read: broken"));
        // It may be there, only slow.
        let error = classify_fast_open(&never_open, ExecutionError::Timeout);
        assert!(error.is_timeout());
    }
}
