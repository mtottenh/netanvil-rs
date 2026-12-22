//! Repeated short tests in one process, as an agent runs them, must not pile up
//! file descriptors. This file has a single test, because it looks at those of
//! the whole process.
#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::time::{Duration, Instant};

use netanvil_core::GenericTestBuilder;
use netanvil_runner::{run, Hooks};
use netanvil_types::{
    ConnectionConfig, DnsProtocolConfig, ProtocolConfig, RateConfig, RedisProtocolConfig,
    TcpProtocolConfig, TestConfig, UdpProtocolConfig,
};
use netanvil_udp::{SimpleUdpGenerator, UdpConfig, UdpExecutor, UdpMatching, UdpNoopTransformer};

/// Answers each read or datagram with what came in, or not at all.
fn servers(answers: bool) -> (SocketAddr, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let tcp = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            std::thread::spawn(move || {
                let mut buf = [0; 2048];
                while let Ok(n @ 1..) = stream.read(&mut buf) {
                    if answers && stream.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let udp = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0; 2048];
        loop {
            if let Ok((n, peer)) = socket.recv_from(&mut buf) {
                if answers {
                    // Marks a DNS query as answered.
                    if n > 12 {
                        buf[2] |= 0x80;
                    }
                    let _ = socket.send_to(&buf[..n], peer);
                }
            }
        }
    });
    (tcp, udp)
}

fn config(target: SocketAddr, protocol: ProtocolConfig) -> TestConfig {
    TestConfig {
        targets: vec![target.to_string()],
        duration: Duration::from_millis(200),
        rate: RateConfig::Static { rps: 200.0 },
        num_cores: 2,
        connections: ConnectionConfig {
            request_timeout: Duration::from_secs(30),
            ..Default::default()
        },
        drain_timeout: Some(Duration::from_millis(200)),
        control_interval: Duration::from_secs(1),
        protocol: Some(protocol),
        ..Default::default()
    }
}

/// Numbered datagrams have a background task per target that reads replies.
fn run_sequenced_udp(config: TestConfig, target: SocketAddr) -> netanvil_core::TestResult {
    GenericTestBuilder::new(
        config,
        |_| {
            UdpExecutor::with_config(UdpConfig {
                request_timeout: Duration::from_secs(30),
                matching: UdpMatching::Sequenced,
                ..Default::default()
            })
        },
        Box::new(move |_| {
            Box::new(SimpleUdpGenerator::new(
                vec![target],
                b"ping".to_vec(),
                true,
            ))
        }),
        Box::new(|_| Box::new(UdpNoopTransformer)),
    )
    .run()
    .unwrap()
}

/// What the open file descriptors refer to, such as `socket:[1234]`.
fn open_fds() -> Vec<String> {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| std::fs::read_link(entry.unwrap().path()).ok())
        .map(|target| target.display().to_string())
        .collect()
}

#[test]
fn repeated_tests_leave_no_file_descriptors_open() {
    let tcp = ProtocolConfig::Tcp(TcpProtocolConfig {
        payload: b"ping".to_vec(),
        ..Default::default()
    });
    let udp = ProtocolConfig::Udp(UdpProtocolConfig {
        payload: b"ping".to_vec(),
        expect_response: true,
    });
    let dns = ProtocolConfig::Dns(DnsProtocolConfig {
        domains: vec!["a.example".into()],
        ..Default::default()
    });
    let redis = ProtocolConfig::Redis(RedisProtocolConfig {
        command: "PING".into(),
        ..Default::default()
    });
    for answers in [true, false] {
        let (tcp_addr, udp_addr) = servers(answers);
        let before = open_fds().len();
        for (name, addr, protocol) in [
            ("tcp", tcp_addr, &tcp),
            ("redis", tcp_addr, &redis),
            ("dns", udp_addr, &dns),
            ("udp", udp_addr, &udp),
            ("sequenced udp", udp_addr, &udp),
        ] {
            for _ in 0..3 {
                let config = config(addr, protocol.clone());
                let result = if name == "sequenced udp" {
                    run_sequenced_udp(config, addr)
                } else {
                    run(config, Hooks::default()).unwrap()
                };
                assert_eq!(result.total_errors, 0, "{name}");
                let unanswered = if answers { 0 } else { 40 };
                assert_eq!(result.abandoned_requests, unanswered, "{name}");
                assert_eq!(result.total_requests, 40 - unanswered, "{name}");
            }
            // The server closes its ends when it sees the client's close.
            let deadline = Instant::now() + Duration::from_secs(5);
            while open_fds().len() > before && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let after = open_fds();
            assert!(
                after.len() <= before,
                "{name}, answers: {answers}, left {after:?}"
            );
        }
    }
}
