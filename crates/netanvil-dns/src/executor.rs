//! DNS request executor implementing [`RequestExecutor`].

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::rc::Rc;
use std::time::Duration;

use compio::buf::BufResult;
use compio::io::AsyncWriteExt;
use compio::net::TcpStream;
use netanvil_net::{
    classify_connect, classify_io, close_socket, connect, Attempt, BufferCache, ConnectOptions,
    ExclusiveSocket, Lease, Metered, StreamReader, UdpSockets, Vacancy, DEFAULT_MAX_SOCKETS,
    MAX_DATAGRAM,
};
use netanvil_types::dns_spec::DnsRequestSpec;
use netanvil_types::request::{ClientError, ExecutionError, ExecutionResult, RequestContext};
use netanvil_types::target::Targets;
use netanvil_types::{ConnectionUse, Protocol, RequestExecutor, UdpProtocolConfig};

use crate::counter::{DnsPacketSource, QueryCounter};
use crate::wire::{self, Response, NXDOMAIN};

/// Configuration of a [`DnsExecutor`].
#[derive(Debug, Clone)]
pub struct DnsConfig {
    /// Limit for a whole query, including a retry over TCP.
    pub request_timeout: Duration,
    /// Count NXDOMAIN as an error. Off by default: "this name does not exist"
    /// is a correct answer, and tests with random names expect it.
    pub nxdomain_is_error: bool,
    /// Repeat a query over TCP if the UDP response was truncated, as resolvers
    /// do. Otherwise a truncated response is an error.
    pub tcp_fallback: bool,
    /// Sockets open at once per core, over all targets. 0 = unlimited.
    /// [`netanvil_net::socket_budget`] is what this machine allows.
    pub max_sockets: usize,
    /// How long a query can count on getting its response once there is no room
    /// for others: all sockets are taken, or the limit on requests in flight is
    /// almost reached. Then a query that has waited longer fails with
    /// [`ClientError::GaveUp`] if one sent this much later has been answered.
    pub loss_timeout: Duration,
    /// Local address to send from.
    pub source_addr: Option<IpAddr>,
    /// Put the content of responses into the results. Costs a copy of each.
    pub keep_response_bodies: bool,
}

impl Default for DnsConfig {
    fn default() -> Self {
        Self {
            request_timeout: Protocol::Dns.facts().default_request_timeout,
            nxdomain_is_error: false,
            tcp_fallback: true,
            max_sockets: DEFAULT_MAX_SOCKETS,
            loss_timeout: UdpProtocolConfig::default().loss_timeout,
            source_addr: None,
            keep_response_bodies: false,
        }
    }
}

/// Executes DNS queries over UDP, with TCP for truncated responses.
///
/// Each query has its own connected socket. Like a resolver, it thus uses a
/// different source port every time, which spreads the load over servers that
/// distribute it by port. Their number is limited. A closed server port is reported immediately, and a
/// late response cannot reach a different query.
///
/// # What counts as an error
///
/// A response must answer the query that was sent: same transaction ID, same
/// question, marked as response. A datagram that does not is ignored, as
/// resolvers do: anyone can send one, and the real response may still come. If
/// it does not, the error says why the datagram was not accepted. Over TCP,
/// where only the server can send, it is an error at once.
///
/// The status of the result is the RCODE. Only NOERROR and, unless configured
/// otherwise, NXDOMAIN are successes; SERVFAIL, REFUSED and every other code
/// mean that the server did not answer.
pub struct DnsExecutor {
    config: DnsConfig,
    connect: ConnectOptions,
    sockets: UdpSockets,
    counter: Rc<QueryCounter>,
    receive_buffers: BufferCache,
}

impl DnsExecutor {
    pub fn new() -> Self {
        Self::with_config(DnsConfig::default())
    }

    pub fn with_timeout(timeout: Duration) -> Self {
        Self::with_config(DnsConfig {
            request_timeout: timeout,
            ..Default::default()
        })
    }

    pub fn with_config(config: DnsConfig) -> Self {
        let connect = ConnectOptions {
            source_addr: config.source_addr,
            ..Default::default()
        };
        Self {
            sockets: UdpSockets::new(connect.clone(), config.max_sockets, config.loss_timeout),
            connect,
            counter: Rc::default(),
            // Servers are only asked for up to 4096 bytes, but one that sends more
            // must not have its response cut silently.
            receive_buffers: BufferCache::new(MAX_DATAGRAM),
            config,
        }
    }
}

impl Default for DnsExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl RequestExecutor for DnsExecutor {
    type Spec = DnsRequestSpec;
    type PacketSource = DnsPacketSource;

    fn packet_counter_source(&self) -> Option<DnsPacketSource> {
        Some(DnsPacketSource(self.counter.clone()))
    }

    async fn execute(&self, spec: &DnsRequestSpec, context: &RequestContext) -> ExecutionResult {
        let attempt = Attempt::start();
        attempt
            .run(
                context,
                self.config.request_timeout,
                self.query(spec, &attempt),
            )
            .await
    }

    fn set_in_flight_limit(&self, limit: Option<usize>) {
        self.sockets.reclaimer().set_in_flight_limit(limit);
    }

    fn in_flight_limit_reached(&self) {
        self.sockets.in_flight_limit_reached();
    }

    fn connection_use(&self) -> Option<ConnectionUse> {
        Some(self.sockets.connection_use())
    }

    fn update_targets(&self, targets: &Targets) {
        self.sockets
            .retain(|server| targets.addrs().contains(server));
    }
}

/// A query cannot be repeated over TCP. Unlike one that found nobody to connect
/// to at all, it was sent, and the server is at fault: it has to accept TCP if it
/// truncates responses.
fn no_connection(e: io::Error) -> ExecutionError {
    match classify_connect(e) {
        ExecutionError::Connect(why) => {
            ExecutionError::Protocol(format!("connect for retry over TCP: {why}"))
        }
        // This machine ran out of something, or nothing reacted.
        other => other,
    }
}

/// A TCP connection in the slot of a UDP socket.
struct TcpRetry {
    stream: TcpStream,
    slot: Option<Vacancy<SocketAddr, ExclusiveSocket>>,
}

impl Drop for TcpRetry {
    fn drop(&mut self) {
        // Closed once nothing else refers to it, which is after this.
        let closing = close_socket(self.stream.clone());
        if let Some(slot) = self.slot.take() {
            slot.free_after(closing);
        }
    }
}

impl DnsExecutor {
    async fn query(&self, spec: &DnsRequestSpec, attempt: &Attempt) -> Result<(), ExecutionError> {
        let query = wire::encode_query(spec)?;
        let (mut response, query, slot) = self.over_udp(spec, query, attempt).await?;
        if response.truncated {
            if !self.config.tcp_fallback {
                attempt.status(response.rcode.into());
                return Err(ExecutionError::Protocol("response truncated".into()));
            }
            // The TCP connection takes the place of the UDP socket.
            let slot = slot.close().await;
            self.sockets.serve_waiting();
            response = self.over_tcp(spec, &query, slot, attempt).await?;
        } else {
            drop(slot);
            self.sockets.serve_waiting();
        }

        attempt.status(response.rcode.into());
        match response.rcode {
            0 => Ok(()),
            NXDOMAIN if !self.config.nxdomain_is_error => Ok(()),
            rcode => Err(ExecutionError::Other(format!(
                "DNS response code {rcode} ({})",
                wire::rcode_name(rcode)
            ))),
        }
    }

    async fn over_udp(
        &self,
        spec: &DnsRequestSpec,
        query: Vec<u8>,
        attempt: &Attempt,
    ) -> Result<(Response, Vec<u8>, Lease<SocketAddr, ExclusiveSocket>), ExecutionError> {
        let mut lease = self.sockets.acquire(spec.server, attempt).await?;
        let ExclusiveSocket {
            socket, waiting, ..
        } = lease.conn();
        let BufResult(result, query) = socket.send(query).await;
        attempt.wrote(result.map_err(|e| classify_io("send", e))? as u64);
        attempt.sent();
        let sent = self.counter.sent(attempt);
        let mut give_up = self.sockets.reclaimer().sent(waiting);

        let mut buf = self.receive_buffers.take();
        loop {
            let received = match give_up.unless(pin!(socket.recv(buf)), || {}).await {
                Ok(received) => received,
                Err(after) => {
                    sent.given_up();
                    return Err(ClientError::GaveUp { after }.into());
                }
            };
            let BufResult(result, returned) = received;
            buf = returned;
            let len = match result {
                Ok(len) => len,
                Err(e) => {
                    sent.lost();
                    return Err(classify_io("receive", e));
                }
            };
            match wire::check_response(&query, &buf[..len]) {
                Ok(response) => {
                    sent.answered();
                    give_up.answered();
                    attempt.first_byte();
                    attempt.received(len as u64);
                    // A truncated one is not the response.
                    if self.config.keep_response_bodies && !response.truncated {
                        attempt.body(buf[..len].to_vec());
                    }
                    self.receive_buffers.give(buf);
                    return Ok((response, query, lease));
                }
                Err(e) => attempt.ignored(e.to_string()),
            }
        }
    }

    async fn over_tcp(
        &self,
        spec: &DnsRequestSpec,
        query: &[u8],
        slot: Vacancy<SocketAddr, ExclusiveSocket>,
        attempt: &Attempt,
    ) -> Result<Response, ExecutionError> {
        let connecting = netanvil_clock::now();
        attempt.wait().may_send(connecting)?;
        let mut retry = TcpRetry {
            stream: self
                .connect
                .tcp_socket(spec.server)
                .map_err(no_connection)?,
            slot: Some(slot),
        };
        let stream = &mut retry.stream;
        connect(stream, spec.server).await.map_err(no_connection)?;
        attempt.connected(netanvil_clock::since(connecting));
        attempt.wait().may_send(netanvil_clock::now())?;

        // Names are limited to 255 bytes, so queries are far below 64 KiB.
        let mut message = (query.len() as u16).to_be_bytes().to_vec();
        message.extend_from_slice(query);
        let mut stream = Metered::new(&*stream, Some(attempt));
        let BufResult(result, _) = stream.write_all(message).await;
        result.map_err(|e| classify_io("write", e))?;
        attempt.sent();

        let mut reader = StreamReader::new();
        let response = async {
            let prefix = reader.take(&mut stream, 2).await?;
            let len = u16::from_be_bytes([prefix[0], prefix[1]]);
            reader.take(&mut stream, len.into()).await
        };
        let response = response.await.map_err(|e| classify_io("read", e))?;
        let checked = wire::check_response(query, &response)?;
        if self.config.keep_response_bodies {
            attempt.body(response);
        }
        Ok(checked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_retry_that_this_machine_has_no_port_for_is_not_an_error_of_the_server() {
        let outcome = |errno| no_connection(io::Error::from_raw_os_error(errno));
        for errno in [libc::EADDRNOTAVAIL, libc::EMFILE] {
            let error = outcome(errno);
            assert!(matches!(error, ExecutionError::Client(_)), "{error:?}");
        }
        assert!(outcome(libc::ETIMEDOUT).is_timeout());
        // It counts as sent.
        let refused = outcome(libc::ECONNREFUSED);
        assert!(
            matches!(refused, ExecutionError::Protocol(_)),
            "{refused:?}"
        );
    }
}
