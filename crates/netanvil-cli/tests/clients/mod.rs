//! Those who use the services of the program with another one, such as curl.

use std::time::Duration;

use netanvil_certs::Files;
use reqwest::blocking::Client;
use reqwest::{Certificate, Identity};

/// Somebody with these files, whatever they say.
pub fn https(files: &Files) -> Client {
    let read = |path| std::fs::read(path).unwrap();
    let own = [read(&files.certificate), read(&files.key)].concat();
    Client::builder()
        .no_proxy()
        .add_root_certificate(Certificate::from_pem(&read(&files.trusted)).unwrap())
        .identity(Identity::from_pem(&own).unwrap())
        .tls_info(true)
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap()
}
