//! External signal polling for the distributed leader.
//!
//! Polls an HTTP endpoint on the target server to extract a named metric
//! value (e.g., "load" from `{"load": 82.5}`). Used by the leader to
//! feed server-reported metrics into the PID rate controller.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use netanvil_types::{read_answer, MAX_SIGNAL_BYTES};

/// Polls an HTTP endpoint for an external signal value.
pub struct HttpSignalPoller {
    client: reqwest::Client,
    url: String,
    field: String,
}

impl HttpSignalPoller {
    pub fn new(url: String, field: String, timeout: Duration) -> Self {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            // The same as in a test of a single node.
            .no_proxy()
            // The URL may come from somebody who cannot reach what the leader
            // can. It is all that they get to choose.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client for signal poller");
        Self { url, field, client }
    }

    /// Create from optional config fields. Returns None if not configured.
    pub fn from_config(url: Option<&str>, field: Option<&str>) -> Option<Self> {
        match (url, field) {
            (Some(u), Some(f)) => Some(Self::new(u.into(), f.into(), Duration::from_secs(5))),
            _ => None,
        }
    }

    /// Create an async closure suitable for `coordinator.set_signal_source()`.
    pub fn into_source(
        self,
    ) -> impl FnMut() -> Pin<Box<dyn Future<Output = Vec<(String, f64)>> + Send>> + Send {
        let Self { client, url, field } = self;
        move || {
            let client = client.clone();
            let url = url.clone();
            let field = field.clone();
            Box::pin(async move {
                match poll(&client, &url, &field).await {
                    Ok(value) => vec![(field, value)],
                    Err(e) => {
                        tracing::warn!("cannot get the external signal {field:?}: {e}");
                        Vec::new()
                    }
                }
            })
        }
    }
}

async fn poll(client: &reqwest::Client, url: &str, field: &str) -> Result<f64, String> {
    // The URL can contain a password.
    let error = |e: reqwest::Error| e.without_url().to_string();
    let mut response = client.get(url).send().await.map_err(error)?;
    let status = response.status().as_u16();
    let mut body = Vec::new();
    // What is too long is refused below.
    while body.len() <= MAX_SIGNAL_BYTES {
        let Some(chunk) = response.chunk().await.map_err(error)? else {
            break;
        };
        body.extend_from_slice(&chunk);
    }
    read_answer(status, &body, field)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// Answers every request with this. Also returns how many there were.
    fn server(answer: String) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let _ = stream.read(&mut [0; 4096]);
                count.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        (url, requests)
    }

    fn json(body: &str) -> String {
        format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}")
    }

    fn signals(url: &str) -> Vec<(String, f64)> {
        let mut source =
            HttpSignalPoller::new(url.into(), "load".into(), Duration::from_secs(10)).into_source();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        runtime.unwrap().block_on(source())
    }

    #[test]
    fn a_number_is_taken_from_the_answer() {
        assert_eq!(
            signals(&server(json(r#"{"load": 82.5}"#)).0),
            [("load".to_string(), 82.5)]
        );
        for other in [r#"{"load": "x"}"#, "{}", "load"] {
            assert!(signals(&server(json(other)).0).is_empty());
        }
    }

    #[test]
    fn only_a_successful_answer_has_a_value() {
        let answer = |head: &str, body: &str| format!("HTTP/1.1 {head}\r\n\r\n{body}");
        let load = r#"{"load": 7}"#;
        let chunked = format!("{:x}\r\n{load}\r\n0\r\n\r\n", load.len());
        for (head, body, expected) in [
            ("200 OK\r\nConnection: close", load, true),
            ("200 OK\r\nTransfer-Encoding: chunked", &chunked, true),
            (
                "500 Internal Server Error\r\nConnection: close",
                load,
                false,
            ),
            ("302 Found\r\nLocation: /\r\nConnection: close", load, false),
            ("200 OK\r\nContent-Length: 0", "", false),
            ("200 OK\r\nConnection: close", r#"{"other": 7}"#, false),
        ] {
            let found = signals(&server(answer(head, body)).0);
            assert_eq!(!found.is_empty(), expected, "{head}: {found:?}");
        }
    }

    #[test]
    fn redirects_are_not_followed() {
        let (elsewhere, requests) = server(json(r#"{"load": 1}"#));
        let redirect =
            format!("HTTP/1.1 302 Found\r\nLocation: {elsewhere}\r\nContent-Length: 0\r\n\r\n");
        assert!(signals(&server(redirect).0).is_empty());
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_long_answer_is_not_read() {
        let long = format!("{}{}", " ".repeat(MAX_SIGNAL_BYTES), r#"{"load": 1}"#);
        assert!(signals(&server(json(&long)).0).is_empty());
    }
}
