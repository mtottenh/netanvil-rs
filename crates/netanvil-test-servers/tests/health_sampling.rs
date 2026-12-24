//! Sampling TCP_INFO must not disturb the connections that are sampled.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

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
