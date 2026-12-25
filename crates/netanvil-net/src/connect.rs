//! Socket creation.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use compio::driver::op::Connect;
use compio::driver::ToSharedFd;
use compio::net::{TcpStream, UdpSocket};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};

use crate::fast_open;
use crate::pool::Closing;

/// Requested UDP socket buffer size. The kernel caps it at `net.core.*mem_max`.
/// Its default holds only a few hundred small datagrams, so a short scheduling
/// hiccup in the client would show up as packet loss on the network.
const UDP_SOCKET_BUFFER: usize = 4 * 1024 * 1024;

/// How client sockets are created, for all protocols.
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
    /// `TCP_MAXSEG`, the largest segment to agree to. `None` leaves it to the
    /// kernel.
    pub max_segment: Option<u32>,
    /// Open connections for requests and replies with TCP Fast Open. Others are
    /// opened as usual: without a reply, nobody would learn that the server
    /// refused.
    ///
    /// Whoever uses such a connection has to know what
    /// [`classify_fast_open`](crate::classify_fast_open) and
    /// [`write_opening`](crate::write_opening) are for.
    pub fast_open: bool,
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
        let socket = self.tcp_with_nodelay(target, self.nodelay.unwrap_or(true))?;
        if self.fast_open {
            fast_open::enable(&socket)?;
        }
        TcpStream::from_std(socket.into())
    }

    /// A socket to [`connect`] to `target`, for a stream of data that nothing
    /// on this side waits for the effect of.
    pub fn tcp_stream_socket(&self, target: SocketAddr) -> io::Result<TcpStream> {
        let socket = self.tcp_with_nodelay(target, self.nodelay.unwrap_or(false))?;
        TcpStream::from_std(socket.into())
    }

    fn tcp_with_nodelay(&self, target: SocketAddr, nodelay: bool) -> io::Result<Socket> {
        let source = self.source_for(target)?;
        let socket = Socket::new(
            Domain::for_address(target),
            Type::STREAM,
            Some(Protocol::TCP),
        )?;
        // Without a source address, leave the port to `connect`. It can use the
        // same one for connections to several targets.
        if let Some(source) = source {
            socket.bind(&SocketAddr::new(source, 0).into())?;
        }
        socket.set_tcp_nodelay(nodelay)?;
        if self.linger.is_some() {
            socket.set_linger(self.linger)?;
        }
        if let Some(max_segment) = self.max_segment {
            // Before connecting, as the server is told then.
            socket.set_tcp_mss(max_segment)?;
        }
        Ok(socket)
    }

    /// A UDP socket connected to `target`.
    ///
    /// A connected socket only receives datagrams from `target`, and reports
    /// ICMP "port unreachable" as an error instead of staying silent.
    pub fn udp_socket(&self, target: SocketAddr) -> io::Result<UdpSocket> {
        let source = self.source_for(target)?;
        let socket = Socket::new(
            Domain::for_address(target),
            Type::DGRAM,
            Some(Protocol::UDP),
        )?;
        socket.set_recv_buffer_size(UDP_SOCKET_BUFFER)?;
        socket.set_send_buffer_size(UDP_SOCKET_BUFFER)?;
        connect_udp(&socket, source, target)?;
        UdpSocket::from_std(socket.into())
    }

    /// The configured source address. Has to be in the family of `target`: a
    /// socket of one family cannot send to the other.
    fn source_for(&self, target: SocketAddr) -> io::Result<Option<IpAddr>> {
        match self.source_addr {
            Some(ip) if ip.is_ipv4() != target.is_ipv4() => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("source address {ip} and target {target} are of different families"),
            )),
            source => Ok(source),
        }
    }
}

/// Choose a local port and note the address of the target. Neither blocks.
fn connect_udp(socket: &Socket, source: Option<IpAddr>, target: SocketAddr) -> io::Result<()> {
    let any = match target {
        SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    // Connecting would choose a port as well. But if none is free, it fails with
    // "Resource temporarily unavailable", which can mean anything.
    socket.bind(&SocketAddr::new(source.unwrap_or(any), 0).into())?;
    socket.connect(&target.into())
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;

    use netanvil_types::{ClientError, ExecutionError};

    use super::*;
    use crate::error::classify_connect;

    /// Not in `libc` yet.
    const IP_LOCAL_PORT_RANGE: libc::c_int = 51;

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

    #[compio::test]
    async fn source_address_must_match_target_family() {
        let opts = ConnectOptions {
            source_addr: Some("127.0.0.2".parse().unwrap()),
            ..Default::default()
        };
        let local = opts.udp_socket(addr("127.0.0.1:9")).unwrap().local_addr();
        assert_eq!(local.unwrap().ip().to_string(), "127.0.0.2");
        for error in [
            opts.udp_socket(addr("[::1]:9")).err(),
            opts.tcp_socket(addr("[::1]:9")).err(),
        ] {
            assert_eq!(error.unwrap().kind(), io::ErrorKind::InvalidInput);
        }
    }

    /// The kernel can be told which ports to choose from for a socket. Here it
    /// is only one, and that is taken.
    #[test]
    fn a_lack_of_ports_is_told_from_other_errors() {
        let taken = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        let port = u32::from(taken.local_addr().unwrap().port());
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
        let ports = port << 16 | port;
        // SAFETY: the pointer is to an integer of the given size.
        let result = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                IP_LOCAL_PORT_RANGE,
                std::ptr::from_ref(&ports).cast(),
                size_of_val(&ports) as libc::socklen_t,
            )
        };
        if result != 0 {
            eprintln!("needs Linux 6.3: {}", io::Error::last_os_error());
            return;
        }
        let error = connect_udp(&socket, None, addr("127.0.0.1:9")).unwrap_err();
        let error = classify_connect(error);
        assert!(
            matches!(
                error,
                ExecutionError::Client(ClientError::PortsExhausted(_))
            ),
            "{error:?}"
        );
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
            max_segment: Some(700),
            fast_open: false,
        };
        let stream = opts.tcp_socket(target).unwrap();
        connect(&stream, target).await.unwrap();
        assert!(!stream.nodelay().unwrap());
        assert_eq!(stream.local_addr().unwrap().ip().to_string(), "127.0.0.2");
        assert_eq!(
            socket2::SockRef::from(&stream).linger().unwrap(),
            Some(Duration::ZERO)
        );
        // The server learned of it. A few bytes of each segment go to options.
        let (accepted, _) = listener.accept().unwrap();
        let mss = socket2::SockRef::from(&accepted).tcp_mss().unwrap();
        assert!((600..=700).contains(&mss), "{mss}");
    }
}
