//! How a client gets its connections to a service, which can have more of them than it has
//! time for.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::http::Uri;
use hyper::rt::{Read, ReadBufCursor, Write};
use hyper_util::client::legacy::connect::{Connected, Connection, HttpConnector};
use hyper_util::rt::TokioIo;
use rustls::pki_types::{InvalidDnsNameError, ServerName};
use rustls::{ClientConfig, ClientConnection};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::{interval, timeout, MissedTickBehavior};
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tower::{Service, ServiceExt};

type BoxError = Box<dyn Error + Send + Sync>;

/// Opens connections to services: for each one that somebody needs, the first of several that
/// is open. A service to which more strangers connect than it has time for serves a new one at
/// once or hardly ever, and closes some of the others after a while. So this opens another one
/// after each [`Self::PAUSE`], and leaves those before it alone, as it can also be the way that
/// is long. It closes them when one is open.
///
/// As a [`tower::Service`], it does so for an HTTP client. Then a request only goes out over a
/// connection that is open, and never twice because one was lost.
#[derive(Clone)]
pub struct Connector {
    tcp: HttpConnector,
    tls: TlsConnector,
    patience: Duration,
    more: Arc<Semaphore>,
}

impl Connector {
    /// RFC 8305 recommends this one between the addresses of a host.
    pub const PAUSE: Duration = Duration::from_millis(250);

    /// How many connections it opens at the same time besides one for each that somebody needs,
    /// also if there are thousands of services that do not answer.
    pub const MORE: usize = 32;

    /// How long it goes on, for whoever can wait that long.
    pub const PATIENCE: Duration = Duration::from_secs(10);

    /// `config` has the certificate of the client, and decides whom it believes.
    pub fn new(config: Arc<ClientConfig>, patience: Duration) -> Self {
        const LOOK_AFTER: Duration = Duration::from_secs(15);
        let mut tcp = HttpConnector::new();
        // That is only what is below TLS.
        tcp.enforce_http(false);
        tcp.set_nodelay(true);
        // The other side can be gone without a word.
        tcp.set_keepalive(Some(LOOK_AFTER));
        tcp.set_keepalive_interval(Some(LOOK_AFTER));
        tcp.set_keepalive_retries(Some(3));
        #[cfg(target_os = "linux")]
        tcp.set_tcp_user_timeout(Some(2 * LOOK_AFTER));
        Self {
            tcp,
            tls: config.into(),
            patience,
            more: Semaphore::new(Self::MORE).into(),
        }
    }

    /// The same with another certificate. The limit is for both together.
    pub fn with(&self, config: Arc<ClientConfig>) -> Self {
        Self {
            tls: config.into(),
            ..self.clone()
        }
    }

    /// A connection to the host and port in this URL. It is open when the other side has shown
    /// a certificate that the client believes.
    pub async fn open(&self, to: &Uri) -> Result<Open, NotOpen> {
        let name = name_in(to).map_err(|e| NotOpen::Failed(e.into()))?;
        let connect = || {
            let (tcp, tls) = (self.tcp.clone(), self.tls.clone());
            let (to, name) = (to.clone(), name.clone());
            async move {
                let stream = tcp.oneshot(to).await?.into_inner();
                Ok(Open(TokioIo::new(tls.connect(name, stream).await?)))
            }
        };
        first_open(self.patience, &self.more, connect).await
    }
}

/// Whose certificate the other side has to show.
fn name_in(url: &Uri) -> Result<ServerName<'static>, InvalidDnsNameError> {
    // An address of IPv6 has brackets there.
    let host = url.host().unwrap_or_default().trim_matches(['[', ']']);
    host.to_owned().try_into()
}

/// Why there is no connection.
#[derive(Debug)]
pub enum NotOpen {
    /// Nobody has answered.
    Silent(Silence),
    /// The other side has closed all connections that it has not ignored.
    Closed(BoxError),
    /// It would be the same with another one.
    Failed(BoxError),
}

async fn first_open<T, F>(
    patience: Duration,
    more: &Arc<Semaphore>,
    connect: impl Fn() -> F,
) -> Result<T, NotOpen>
where
    T: Send + 'static,
    F: Future<Output = Result<T, BoxError>> + Send + 'static,
{
    let mut closed = None;
    let first = async {
        let mut pause = interval(Connector::PAUSE);
        // Not several at once if this program was held up.
        pause.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut attempts = JoinSet::<Result<T, BoxError>>::new();
        loop {
            tokio::select! {
                biased;
                Some(attempt) = attempts.join_next() => {
                    match attempt.expect("an attempt does not panic") {
                        Err(e) if is_closed(&*e) => closed = Some(e),
                        // There can be no more of them, but the others may still open.
                        Err(e) if !attempts.is_empty() && has_no_file(&*e) => {}
                        ended => return ended,
                    }
                }
                _ = pause.tick() => {
                    // One is always possible.
                    let place = (!attempts.is_empty()).then(|| more.clone().try_acquire_owned());
                    let Ok(place) = place.transpose() else {
                        continue;
                    };
                    let connect = connect();
                    attempts.spawn(async move {
                        let _until_the_end = place;
                        connect.await
                    });
                }
            }
        }
    };
    match timeout(patience, first).await {
        Ok(ended) => ended.map_err(NotOpen::Failed),
        Err(_) => Err(closed.map_or(NotOpen::Silent(Silence(patience)), NotOpen::Closed)),
    }
}

/// Whether an error only means that the other side has closed a connection, without a reason.
pub fn is_closed(error: &(dyn Error + 'static)) -> bool {
    use io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, UnexpectedEof};
    let closed = [
        BrokenPipe,
        ConnectionAborted,
        ConnectionReset,
        UnexpectedEof,
    ];
    causes(error).any(|e: &io::Error| closed.contains(&e.kind()))
}

/// Whether this program or this machine has no more files, of which a connection is one.
fn has_no_file(error: &(dyn Error + 'static)) -> bool {
    let limits = [Some(libc::EMFILE), Some(libc::ENFILE)];
    causes(error).any(|e: &io::Error| limits.contains(&e.raw_os_error()))
}

/// Those of an error and its causes that have this type.
pub fn causes<'a, T: Error + 'static>(
    error: &'a (dyn Error + 'static),
) -> impl Iterator<Item = &'a T> {
    let all = std::iter::successors(Some(error), |&error| {
        // One of these does not say that what is in it is its cause.
        match error.downcast_ref().and_then(io::Error::get_ref) {
            Some(inside) => Some(inside),
            None => error.source(),
        }
    });
    all.filter_map(|error| error.downcast_ref())
}

/// What has gone wrong in the end. The errors around it only say what somebody wanted to do.
pub fn last_cause(error: &(dyn Error + 'static)) -> String {
    let causes = std::iter::successors(Some(error), |&error| error.source());
    causes.last().map_or(String::new(), ToString::to_string)
}

/// The other side has said nothing for this long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Silence(pub Duration);

impl fmt::Display for Silence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "it says nothing for {} s", self.0.as_secs_f64())
    }
}

impl Error for Silence {}

impl Service<Uri> for Connector {
    type Response = Open;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Open, BoxError>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, to: Uri) -> Self::Future {
        let this = self.clone();
        Box::pin(async move {
            this.open(&to).await.map_err(|why| match why {
                NotOpen::Silent(silence) => silence.into(),
                NotOpen::Closed(why) | NotOpen::Failed(why) => why,
            })
        })
    }
}

/// A connection that is open.
pub struct Open(TokioIo<TlsStream<TcpStream>>);

/// The certificate that a service has shown on the connection of an answer, as DER. The answer
/// has it among its extensions, so that a client can see who has answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownCertificate(pub Vec<u8>);

impl ShownCertificate {
    pub(crate) fn on(tls: &ClientConnection) -> Option<Self> {
        Some(Self(tls.peer_certificates()?.first()?.to_vec()))
    }
}

impl Open {
    pub fn tls(&self) -> &ClientConnection {
        self.0.inner().get_ref().1
    }
}

impl Connection for Open {
    fn connected(&self) -> Connected {
        // HTTP 1.1, which is all that these services speak.
        let connected = Connected::new();
        match ShownCertificate::on(self.tls()) {
            Some(shown) => connected.extra(shown),
            None => connected,
        }
    }
}

impl Read for Open {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        room: ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(context, room)
    }
}

impl Write for Open {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(context, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(context)
    }

    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        parts: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write_vectored(context, parts)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::time::{advance, sleep, Instant};

    use super::*;

    /// What becomes of a connection, and after how many milliseconds.
    #[derive(Clone, Copy)]
    enum Fate {
        Open(u64),
        Closed(u64),
        /// Nobody listens there.
        Refused(u64),
        /// This program has too many open files.
        Unable,
        Silent,
    }

    /// The number of the first connection that was open, after how long, and when each of them
    /// has begun. None of the others may be left then.
    async fn attempts(fate: impl Fn(usize) -> Fate) -> (Result<usize, NotOpen>, u128, Vec<u128>) {
        let begun = Instant::now();
        let begins = RefCell::new(Vec::new());
        let left = Arc::new(());
        let connect = || {
            let i = begins.borrow().len();
            begins.borrow_mut().push(begun.elapsed().as_millis());
            let error = |kind: io::ErrorKind| Err(io::Error::from(kind).into());
            let (after, end) = match fate(i) {
                Fate::Open(after) => (after, Ok(i)),
                Fate::Closed(after) => (after, error(io::ErrorKind::ConnectionReset)),
                Fate::Refused(after) => (after, error(io::ErrorKind::ConnectionRefused)),
                Fate::Unable => (0, Err(io::Error::from_raw_os_error(libc::EMFILE).into())),
                Fate::Silent => (u64::MAX, Ok(i)),
            };
            let is_left = left.clone();
            async move {
                let _is_left = is_left;
                sleep(Duration::from_millis(after)).await;
                end
            }
        };
        let more = Semaphore::new(Connector::MORE).into();
        let first = first_open(Connector::PATIENCE, &more, connect).await;
        let after = begun.elapsed().as_millis();
        // This clock only goes on when nothing is left to do.
        sleep(Duration::from_millis(1)).await;
        let others = Arc::strong_count(&left) - 1;
        assert_eq!(others, 0, "nobody needs them any more");
        (first, after, begins.into_inner())
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_connection_that_is_open_counts() {
        use Fate::{Closed, Open, Refused, Silent, Unable};
        let cases: [(&[Fate], usize, u128, &[u128]); 7] = [
            (&[Open(0)], 0, 0, &[0]),
            (&[Open(249)], 0, 249, &[0]),
            // It is a long way.
            (&[Open(600); 3], 0, 600, &[0, 250, 500]),
            (&[Silent, Open(300), Open(10)], 2, 510, &[0, 250, 500]),
            (&[Closed(10), Open(5)], 1, 255, &[0, 250]),
            (&[Open(600), Unable, Unable], 0, 600, &[0, 250, 500]),
            (
                &[Silent, Closed(0), Closed(300), Open(1)],
                3,
                751,
                &[0, 250, 500, 750],
            ),
        ];
        for (fates, expected, expected_after, expected_begins) in cases {
            let (first, after, begins) = attempts(|i| fates[i]).await;
            assert_eq!(first.unwrap(), expected);
            assert_eq!((after, &begins[..]), (expected_after, expected_begins));
        }

        let refused: (&[Fate], _, _) = (&[Silent, Refused(20)], 270, vec![0, 250]);
        for (fates, expected_after, expected_begins) in [refused, (&[Unable], 0, vec![0])] {
            let (first, after, begins) = attempts(|i| fates[i]).await;
            assert!(matches!(first, Err(NotOpen::Failed(_))), "{first:?}");
            assert_eq!((after, begins), (expected_after, expected_begins));
        }

        let every = |pauses| Vec::from_iter((0..pauses).map(|i| i * 250));
        let (first, after, mut begins) = attempts(|_| Closed(1)).await;
        assert!(matches!(first, Err(NotOpen::Closed(_))), "{first:?}");
        // One more pause is over at the same moment as the patience.
        begins.retain(|begin| *begin < after);
        assert_eq!((after, begins), (10_000, every(40)));
        // They take all places.
        let (first, after, begins) = attempts(|_| Silent).await;
        assert!(matches!(
            first,
            Err(NotOpen::Silent(Silence(Connector::PATIENCE)))
        ));
        assert_eq!(
            (after, begins),
            (10_000, every(1 + Connector::MORE as u128))
        );
    }

    /// A leader can be busy with something else for a while.
    #[tokio::test(start_paused = true)]
    async fn whoever_was_held_up_opens_one_after_the_other() {
        let begins = RefCell::new(Vec::new());
        let connect = || {
            begins.borrow_mut().push(Instant::now());
            std::future::pending::<Result<(), BoxError>>()
        };
        let more = Semaphore::new(Connector::MORE).into();
        let held_up = async {
            tokio::task::yield_now().await;
            advance(4 * Connector::PAUSE).await;
            // Long enough for one more, and not for two.
            sleep(Connector::PAUSE * 3 / 2).await;
        };
        tokio::select! {
            first = first_open(Connector::PATIENCE, &more, connect) => panic!("{first:?}"),
            () = held_up => {}
        }
        let begins = begins.into_inner();
        let pauses = begins.windows(2).map(|both| both[1] - both[0]);
        let expected = [4 * Connector::PAUSE, Connector::PAUSE];
        assert_eq!(pauses.collect::<Vec<_>>(), expected);
    }

    /// How many connections there are at the same time, if `needed` ones are, for this long.
    async fn at_the_same_time(more: &Arc<Semaphore>, needed: usize, time: Duration) -> usize {
        struct Closes(Arc<AtomicUsize>);
        impl Drop for Closes {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        let (open, most) = <(Arc<AtomicUsize>, Arc<AtomicUsize>)>::default();
        let connect = || {
            let (open, most) = (open.clone(), most.clone());
            async move {
                let now = open.fetch_add(1, Ordering::Relaxed) + 1;
                most.fetch_max(now, Ordering::Relaxed);
                let _closes = Closes(open);
                std::future::pending::<Result<(), BoxError>>().await
            }
        };
        let all = (0..needed).map(|_| first_open(Connector::PATIENCE, more, connect));
        let _ = timeout(time, futures_of(all)).await;
        // Nobody waits for them any more. This clock only goes on when nothing is left to do.
        sleep(Duration::from_millis(1)).await;
        assert_eq!(open.load(Ordering::Relaxed), 0);
        most.load(Ordering::Relaxed)
    }

    async fn futures_of<F: Future>(all: impl Iterator<Item = F>) {
        let mut all: Vec<_> = all.map(Box::pin).collect();
        std::future::poll_fn(|context| {
            all.retain_mut(|one| one.as_mut().poll(context).is_pending());
            match all.is_empty() {
                true => Poll::Ready(()),
                false => Poll::Pending,
            }
        })
        .await
    }

    /// Whoever gives up closes them, and the next one has all places again.
    #[tokio::test(start_paused = true)]
    async fn a_silent_fleet_gets_few_more_connections() {
        let more = Semaphore::new(Connector::MORE).into();
        let three_pauses = Duration::from_millis(900);
        for _ in 0..3 {
            let most = at_the_same_time(&more, 100, three_pauses).await;
            assert_eq!(most, 100 + Connector::MORE);
        }
        let most = at_the_same_time(&more, 2, three_pauses).await;
        assert_eq!(most, 2 * 4);
        let most = at_the_same_time(&more, 1000, Duration::from_secs(60)).await;
        assert_eq!(most, 1000 + Connector::MORE);
    }

    /// A client gets a new certificate while its fleet is silent, too.
    #[test]
    fn a_new_certificate_brings_no_more_connections() {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let [old, new] = [config.clone(), config].map(Arc::new);
        let connector = Connector::new(old, Connector::PATIENCE);
        assert!(Arc::ptr_eq(&connector.more, &connector.with(new).more));
    }

    #[test]
    fn a_certificate_has_to_be_for_the_host_in_the_url() {
        for (url, host) in [
            ("https://leader.example:8080/tests", "leader.example"),
            ("https://10.0.0.5:9090", "10.0.0.5"),
            ("https://[2001:db8::1]:9090", "2001:db8::1"),
        ] {
            let name = name_in(&url.parse().unwrap()).unwrap();
            assert_eq!(name.to_str(), host);
            assert_eq!(name, host.try_into().unwrap());
        }
        assert!(name_in(&"/tests".parse().unwrap()).is_err());
    }

    #[test]
    fn some_errors_only_mean_that_a_connection_was_closed() {
        use io::ErrorKind::{
            BrokenPipe, ConnectionAborted, ConnectionRefused, ConnectionReset, HostUnreachable,
            InvalidData, UnexpectedEof,
        };
        for kind in [
            BrokenPipe,
            ConnectionAborted,
            ConnectionReset,
            UnexpectedEof,
        ] {
            assert!(is_closed(&io::Error::from(kind)), "{kind}");
            assert!(is_closed(&io::Error::other(io::Error::from(kind))));
        }
        for kind in [ConnectionRefused, HostUnreachable, InvalidData] {
            assert!(!is_closed(&io::Error::from(kind)), "{kind}");
        }
    }
}
