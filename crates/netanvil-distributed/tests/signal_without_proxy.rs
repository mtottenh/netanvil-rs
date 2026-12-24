//! In a file of its own, because it changes the environment of the process.

use std::io::{Read, Write};
use std::net::TcpListener;

use netanvil_distributed::HttpSignalPoller;
use netanvil_types::MetricsSource;

/// Like the poller of a single node, which knows nothing about proxies.
#[test]
fn the_metrics_endpoint_is_asked_without_a_proxy() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = stream.read(&mut [0; 4096]);
            let _ = stream.write_all(b"HTTP/1.0 200 OK\r\n\r\n{\"load\": 7}");
        }
    });
    for name in ["no_proxy", "NO_PROXY"] {
        std::env::remove_var(name);
    }
    for name in ["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"] {
        // Nobody listens there.
        std::env::set_var(name, "http://127.0.0.1:1");
    }
    let poller = HttpSignalPoller::new(MetricsSource {
        url,
        field: "load".into(),
    });
    let mut source = poller.into_source();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    assert_eq!(runtime.block_on(source()), [("load".to_string(), 7.0)]);
}
