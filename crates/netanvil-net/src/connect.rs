//! Socket creation.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use compio::driver::op::Connect;
use compio::driver::ToSharedFd;
use compio::net::{TcpStream, UdpSocket};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};

use crate::fast_open;
use crate::local_ports::{self, Ports};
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
    connect_from(local_ports::choices(socket, target), socket, target).await
}

/// Try these local ports first, and all others only if they are taken.
async fn connect_from(
    choices: Option<[Ports; 4]>,
    socket: &TcpStream,
    target: SocketAddr,
) -> io::Result<()> {
    let attempt = || async {
        let op = Connect::new(socket.to_shared_fd(), SockAddr::from(target));
        compio::runtime::submit(op).await.0.map(drop)
    };
    if let Some(choices) = choices {
        for ports in choices {
            // If this fails, the kernel chooses from all ports, as it would have.
            let _ = local_ports::allow(socket, Some(ports));
            match attempt().await {
                Err(e) if e.kind() == io::ErrorKind::AddrNotAvailable => {}
                result => return result,
            }
        }
        let _ = local_ports::allow(socket, None);
    }
    attempt().await
}

impl ConnectOptions {
    /// A socket to [`connect`] to `target`, for requests and replies.
    ///
    /// It always has `TCP_NODELAY`. With Nagle's algorithm, the end of a request
    /// could wait up to 40 ms for the server to acknowledge the part before it.
    /// That would be measured as latency that the server did not cause.
    pub fn tcp_socket(&self, target: SocketAddr) -> io::Result<TcpStream> {
        let socket = self.tcp_with_nodelay(target, true)?;
        if self.fast_open {
            fast_open::enable(&socket)?;
        }
        TcpStream::from_std(socket.into())
    }

    /// A socket to [`connect`] to `target`, for a stream of data that nothing
    /// on this side waits for the effect of. Without `TCP_NODELAY`, as a packet
    /// per write would only cost throughput.
    pub fn tcp_stream_socket(&self, target: SocketAddr) -> io::Result<TcpStream> {
        let socket = self.tcp_with_nodelay(target, false)?;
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
    use netanvil_types::{ClientError, ExecutionError};

    use super::*;
    use crate::error::classify_connect;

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
        let port = taken.local_addr().unwrap().port();
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
        if let Err(e) = local_ports::allow(&socket, Some(port..=port)) {
            eprintln!("needs Linux 6.3: {e}");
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

    /// A socket for a connection to `listener`, the port of which is taken.
    /// `None` before Linux 6.3.
    fn socket_to(listener: &std::net::TcpListener) -> Option<(TcpStream, SocketAddr)> {
        let target = listener.local_addr().unwrap();
        let socket = ConnectOptions::default().tcp_socket(target).unwrap();
        match local_ports::allowed(&socket) {
            Ok(ports) => assert_eq!(ports, None),
            Err(e) => {
                eprintln!("needs Linux 6.3: {e}");
                return None;
            }
        }
        Some((socket, target))
    }

    #[compio::test]
    async fn the_kernel_does_not_search_all_ports() {
        for ip in ["127.0.0.1", "::1"] {
            // Without IPv6 on this machine, there is nothing to connect to.
            let Ok(listener) = std::net::TcpListener::bind((ip, 0)) else {
                continue;
            };
            let Some((socket, target)) = socket_to(&listener) else {
                return;
            };
            connect(&socket, target).await.unwrap();
            let ports = local_ports::allowed(&socket).unwrap();
            let port = socket.local_addr().unwrap().port();
            assert!(
                ports
                    .as_ref()
                    .is_some_and(|ports| ports.len() <= 64 && ports.contains(&port)),
                "{port} of {ports:?}"
            );
        }
    }

    #[compio::test]
    async fn any_other_port_will_do_if_these_are_taken() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let Some((socket, target)) = socket_to(&listener) else {
            return;
        };
        let taken = [(); 4].map(|()| target.port()..=target.port());
        connect_from(Some(taken), &socket, target).await.unwrap();
        assert_eq!(local_ports::allowed(&socket).unwrap(), None);
    }

    #[compio::test]
    async fn only_a_lack_of_ports_is_a_reason_to_try_others() {
        // This one does not listen, but nobody else can get its port.
        let server = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        server.bind(&addr("127.0.0.1:0").into()).unwrap();
        let server = std::net::TcpListener::from(server);
        let Some((socket, target)) = socket_to(&server) else {
            return;
        };
        let choices = [1, 2, 3, 4].map(|first| first..=u16::MAX);
        let result = connect_from(Some(choices), &socket, target).await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ConnectionRefused);
        // Those of the first attempt.
        assert_eq!(local_ports::allowed(&socket).unwrap(), Some(1..=u16::MAX));
    }

    #[compio::test]
    async fn the_choice_of_somebody_else_stays() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let Some((socket, target)) = socket_to(&listener) else {
            return;
        };
        let taken = Some(target.port()..=target.port());
        local_ports::allow(&socket, taken.clone()).unwrap();
        let error = classify_connect(connect(&socket, target).await.unwrap_err());
        assert!(
            matches!(
                error,
                ExecutionError::Client(ClientError::PortsExhausted(_))
            ),
            "{error:?}"
        );
        assert_eq!(local_ports::allowed(&socket).unwrap(), taken);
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
            source_addr: Some("127.0.0.2".parse().unwrap()),
            max_segment: Some(700),
            fast_open: false,
        };
        let stream = opts.tcp_socket(target).unwrap();
        connect(&stream, target).await.unwrap();
        assert_eq!(stream.local_addr().unwrap().ip().to_string(), "127.0.0.2");
        // The server learned of it. A few bytes of each segment go to options.
        let (accepted, _) = listener.accept().unwrap();
        let mss = socket2::SockRef::from(&accepted).tcp_mss().unwrap();
        assert!((600..=700).contains(&mss), "{mss}");
    }
}
