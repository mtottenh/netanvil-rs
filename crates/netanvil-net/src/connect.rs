//! Socket creation.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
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

/// How client sockets are created. All of them are created here.
///
/// They come from plain system calls and not from compio, which would have
/// io_uring create them. In between, nobody owns the new descriptor: if the
/// request is given up before it learns of the result, it stays open for good.
/// `socket()` takes microseconds and never waits for anything.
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
    /// `TCP_MAXSEG`, the largest segment to agree to. `None` leaves it to the
    /// kernel.
    pub max_segment: Option<u32>,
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

impl ConnectOptions {
    /// Open a TCP connection to `target` for requests and replies.
    pub async fn connect_tcp(&self, target: SocketAddr) -> io::Result<TcpStream> {
        self.connect_with_nodelay(target, self.nodelay.unwrap_or(true))
            .await
    }

    /// Open a TCP connection to `target` for a stream of data that nothing on
    /// this side waits for the effect of.
    pub async fn connect_tcp_stream(&self, target: SocketAddr) -> io::Result<TcpStream> {
        self.connect_with_nodelay(target, self.nodelay.unwrap_or(false))
            .await
    }

    async fn connect_with_nodelay(
        &self,
        target: SocketAddr,
        nodelay: bool,
    ) -> io::Result<TcpStream> {
        let socket = Socket::new(
            Domain::for_address(target),
            Type::STREAM,
            Some(Protocol::TCP),
        )?;
        socket.set_tcp_nodelay(nodelay)?;
        if self.linger.is_some() {
            socket.set_linger(self.linger)?;
        }
        if let Some(max_segment) = self.max_segment {
            // Before connecting, as the server is told then.
            socket.set_tcp_mss(max_segment)?;
        }
        if self.source_addr.is_some() {
            socket.bind(&self.bind_addr(target)?.into())?;
        }
        let stream = TcpStream::from_std(socket.into())?;
        // The operation shares the ownership of the socket. If it is given up,
        // the socket is closed once the kernel is done with it.
        let connect = Connect::new(stream.to_shared_fd(), SockAddr::from(target));
        compio::runtime::submit(connect).await.0?;
        Ok(stream)
    }

    /// Open a UDP socket connected to `target`. This never waits.
    ///
    /// A connected socket only receives datagrams from `target`, and reports
    /// ICMP "port unreachable" as an error instead of staying silent.
    pub fn connect_udp(&self, target: SocketAddr) -> io::Result<UdpSocket> {
        let socket = Socket::new(
            Domain::for_address(target),
            Type::DGRAM,
            Some(Protocol::UDP),
        )?;
        socket.set_recv_buffer_size(UDP_SOCKET_BUFFER)?;
        socket.set_send_buffer_size(UDP_SOCKET_BUFFER)?;
        socket.bind(&self.bind_addr(target)?.into())?;
        socket.connect(&target.into())?;
        UdpSocket::from_std(socket.into())
    }

    /// Local address to bind, always in the family of `target`: a socket of
    /// one family cannot send to the other.
    fn bind_addr(&self, target: SocketAddr) -> io::Result<SocketAddr> {
        let ip = match self.source_addr {
            Some(ip) if ip.is_ipv4() == target.is_ipv4() => ip,
            Some(ip) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("source address {ip} and target {target} are of different families"),
                ))
            }
            None if target.is_ipv4() => Ipv4Addr::UNSPECIFIED.into(),
            None => Ipv6Addr::UNSPECIFIED.into(),
        };
        Ok(SocketAddr::new(ip, 0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn bind_address_follows_target_family() {
        let opts = ConnectOptions::default();
        assert_eq!(
            opts.bind_addr(addr("10.0.0.1:9")).unwrap(),
            addr("0.0.0.0:0")
        );
        assert_eq!(
            opts.bind_addr(addr("[2001:db8::1]:9")).unwrap(),
            addr("[::]:0")
        );
    }

    #[test]
    fn source_address_must_match_target_family() {
        let opts = ConnectOptions {
            source_addr: Some("127.0.0.2".parse().unwrap()),
            ..Default::default()
        };
        assert_eq!(
            opts.bind_addr(addr("127.0.0.1:9")).unwrap(),
            addr("127.0.0.2:0")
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
            .connect_udp(addr("127.0.0.1:9"))
            .unwrap();
        let socket = socket2::SockRef::from(&socket);
        assert_eq!(socket.recv_buffer_size().unwrap(), allowed("rmem_max"));
        assert_eq!(socket.send_buffer_size().unwrap(), allowed("wmem_max"));
    }

    #[compio::test]
    async fn tcp_options_reach_the_socket() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target = listener.local_addr().unwrap();

        let stream = ConnectOptions::default().connect_tcp(target).await.unwrap();
        assert!(stream.nodelay().unwrap());
        let opts = ConnectOptions::default();
        let stream = opts.connect_tcp_stream(target).await.unwrap();
        assert!(!stream.nodelay().unwrap());

        let opts = ConnectOptions {
            nodelay: Some(false),
            linger: Some(Duration::ZERO),
            source_addr: Some("127.0.0.2".parse().unwrap()),
            max_segment: Some(700),
        };
        let stream = opts.connect_tcp(target).await.unwrap();
        assert!(!stream.nodelay().unwrap());
        assert_eq!(stream.local_addr().unwrap().ip().to_string(), "127.0.0.2");
        assert_eq!(
            socket2::SockRef::from(&stream).linger().unwrap(),
            Some(Duration::ZERO)
        );
        // The server learned of it. A few bytes of each segment go to options.
        let mss = |stream| socket2::SockRef::from(stream).tcp_mss().unwrap();
        drop(listener.accept().unwrap());
        drop(listener.accept().unwrap());
        let (accepted, _) = listener.accept().unwrap();
        assert!((600..=700).contains(&mss(&accepted)), "{}", mss(&accepted));
    }
}
