//! Socket creation.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use compio::net::{SocketOpts, TcpStream, UdpSocket};

/// Requested UDP socket buffer size. The kernel caps it at `net.core.*mem_max`.
/// Its default holds only a few hundred small datagrams, so a short scheduling
/// hiccup in the client would show up as packet loss on the network.
const UDP_SOCKET_BUFFER: usize = 4 * 1024 * 1024;

/// How many sockets each core may reasonably hold open: half of the file
/// descriptors this process may use, spread over the cores. The other half is
/// left to connections of other kinds, files, and the control plane.
pub fn socket_budget() -> usize {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the pointer is to a valid, writable struct.
    let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
    let descriptors = if rc == 0 { limit.rlim_cur } else { 1024 };
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    // The upper bound is about local ports, of which there are 28k by default.
    (usize::try_from(descriptors).unwrap_or(usize::MAX) / 2 / cores).clamp(64, 4096)
}

/// How client sockets are created.
#[derive(Debug, Clone)]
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

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            nodelay: None,
            linger: None,
            source_addr: None,
        }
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
        let mut opts = SocketOpts::new().nodelay(nodelay);
        if let Some(linger) = self.linger {
            opts = opts.linger(linger);
        }
        match self.source_addr {
            Some(_) => {
                TcpStream::bind_and_connect_with_options(self.bind_addr(target)?, target, &opts)
                    .await
            }
            None => TcpStream::connect_with_options(target, &opts).await,
        }
    }

    /// Open a UDP socket connected to `target`.
    ///
    /// A connected socket only receives datagrams from `target`, and reports
    /// ICMP "port unreachable" as an error instead of staying silent.
    pub async fn connect_udp(&self, target: SocketAddr) -> io::Result<UdpSocket> {
        let opts = SocketOpts::new()
            .recv_buffer_size(UDP_SOCKET_BUFFER)
            .send_buffer_size(UDP_SOCKET_BUFFER);
        let socket = UdpSocket::bind_with_options(self.bind_addr(target)?, &opts).await?;
        socket.connect(target).await?;
        Ok(socket)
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
        };
        let stream = opts.connect_tcp(target).await.unwrap();
        assert!(!stream.nodelay().unwrap());
        assert_eq!(stream.local_addr().unwrap().ip().to_string(), "127.0.0.2");
        assert_eq!(
            socket2::SockRef::from(&stream).linger().unwrap(),
            Some(Duration::ZERO)
        );
    }
}
