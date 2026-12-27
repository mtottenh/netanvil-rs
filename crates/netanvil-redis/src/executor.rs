//! Redis request executor implementing [`RequestExecutor`].

use std::collections::HashSet;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use compio::buf::BufResult;
use compio::io::AsyncRead;
use compio::net::TcpStream;
use netanvil_net::{
    classify_connect, classify_fast_open, classify_io, close_socket, connect, fast_open_outcome,
    probe, Attempt, BufferCache, Checkout, Closing, ConnectOptions, Lease, Message, Metered, Pool,
    PoolConfig, Reusable, ReusePolicy, SocketState, StreamReader, Uses, Vacancy,
};
use netanvil_types::redis_spec::RedisRequestSpec;
use netanvil_types::request::{ExecutionError, ExecutionResult, RequestContext};
use netanvil_types::target::Targets;
use netanvil_types::{ConnectionPolicy, ConnectionUse, Protocol, RequestExecutor, Secret};

use crate::resp::{self, RespValue};

/// Initial capacity of the buffers commands are encoded in.
const WRITE_BUFFER: usize = 1024;

/// Configuration of a [`RedisExecutor`].
#[derive(Debug, Clone)]
pub struct RedisConfig {
    /// Limit for a whole request, including the wait for a free connection.
    pub request_timeout: Duration,
    /// Sent with AUTH on new connections.
    pub password: Option<Secret>,
    /// Database to SELECT on new connections.
    pub db: Option<u16>,
    /// Connections open at once per core and target. 0 = unlimited.
    pub max_connections: usize,
    /// Connections open at once per core over all targets. 0 = unlimited.
    pub max_total_connections: usize,
    /// Close connections that were idle for longer than this.
    pub idle_timeout: Option<Duration>,
    /// Every new connection costs a handshake, AUTH and SELECT.
    pub policy: ConnectionPolicy,
    /// Larger replies are an error.
    pub max_response_bytes: usize,
    pub connect: ConnectOptions,
    /// Put replies into the results, as they are on the wire. Costs a copy of
    /// each.
    pub keep_response_bodies: bool,
}

impl Default for RedisConfig {
    fn default() -> Self {
        Self {
            request_timeout: Protocol::Redis.facts().default_request_timeout,
            password: None,
            db: None,
            max_connections: 0,
            max_total_connections: 0,
            idle_timeout: None,
            policy: ConnectionPolicy::KeepAlive,
            max_response_bytes: 64 * 1024 * 1024,
            connect: ConnectOptions::default(),
            keep_response_bodies: false,
        }
    }
}

/// Redis executor with per-core connection pooling.
///
/// Each I/O worker core owns one instance, `Rc`-shared between the request
/// tasks of that core. Requests beyond the connection limit wait for a
/// connection; the wait is part of their latency.
///
/// # Status
///
/// - 0: success
/// - 1: null reply, e.g. the key does not exist
/// - 2: the reply is an error or contains one, as after a failed command in a
///   transaction. The result carries it as an error as well.
pub struct RedisExecutor {
    config: RedisConfig,
    pool: Pool<SocketAddr, Conn>,
    reuse: ReusePolicy,
    write_buffers: BufferCache,
}

struct Conn {
    stream: TcpStream,
    replies: Replies,
    uses: Uses,
    /// Ready for commands. Otherwise the request that gets it has to log in first.
    is_set_up: bool,
}

/// The replies arriving on a connection.
#[derive(Default)]
struct Replies {
    reader: StreamReader,
    /// Size of the last one. The next is probably as large, and takes only one
    /// read if there is room for it from the start.
    last_len: usize,
}

impl Replies {
    /// Read the next one. `arrived` is called with its first byte, and `raw`
    /// gets to see it as it is on the wire.
    async fn next<S: AsyncRead>(
        &mut self,
        stream: &mut S,
        max_bytes: usize,
        arrived: impl FnOnce(),
        raw: impl FnMut(&[u8]),
    ) -> io::Result<RespValue> {
        if self.reader.buffered().is_empty() {
            self.reader.fill(stream, self.last_len).await?;
        }
        arrived();
        let (reply, len) = resp::read_outcome(stream, &mut self.reader, max_bytes, raw).await?;
        self.last_len = len;
        Ok(reply)
    }
}

impl Reusable for Conn {
    fn is_reusable(&self) -> bool {
        self.replies.reader.buffered().is_empty() && probe(&self.stream) == SocketState::Quiet
    }

    fn close(self) -> Option<Closing> {
        close_socket(self.stream)
    }
}

impl RedisExecutor {
    pub fn new(timeout: Duration) -> Self {
        Self::with_auth(timeout, None, None)
    }

    pub fn with_auth(timeout: Duration, password: Option<Secret>, db: Option<u16>) -> Self {
        Self::with_config(RedisConfig {
            request_timeout: timeout,
            password,
            db,
            ..Default::default()
        })
    }

    pub fn with_config(config: RedisConfig) -> Self {
        Self {
            pool: Pool::new(PoolConfig {
                max_connections: config.max_connections,
                max_total: config.max_total_connections,
                idle_timeout: config.idle_timeout,
            }),
            reuse: ReusePolicy::new(config.policy.clone()),
            write_buffers: BufferCache::new(WRITE_BUFFER),
            config,
        }
    }
}

impl RequestExecutor for RedisExecutor {
    type Spec = RedisRequestSpec;
    type PacketSource = netanvil_types::NoopPacketSource;

    async fn execute(&self, spec: &RedisRequestSpec, context: &RequestContext) -> ExecutionResult {
        let attempt = Attempt::start();
        attempt
            .run(
                context,
                self.config.request_timeout,
                self.request(spec, &attempt),
            )
            .await
    }

    fn connection_use(&self) -> Option<ConnectionUse> {
        Some(self.pool.connection_use())
    }

    fn update_targets(&self, targets: &Targets) {
        let current: HashSet<_> = targets.addrs().iter().collect();
        self.pool.retire(|target| current.contains(target));
    }
}

impl RedisExecutor {
    async fn request(
        &self,
        spec: &RedisRequestSpec,
        attempt: &Attempt,
    ) -> Result<(), ExecutionError> {
        let mut lease = self.checkout(spec.target, attempt).await?;
        let conn = lease.conn();
        let fast_open = self.config.connect.fast_open && conn.uses.completed == 0;
        let reply = self
            .exchange(conn, &spec.command, &spec.args, Some(attempt))
            .await;
        let reply = match reply {
            Err(e) if fast_open => return Err(classify_fast_open(&conn.stream, e)),
            reply => reply?,
        };
        if fast_open {
            attempt.fast_open(fast_open_outcome(&conn.stream));
        }
        // The reply was read completely, so the connection can be used again
        // even if it is an error.
        if self.reuse.completed(&mut lease.conn().uses) {
            lease.release();
        } else {
            drop(lease);
        }

        if let Some(message) = reply.first_error() {
            attempt.status(2);
            return Err(ExecutionError::Other(without_quotes(message)));
        }
        attempt.status(reply.is_null().into());
        Ok(())
    }

    /// Get a connection that is ready for commands.
    async fn checkout(
        &self,
        target: SocketAddr,
        attempt: &Attempt,
    ) -> Result<Lease<SocketAddr, Conn>, ExecutionError> {
        let mut lease = match self.pool.acquire_for(&target, attempt).await? {
            Checkout::Reused(lease) => lease,
            Checkout::Vacant(vacancy) => self.open(target, vacancy, attempt).await?,
        };
        if lease.conn().is_set_up {
            return Ok(lease);
        }
        let may_be_reused = self.reuse.allows_reuse();
        let password = self.config.password.as_ref();
        let password = password.map(|p| ("AUTH", p.reveal().to_owned()));
        let db = self.config.db.map(|db| ("SELECT", db.to_string()));
        for (command, arg) in [password, db].into_iter().flatten() {
            lease = lease.in_time(attempt, may_be_reused)?;
            self.set_up(lease.conn(), command, arg).await?;
        }
        lease.conn().is_set_up = true;
        lease.in_time(attempt, may_be_reused)
    }

    /// Open a connection, on which nothing was sent yet.
    async fn open(
        &self,
        target: SocketAddr,
        vacancy: Vacancy<SocketAddr, Conn>,
        attempt: &Attempt,
    ) -> Result<Lease<SocketAddr, Conn>, ExecutionError> {
        let connecting = netanvil_clock::now();
        let stream = self.config.connect.tcp_socket(target);
        let mut lease = vacancy.fill(Conn {
            stream: stream.map_err(classify_connect)?,
            replies: Replies::default(),
            uses: self.reuse.start(),
            is_set_up: false,
        });
        connect(&lease.conn().stream, target)
            .await
            .map_err(classify_connect)?;
        attempt.connected(netanvil_clock::since(connecting));
        Ok(lease)
    }

    /// Run a command that prepares a new connection. The request itself was
    /// not sent if this fails, so every failure is one to connect, except when
    /// the server did not react.
    async fn set_up(
        &self,
        conn: &mut Conn,
        command: &str,
        arg: impl Into<Bytes>,
    ) -> Result<(), ExecutionError> {
        let failed = |why: String| ExecutionError::Connect(format!("{command}: {why}"));
        let reply = self
            .exchange(conn, command, &[arg.into()], None)
            .await
            .map_err(|e| match e.is_timeout() {
                true => e,
                false => failed(e.to_string()),
            })?;
        match reply.first_error() {
            Some(message) => Err(failed(without_quotes(message))),
            None => Ok(()),
        }
    }

    /// Send a command and read its reply, reporting progress to `attempt`.
    async fn exchange(
        &self,
        conn: &mut Conn,
        command: &str,
        args: &[Bytes],
        attempt: Option<&Attempt>,
    ) -> Result<RespValue, ExecutionError> {
        let mut message = Message::new(self.write_buffers.take());
        resp::append_command(&mut message, command, args);
        let mut stream = Metered::new(&conn.stream, attempt);
        let BufResult(result, buf) = message.write_to(&mut stream).await;
        self.write_buffers.give(buf);
        result.map_err(|e| classify_io("write", e))?;
        if let Some(attempt) = attempt {
            attempt.sent();
        }

        let max = self.config.max_response_bytes;
        let arrived = || {
            if let Some(attempt) = attempt {
                attempt.first_byte();
            }
        };
        // Not for commands that nobody asked for.
        let keeps = attempt.filter(|_| self.config.keep_response_bodies);
        let mut body = keeps.map(|attempt| (attempt, Vec::new()));
        let raw = |part: &[u8]| {
            if let Some((_, body)) = &mut body {
                body.extend_from_slice(part);
            }
        };
        let reply = conn.replies.next(&mut stream, max, arrived, raw).await;
        let reply = reply.map_err(|e| classify_io("read", e))?;
        if let Some((attempt, body)) = body {
            attempt.body(body);
        }
        Ok(reply)
    }
}

/// An error of the server without what it quotes. That can be any argument of the
/// command, and the message ends up in logs and results.
fn without_quotes(message: &str) -> String {
    let is_quote = |c| matches!(c, '\'' | '`' | '"');
    let mut before = None;
    let start = message.char_indices().find(|&(_, c)| {
        // Not that of "can't".
        let after_letter = before.replace(c).is_some_and(char::is_alphanumeric);
        is_quote(c) && !after_letter
    });
    let Some((start, _)) = start else {
        return message.to_owned();
    };
    // An argument can contain quotes, too. So only what follows the last one is safe.
    let end = match message.rfind(is_quote) {
        Some(end) if end > start => &message[end + 1..],
        _ => "",
    };
    format!("{}'…'{end}", &message[..start])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_do_not_repeat_the_arguments_of_a_command() {
        for (message, expected) in [
            ("ERR syntax error", "ERR syntax error"),
            ("ERR can't do that", "ERR can't do that"),
            (
                "ERR unknown command 'FOO', with args beginning with: 'it's' 'x' ",
                "ERR unknown command '…' ",
            ),
            (
                "ERR unknown command `FOO`, sorry",
                "ERR unknown command '…', sorry",
            ),
            ("ERR no such user 'x", "ERR no such user '…'"),
            ("'x'", "'…'"),
        ] {
            assert_eq!(without_quotes(message), expected);
        }
    }
    use compio::buf::{IoBufMut, IoVectoredBufMut};

    /// Everything the server sent has already arrived.
    struct Arrived {
        data: &'static [u8],
        reads: usize,
    }

    impl AsyncRead for Arrived {
        async fn read<B: IoBufMut>(&mut self, buf: B) -> BufResult<usize, B> {
            self.reads += 1;
            self.data.read(buf).await
        }

        async fn read_vectored<V: IoVectoredBufMut>(&mut self, _: V) -> BufResult<usize, V> {
            unreachable!()
        }
    }

    #[compio::test]
    async fn replies_of_the_same_size_take_one_read_each() {
        let len = 30_000;
        let reply = format!("${len}\r\n{}\r\n", "x".repeat(len));
        let mut replies = Replies::default();
        for expected in [2, 1, 1] {
            let mut stream = Arrived {
                data: reply.clone().leak().as_bytes(),
                reads: 0,
            };
            let mut arrived = 0;
            let next = replies.next(&mut stream, 1 << 20, || arrived += 1, |_| ());
            let value = next.await.unwrap();
            assert_eq!(value, RespValue::BulkString(Some(vec![])));
            assert_eq!((replies.last_len, arrived), (reply.len(), 1));
            assert_eq!(stream.reads, expected);
        }
    }
}
