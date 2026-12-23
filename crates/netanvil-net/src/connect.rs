//! Socket creation.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use compio::driver::op::Connect;
use compio::driver::ToSharedFd;
use compio::net::{TcpStream, UdpSocket};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};

use crate::pool::Closing;

/// Requested UDP socket buffer size. The kernel caps it at `net.core.*mem_max`.
/// Its default holds only a few hundred small datagrams, so a short scheduling
/// hiccup in the client would show up as packet loss on the network.
const UDP_SOCKET_BUFFER: usize = 4 * 1024 * 1024;

/// How client sockets are created.
///
/// None of this waits for anything: sockets are created with plain system calls
/// rather than through io_uring. A request that is cancelled while the kernel
/// creates its socket would never learn the descriptor, so nobody would close
/// it. Like this, the socket has an owner from the start.
#[derive(Debug, Clone, Default)]
pub struct ConnectOptions {
    /// `TCP_NODELAY`. `None` chooses by the kind of traffic: on where requests
    /// wait for replies, since Nagle's algorithm combined with delayed ACKs
    /// adds up to 40 ms that the server did not cause; off for one-way
    /// streams, where a packet per write would only cost throughput.
    pub nodelay: Option<bool>,
    /// `SO_LINGER` for TCP. `Some(Duration::ZERO)` resets connections on
    /// close, which avoids `TIME_WAIT` and so stretches the local port range
    /// in connect-per-request tests. `None` leaves the kernel default.
    pub linger: Option<Duration>,
    /// Local address to send from. `None` lets the kernel choose. Must be of
    /// the same family as the target.
    pub source_addr: Option<IpAddr>,
}

/// Close a socket for [`Reusable::close`](crate::Reusable::close).
///
/// Dropping it is not enough to know that it is closed: an operation on it that
/// was cancelled keeps the file descriptor until the kernel is done with it.
pub fn close_socket<T: 'static>(socket: impl ToSharedFd<T>) -> Option<Closing> {
    let fd = socket.to_shared_fd();
    drop(socket);
    match fd.try_unwrap() {
        Ok(fd) => {
            drop(fd);
            None
        }
        Err(shared) => Some(Box::pin(async { drop(shared.take().await) })),
    }
}

/// Connect a socket made by [`ConnectOptions::tcp_socket`].
///
/// If this is cancelled, the kernel may take a moment to let go of the socket,
/// which [`close_socket`] waits for. A socket that counts towards a limit thus
/// has to be with its [`Lease`](crate::Lease) already.
pub async fn connect(socket: &TcpStream, target: SocketAddr) -> io::Result<()> {
    let op = Connect::new(socket.to_shared_fd(), SockAddr::from(target));
    compio::runtime::submit(op).await.0.map(drop)
}

impl ConnectOptions {
    /// A socket to [`connect`] to `target`, for requests and replies.
    pub fn tcp_socket(&self, target: SocketAddr) -> io::Result<TcpStream> {
        self.tcp_with_nodelay(target, self.nodelay.unwrap_or(true))
    }

    /// A socket to [`connect`] to `target`, for a stream of data that nothing
    /// on this side waits for the effect of.
    pub fn tcp_stream_socket(&self, target: SocketAddr) -> io::Result<TcpStream> {
        self.tcp_with_nodelay(target, self.nodelay.unwrap_or(false))
    }

    fn tcp_with_nodelay(&self, target: SocketAddr, nodelay: bool) -> io::Result<TcpStream> {
        let socket = self.socket(target, Type::STREAM, Protocol::TCP)?;
        socket.set_tcp_nodelay(nodelay)?;
        if self.linger.is_some() {
            socket.set_linger(self.linger)?;
        }
        TcpStream::from_std(socket.into())
    }

    /// A UDP socket connected to `target`.
    ///
    /// A connected socket only receives datagrams from `target`, and reports
    /// ICMP "port unreachable" as an error instead of staying silent.
    pub fn udp_socket(&self, target: SocketAddr) -> io::Result<UdpSocket> {
        let socket = self.socket(target, Type::DGRAM, Protocol::UDP)?;
        socket.set_recv_buffer_size(UDP_SOCKET_BUFFER)?;
        socket.set_send_buffer_size(UDP_SOCKET_BUFFER)?;
        // Only notes the address, so this does not block.
        socket.connect(&target.into())?;
        UdpSocket::from_std(socket.into())
    }

    /// A socket bound to the source address, if there is one.
    fn socket(&self, target: SocketAddr, kind: Type, protocol: Protocol) -> io::Result<Socket> {
        let source = self.bind_addr(target)?;
        let socket = Socket::new(Domain::for_address(target), kind, Some(protocol))?;
        if let Some(source) = source {
            socket.bind(&source.into())?;
        }
        Ok(socket)
    }

    /// Local address to bind. Has to be in the family of `target`: a socket of
    /// one family cannot send to the other. `None` leaves it to the kernel.
    fn bind_addr(&self, target: SocketAddr) -> io::Result<Option<SocketAddr>> {
        match self.source_addr {
            Some(ip) if ip.is_ipv4() != target.is_ipv4() => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("source address {ip} and target {target} are of different families"),
            )),
            source => Ok(source.map(|ip| SocketAddr::new(ip, 0))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[compio::test]
    async fn sockets_are_of_the_family_of_the_target() {
        let opts = ConnectOptions::default();
        let local = |target| opts.udp_socket(addr(target)).unwrap().local_addr().unwrap();
        assert!(local("127.0.0.1:9").is_ipv4());
        // Without IPv6 on this machine, there is nothing to look at.
        if std::net::UdpSocket::bind("[::1]:0").is_ok() {
            assert!(local("[::1]:9").is_ipv6());
        }
    }

    #[test]
    fn source_address_must_match_target_family() {
        let opts = ConnectOptions {
            source_addr: Some("127.0.0.2".parse().unwrap()),
            ..Default::default()
        };
        assert_eq!(
            opts.bind_addr(addr("127.0.0.1:9")).unwrap(),
            Some(addr("127.0.0.2:0"))
        );
        assert!(opts.bind_addr(addr("[::1]:9")).is_err());
    }

    #[compio::test]
    async fn udp_buffers_are_as_large_as_the_system_allows() {
        let allowed = |file: &str| {
            let path = format!("/proc/sys/net/core/{file}");
            let max: usize = std::fs::read_to_string(path)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            // The kernel doubles the size, to make up for its bookkeeping.
            2 * max.min(UDP_SOCKET_BUFFER)
        };
        let socket = ConnectOptions::default()
            .udp_socket(addr("127.0.0.1:9"))
            .unwrap();
        let socket = socket2::SockRef::from(&socket);
        assert_eq!(socket.recv_buffer_size().unwrap(), allowed("rmem_max"));
        assert_eq!(socket.send_buffer_size().unwrap(), allowed("wmem_max"));
    }

    #[compio::test]
    async fn tcp_options_reach_the_socket() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target = listener.local_addr().unwrap();

        let stream = ConnectOptions::default().tcp_socket(target).unwrap();
        assert!(stream.nodelay().unwrap());
        let opts = ConnectOptions::default();
        let stream = opts.tcp_stream_socket(target).unwrap();
        assert!(!stream.nodelay().unwrap());

        let opts = ConnectOptions {
            nodelay: Some(false),
            linger: Some(Duration::ZERO),
            source_addr: Some("127.0.0.2".parse().unwrap()),
        };
        let stream = opts.tcp_socket(target).unwrap();
        connect(&stream, target).await.unwrap();
        assert!(!stream.nodelay().unwrap());
        assert_eq!(stream.local_addr().unwrap().ip().to_string(), "127.0.0.2");
        assert_eq!(
            socket2::SockRef::from(&stream).linger().unwrap(),
            Some(Duration::ZERO)
        );
    }
}
