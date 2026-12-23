//! Clients that show up while a server loop is about to check for shutdown.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

use netanvil_test_servers::TestServer;

const TIMEOUT: Option<Duration> = Some(Duration::from_secs(1));

/// Call `request` at intervals close to the 100 ms after which idle loops look
/// at the shutdown flag, and return how many calls failed.
fn failures(mut request: impl FnMut() -> std::io::Result<()>) -> usize {
    let mut last = Instant::now();
    (0..60)
        .filter(|i| {
            let gap = Duration::from_micros(100_000 + i * 10);
            while last.elapsed() < gap {
                std::hint::spin_loop();
            }
            last = Instant::now();
            request().is_err()
        })
        .count()
}

fn server() -> netanvil_test_servers::TestServerBuilder {
    TestServer::builder().workers(1).pin_cores(false)
}

fn udp_client(target: SocketAddr) -> UdpSocket {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.connect(target).unwrap();
    socket.set_read_timeout(TIMEOUT).unwrap();
    socket
}

#[test]
fn tcp_connections_are_not_dropped() {
    let server = server().tcp(0).build();
    let addr = server.tcp_addr().unwrap();
    let failed = failures(|| {
        let mut stream = TcpStream::connect(addr)?;
        stream.set_read_timeout(TIMEOUT)?;
        stream.write_all(b"ping")?;
        stream.read_exact(&mut [0; 4])
    });
    assert_eq!(failed, 0);
}

#[test]
fn udp_datagrams_are_not_dropped() {
    let server = server().udp(0).build();
    let client = udp_client(server.udp_addr().unwrap());
    let failed = failures(|| {
        client.send(b"ping")?;
        client.recv(&mut [0; 4]).map(|_| ())
    });
    assert_eq!(failed, 0);
}
