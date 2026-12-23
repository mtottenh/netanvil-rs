//! External signal polling for the distributed leader.
//!
//! Polls an HTTP endpoint on the target server to extract a named metric
//! value (e.g., "load" from `{"load": 82.5}`). Used by the leader to
//! feed server-reported metrics into the PID rate controller.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

/// Largest accepted answer.
const MAX_SIGNAL_BYTES: usize = 1024 * 1024;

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
    if !response.status().is_success() {
        return Err(format!("HTTP status {}", response.status()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(error)? {
        if body.len() + chunk.len() > MAX_SIGNAL_BYTES {
            return Err(format!(
                "the answer is longer than {MAX_SIGNAL_BYTES} bytes"
            ));
        }
        body.extend_from_slice(&chunk);
    }
    let answer: serde_json::Value =
        serde_json::from_slice(&body).map_err(|_| "the answer is not JSON")?;
    let value = answer.get(field).and_then(|v| v.as_f64());
    value.ok_or_else(|| "the answer has no such number".into())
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
