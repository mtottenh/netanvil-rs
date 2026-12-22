//! Socket creation.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use compio::net::{SocketOpts, TcpStream, UdpSocket};

/// Requested UDP socket buffer size. The kernel caps it at `net.core.*mem_max`.
/// Its default holds only a few hundred small datagrams, so a short scheduling
/// hiccup in the client would show up as packet loss on the network.
const UDP_SOCKET_BUFFER: usize = 4 * 1024 * 1024;

/// How client sockets are created.
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// Set `TCP_NODELAY`. On by default: Nagle's algorithm combined with
    /// delayed ACKs adds up to 40 ms that the server did not cause.
    pub nodelay: bool,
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
            nodelay: true,
            linger: None,
            source_addr: None,
        }
    }
}

impl ConnectOptions {
    /// Open a TCP connection to `target`.
    pub async fn connect_tcp(&self, target: SocketAddr) -> io::Result<TcpStream> {
        let mut opts = SocketOpts::new().nodelay(self.nodelay);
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

        let opts = ConnectOptions {
            nodelay: false,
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
