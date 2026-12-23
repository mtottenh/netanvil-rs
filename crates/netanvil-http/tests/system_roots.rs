//! Loading the system's trusted roots takes tens of milliseconds, so it must
//! not happen again for every connection.
//!
//! In a binary of its own because it changes the environment.

mod common;

use common::*;
use netanvil_http::{HttpConfig, HttpExecutorFactory};
use netanvil_types::ExecutionError;

#[test]
fn trusted_roots_are_read_once_when_the_test_is_prepared() {
    let certs = Certs::new();
    let server = hello_server(Some(certs.server(&["http/1.1"])));
    let dir = tempfile::tempdir().unwrap();
    let roots = dir.path().join("roots.pem");
    std::fs::write(&roots, &certs.ca).unwrap();
    std::env::remove_var("SSL_CERT_DIR");
    std::env::set_var("SSL_CERT_FILE", &roots);

    let factory = HttpExecutorFactory::new(HttpConfig::default());
    factory.require_tls().unwrap();
    std::fs::remove_file(&roots).unwrap();
    for _core in 0..2 {
        block_on(async {
            let executor = factory.executor(None);
            for _ in 0..3 {
                let spec = with_header(get(server.url("https")), "connection", "close");
                assert_ok(&send(&executor, spec).await);
            }
        });
    }
    assert_eq!(server.accepted(), 6);

    // Without roots, plain HTTP works and HTTPS says why it does not.
    let factory = HttpExecutorFactory::new(HttpConfig::default());
    assert!(factory.require_tls().is_err());
    let plain = hello_server(None);
    block_on(async {
        let executor = factory.executor(None);
        assert_ok(&send(&executor, get(plain.url("http"))).await);
        let result = send(&executor, get(server.url("https"))).await;
        assert!(matches!(result.error, Some(ExecutionError::Tls(_))));
    });
}
