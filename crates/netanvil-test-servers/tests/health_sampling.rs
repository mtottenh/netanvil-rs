//! Sampling TCP_INFO must not disturb the connections that are sampled.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use netanvil_test_servers::protocol::{HEADER_MIN, MODE_SOURCE, VERSION_V2};
use netanvil_test_servers::TestServer;

#[test]
fn a_server_that_samples_every_read_answers_every_request() {
    let server = TestServer::builder()
        .tcp(0)
        .workers(1)
        .pin_cores(false)
        .tcp_health_sample_rate(1.0)
        .build();

    for _ in 0..3 {
        let mut client = TcpStream::connect(server.tcp_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        for _ in 0..5 {
            client.write_all(b"ping").unwrap();
            let mut answer = [0; 4];
            client.read_exact(&mut answer).unwrap();
            assert_eq!(&answer, b"ping");
        }
    }

    // A read is sampled before its data is answered.
    assert!(server.worker_snapshots()[0].tcp_rtt_count >= 15);
}

/// Such a server reads nothing after the header, but it sends the most.
#[test]
fn a_connection_that_only_receives_is_sampled() {
    let server = TestServer::builder()
        .tcp(0)
        .workers(1)
        .pin_cores(false)
        .tcp_health_sample_rate(1.0)
        .build();

    let mut client = TcpStream::connect(server.tcp_addr().unwrap()).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut header = vec![VERSION_V2, HEADER_MIN as u8, MODE_SOURCE, 0, 0, 0];
    header.extend_from_slice(&64u32.to_be_bytes());
    client.write_all(&header).unwrap();
    client.read_exact(&mut [0; 64 * 20]).unwrap();

    // The 20th write may not have been sampled yet.
    assert!(server.worker_snapshots()[0].tcp_rtt_count >= 19);
}
