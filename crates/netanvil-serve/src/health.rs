//! A port without certificates, for those who can restart a service.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::limits::{Connections, Limits};
use crate::server::hang_up;

/// Tells everybody whether a restart of the service would help, and nothing else:
/// Kubernetes and load balancers have no certificate. The answer to `GET /health`
/// is `ok`, or `failed` with status 503. To all else it is an empty 404.
///
/// It does not know the [`Routes`](crate::Routes) of the service, so none of them
/// can end up here.
pub struct HealthPort(std::net::TcpListener);

/// The documentation gives all of these limits, and is tested with them.
impl HealthPort {
    pub const MAX_CONNECTIONS: usize = 16;

    /// How long somebody may take to ask and to get the answer.
    pub const TIMEOUT: Duration = Duration::from_secs(2);

    /// Longest head of a request.
    pub const MAX_HEAD_BYTES: u64 = 4096;

    /// Everybody who can reach the address can use this.
    pub fn bind(address: SocketAddr) -> io::Result<Self> {
        let listener = std::net::TcpListener::bind(address)?;
        listener.set_nonblocking(true)?;
        Ok(Self(listener))
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }

    /// Answer requests. Has to be called in the tokio runtime of the service, so that
    /// there is no answer if that hangs. Only returns if it cannot start.
    pub async fn serve(
        self,
        is_healthy: impl Fn() -> bool + Send + Sync + 'static,
    ) -> io::Result<()> {
        let listener = TcpListener::from_std(self.0)?;
        let is_healthy = Arc::new(is_healthy);
        // These do not count towards those of the service.
        let connections = Connections::default();
        let limits = Limits {
            unproven_connections: Self::MAX_CONNECTIONS,
            ..Limits::default()
        };
        loop {
            let (stream, client) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(e) => {
                    tracing::warn!("cannot accept a connection to the health port: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let slot = connections.admit(client.ip(), &limits);
            let is_healthy = is_healthy.clone();
            tokio::spawn(async move {
                let answered = answer(stream, &*is_healthy);
                tokio::select! {
                    _ = tokio::time::timeout(Self::TIMEOUT, answered) => {}
                    _ = slot.lost() => {}
                }
            });
            // Those that had to make room are closed by their own tasks.
            tokio::task::yield_now().await;
        }
    }
}

/// Answer one request. Only its first line counts.
async fn answer(mut stream: TcpStream, is_healthy: impl Fn() -> bool) -> io::Result<()> {
    let mut lines = BufReader::new((&mut stream).take(HealthPort::MAX_HEAD_BYTES));
    let mut request = Vec::new();
    lines.read_until(b'\n', &mut request).await?;
    let mut line = Vec::new();
    while !matches!(line[..], [b'\n'] | [b'\r', b'\n']) {
        line.clear();
        if lines.read_until(b'\n', &mut line).await? == 0 {
            // It is too long, or the client has gone.
            return Ok(());
        }
    }
    let is_known = matches!(
        request.trim_ascii_end(),
        b"GET /health HTTP/1.1" | b"GET /health HTTP/1.0"
    );
    let (status, body) = match is_known.then(is_healthy) {
        Some(true) => ("200 OK", "ok"),
        Some(false) => ("503 Service Unavailable", "failed"),
        None => ("404 Not Found", ""),
    };
    let answer = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(answer.as_bytes()).await?;
    hang_up(stream).await
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    /// What a health port does with these bytes from a client that then waits.
    async fn ask(addr: SocketAddr, request: &[u8]) -> io::Result<String> {
        let mut stream = TcpStream::connect(addr).await?;
        stream.write_all(request).await?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await?;
        Ok(answer)
    }

    async fn get(addr: SocketAddr) -> String {
        ask(addr, b"GET /health HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap()
    }

    fn start(is_healthy: impl Fn() -> bool + Send + Sync + 'static) -> SocketAddr {
        let port = HealthPort::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = port.local_addr().unwrap();
        tokio::spawn(port.serve(is_healthy));
        addr
    }

    const HEALTHY: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
    const NOTHING: &str =
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    #[tokio::test]
    async fn it_says_whether_the_service_is_healthy() {
        let state = Arc::new(AtomicBool::new(true));
        let now = state.clone();
        let addr = start(move || now.load(Ordering::Relaxed));
        assert_eq!(get(addr).await, HEALTHY);
        state.store(false, Ordering::Relaxed);
        assert_eq!(
            get(addr).await,
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 6\r\nConnection: close\r\n\r\n\
             failed"
        );
        state.store(true, Ordering::Relaxed);
        // As HAProxy asks.
        assert_eq!(
            ask(addr, b"GET /health HTTP/1.0\r\n\r\n").await.unwrap(),
            HEALTHY
        );
    }

    #[tokio::test]
    async fn it_says_nothing_else() {
        let addr = start(|| true);
        for request in [
            "GET / HTTP/1.1",
            "GET /healthz HTTP/1.1",
            "GET /health/ HTTP/1.1",
            "GET /health?verbose HTTP/1.1",
            "GET //health HTTP/1.1",
            "GET http://x/health HTTP/1.1",
            "get /health HTTP/1.1",
            "HEAD /health HTTP/1.1",
            "POST /health HTTP/1.1",
            "OPTIONS * HTTP/1.1",
            "GET /health HTTP/2.0",
            "GET /health",
            " GET /health HTTP/1.1",
            "",
            "\u{16}\u{3}\u{1}",
        ] {
            let request = format!("{request}\r\nHost: x\r\n\r\n");
            let answer = ask(addr, request.as_bytes()).await.unwrap();
            assert_eq!(answer, NOTHING, "{request:?}");
        }
    }

    /// Nobody can make it keep much, or for long.
    #[tokio::test]
    async fn whoever_sends_too_much_or_too_little_is_left() {
        let addr = start(|| true);
        let with_head = |bytes: usize| {
            let request = "GET /health HTTP/1.1\r\nX: ";
            let rest = "x".repeat(bytes - request.len() - 4);
            format!("{request}{rest}\r\n\r\n")
        };
        let longest = with_head(4096);
        assert_eq!(ask(addr, longest.as_bytes()).await.unwrap(), HEALTHY);
        // What was not read may turn the end into a reset.
        let longer = with_head(4097);
        let answer = ask(addr, longer.as_bytes()).await;
        assert!(!answer.is_ok_and(|answer| !answer.is_empty()));
        // A body is not looked at, however long it is.
        let mut request = b"GET /health HTTP/1.1\r\nContent-Length: 100000\r\n\r\n".to_vec();
        request.resize(100_000, b'x');
        assert_eq!(ask(addr, &request).await.unwrap(), HEALTHY);
    }

    /// This clock only moves when nothing else happens.
    #[tokio::test(start_paused = true)]
    async fn nobody_can_take_longer_than_two_seconds() {
        let addr = start(|| true);
        for unfinished in ["", "GET /health HTTP/1.1", "GET /health HTTP/1.1\r\n"] {
            let started = tokio::time::Instant::now();
            let answer = ask(addr, unfinished.as_bytes()).await.unwrap();
            assert_eq!(answer, "", "{unfinished:?}");
            assert_eq!(started.elapsed().as_secs(), 2, "{unfinished:?}");
        }
    }

    #[tokio::test]
    async fn idle_connections_keep_nobody_out() {
        let addr = start(|| true);
        let mut idle = Vec::new();
        for _ in 0..100 {
            idle.push(TcpStream::connect(addr).await.unwrap());
            assert_eq!(get(addr).await, HEALTHY);
        }
        let is_open = |stream: TcpStream| {
            let end = std::io::Read::read(&mut stream.into_std().unwrap(), &mut [0]);
            end.is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock)
        };
        let open = idle.into_iter().map(is_open).filter(|open| *open).count();
        assert!(open <= 16, "{open}");
    }
}
