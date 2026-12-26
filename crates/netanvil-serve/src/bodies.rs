//! Large bodies and answers: how many there can be at a time, and where they are worked on.
//!
//! A service has one thread, on which it also answers those who control a running
//! test. A test can contain a plugin of many megabytes, so reading one takes a while and
//! a lot of memory. Therefore, only some routes accept large bodies
//! ([`Routes::add_large`](crate::Routes::add_large)). They have places for them:
//!
//! - A client needs a place before it can send a large body. Nobody has more than one of
//!   a route, however many connections they open, so whoever sends slowly does not keep
//!   others from doing it.
//! - Work on a body is done on another thread ([`work_on`]), and at one large body of a
//!   route at a time. The place is held until that is done.
//!
//! The same holds for large answers ([`LargeAnswers`]): one at a time is made, on another
//! thread, and it has its place until the client has received it. If nothing of it gets
//! through any more, the next one takes the place: its client may have lost the network,
//! which the system only finds out after a quarter of an hour.
//!
//! Whatever reads or makes something large goes through one of these two. They are also
//! what gives the memory back.
//!
//! Commands are small and need no place, so they never wait for any of this.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::panic::resume_unwind;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use hyper::body::{Frame, SizeHint};
use serde::Serialize;
use tokio::sync::{Mutex as Turns, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use crate::access::Person;
use crate::guard::Peer;
use crate::{Refused, Service};

/// Largest accepted body where one can be large. A test can contain a plugin.
pub const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Largest body everywhere else. Commands and the numbers in them are much smaller.
pub const MAX_COMMAND_BYTES: usize = 64 * 1024;

/// How many values a large body can have, with all lists and objects. Each takes 30 bytes
/// of memory or more, but can be only two bytes long. A plugin in base64 is one of them.
pub const MAX_VALUES: usize = 2_000_000;

/// From this size on, a body needs a place.
const LARGE: u64 = 256 * 1024;

/// The places of one route.
#[derive(Clone)]
pub(crate) struct Places {
    all: Arc<Semaphore>,
    of_clients: Arc<Mutex<HashMap<Person, Weak<OfClient>>>>,
    turn: Arc<Turns<()>>,
    /// After how long an answer that does not move has to go for the next one.
    stuck: Duration,
}

/// The one place of a client.
struct OfClient {
    place: Arc<Semaphore>,
    /// The answer that has it.
    sending: Mutex<Weak<Sending>>,
}

/// A place for something large, until it is dropped.
pub(crate) struct Place {
    of_client: Arc<OfClient>,
    _own: OwnedSemaphorePermit,
    _one: OwnedSemaphorePermit,
    turn: Arc<Turns<()>>,
}

impl Places {
    pub fn new(places: usize, stuck: Duration) -> Self {
        Self {
            stuck,
            all: Arc::new(Semaphore::new(places)),
            of_clients: Arc::default(),
            turn: Arc::default(),
        }
    }

    /// Wait for a place. Everybody who waits gets one in turn, whatever others do.
    async fn wait(&self, client: &Person) -> Place {
        let own = {
            let mut clients = self.of_clients.lock().unwrap();
            let known = clients.get(client).and_then(Weak::upgrade);
            known.unwrap_or_else(|| {
                clients.retain(|_, one| one.strong_count() > 0);
                let one = Arc::new(OfClient {
                    place: Arc::new(Semaphore::new(1)),
                    sending: Mutex::default(),
                });
                clients.insert(client.clone(), Arc::downgrade(&one));
                one
            })
        };
        // In this order, so that one client waits only once for a place of all.
        let place = own.place.clone().acquire_owned();
        let of_client = tokio::select! {
            place = place => place.expect("never closed"),
            never = own.make_room(self.stuck) => match never {},
        };
        let one = self.all.clone().acquire_owned().await;
        Place {
            of_client: own,
            _own: of_client,
            _one: one.expect("never closed"),
            turn: self.turn.clone(),
        }
    }

    /// The same, but not for longer than this.
    pub async fn wait_for(&self, client: &Person, patience: Duration) -> Result<Place, Refused> {
        let place = tokio::time::timeout(patience, self.wait(client)).await;
        place.map_err(|_| {
            let error = "others are sending or receiving something large: try again later. One \
                         client can only do that once at a time";
            Refused::new(StatusCode::SERVICE_UNAVAILABLE, error)
        })
    }
}

impl OfClient {
    /// End each answer that is stuck, until somebody else has the place.
    async fn make_room(&self, stuck: Duration) -> Infallible {
        loop {
            let sending = self.sending.lock().unwrap().upgrade();
            let left = sending.map_or(stuck, |sending| sending.end_if_stuck(stuck));
            tokio::time::sleep(left.max(Duration::from_millis(1))).await;
        }
    }
}

impl Place {
    /// Wait until nothing else large of this route is worked on.
    async fn turn(&self) -> OwnedMutexGuard<()> {
        self.turn.clone().lock_owned().await
    }
}

/// Whether a body of this size needs a place. One without a size could have any.
pub(crate) fn is_large(size: Option<u64>) -> bool {
    size.is_none_or(|size| size > LARGE)
}

/// Whether the certificate of a client still counts, after a large body of theirs has
/// waited for its turn and was read.
pub struct StillGood(Option<Peer>);

impl StillGood {
    /// Whoever [works](work_on) on a body asks for this just before anything is done that
    /// the client wants. The answer to a client that has lost the permission is an error.
    pub fn check(&self) -> Result<(), Refused> {
        // The guard has just done this for a small body.
        self.0.as_ref().map_or(Ok(()), Peer::check)
    }
}

/// Do something with the body of a request that takes long if it is large. That
/// happens on another thread, unless the body is that of a command.
///
/// It goes on if the client hangs up, and keeps its place meanwhile. Because it can take a
/// while, it has to look at the certificate [again](StillGood) before it changes anything.
pub async fn work_on<R: Send + 'static>(
    request: Request,
    work: impl FnOnce(Bytes, &StillGood) -> R + Send + 'static,
) -> Result<R, Refused> {
    let (mut parts, body) = request.into_parts();
    let place: Option<Arc<Place>> = parts.extensions.remove();
    // The guard has received it already.
    let body = axum::body::to_bytes(body, MAX_BODY_BYTES).await;
    let body = body.map_err(|e| Refused::invalid(format!("cannot read the body: {e}")))?;
    if body.len() <= MAX_COMMAND_BYTES {
        return Ok(work(body, &StillGood(None)));
    }
    let peer = parts.extensions.remove();
    let client = StillGood(Some(peer.ok_or_else(Refused::unknown_client)?));
    let turn = match &place {
        Some(place) => Some(place.turn().await),
        None => None,
    };
    let on_its_own = move || {
        let _turn = turn;
        if JsonSize::of_json(&body).values() > MAX_VALUES {
            return Err(Refused::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "the body has more than {MAX_VALUES} values; a plugin counts as one if it is \
                     base64 text"
                ),
            ));
        }
        let done = work(body, &client);
        if place.is_some() {
            give_back_memory();
        }
        Ok(done)
    };
    elsewhere(on_its_own).await
}

/// The allocator keeps what is freed for the thread that had it. The next large body can be
/// worked on by another one, so there would be the memory for as many of them as there are
/// threads.
fn give_back_memory() {
    MEMORY.give_back(trim);
}

/// How often this process has given back memory. What the allocator would keep otherwise is
/// not the same each time.
#[cfg(any(test, feature = "testing"))]
pub static MEMORY_GIVEN_BACK: AtomicUsize = AtomicUsize::new(0);

fn trim() {
    #[cfg(any(test, feature = "testing"))]
    MEMORY_GIVEN_BACK.fetch_add(1, SeqCst);
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: it can be called at any time, by any thread.
    unsafe {
        libc::malloc_trim(0);
    }
}

static MEMORY: Memory = Memory {
    measurements: AtomicUsize::new(0),
    is_kept: AtomicBool::new(false),
};

struct Memory {
    measurements: AtomicUsize,
    /// It is to be given back when nothing is measured any more.
    is_kept: AtomicBool,
}

impl Memory {
    fn give_back(&self, trim: impl FnOnce()) {
        if self.measurements.load(SeqCst) > 0 {
            self.is_kept.store(true, SeqCst);
            return;
        }
        trim();
    }

    fn end_measurement(&self, trim: impl FnOnce()) {
        let is_last = self.measurements.fetch_sub(1, SeqCst) == 1;
        if is_last && self.is_kept.swap(false, SeqCst) {
            trim();
        }
    }
}

/// As long as there is one, this process measures times. To give back memory takes tens of
/// milliseconds, in which other threads may have to wait for theirs. So what large bodies and
/// answers have taken stays with this process until then.
#[must_use = "it ends when this is dropped"]
pub struct Measurement(());

impl Measurement {
    pub fn begin() -> Self {
        MEMORY.measurements.fetch_add(1, SeqCst);
        Self(())
    }

    /// Whether there is one now.
    #[cfg(any(test, feature = "testing"))]
    pub fn is_there() -> bool {
        MEMORY.measurements.load(SeqCst) > 0
    }
}

impl Drop for Measurement {
    fn drop(&mut self) {
        MEMORY.end_measurement(trim);
    }
}

/// Do something that takes long on another thread.
pub async fn elsewhere<R: Send + 'static>(work: impl FnOnce() -> R + Send + 'static) -> R {
    let done = tokio::task::spawn_blocking(work).await;
    done.unwrap_or_else(|e| resume_unwind(e.into_panic()))
}

/// How large something is as JSON.
#[derive(Default)]
pub struct JsonSize {
    pub bytes: usize,
    /// All that are not the first one in their list or object.
    commas: usize,
    /// The beginnings of lists and objects.
    brackets: usize,
    in_text: bool,
    is_escaped: bool,
}

impl JsonSize {
    pub fn of(value: &impl Serialize) -> serde_json::Result<Self> {
        let mut size = Self::default();
        serde_json::to_writer(&mut size, value)?;
        Ok(size)
    }

    /// Of something that is JSON already.
    pub fn of_json(json: &[u8]) -> Self {
        let mut size = Self::default();
        size.add(json);
        size
    }

    /// Counts commas and brackets, which is much faster than to read the values.
    fn add(&mut self, json: &[u8]) {
        self.bytes += json.len();
        for byte in json {
            match byte {
                _ if self.is_escaped => self.is_escaped = false,
                b'\\' => self.is_escaped = self.in_text,
                b'"' => self.in_text = !self.in_text,
                b',' if !self.in_text => self.commas += 1,
                b'[' | b'{' if !self.in_text => self.brackets += 1,
                _ => {}
            }
        }
    }

    /// It has as many values, for [`MAX_VALUES`]: each is the whole, or the first of a list
    /// or an object, or comes after a comma. One more for each of these that is empty.
    pub fn values(&self) -> usize {
        self.commas + self.brackets + 1
    }
}

impl io::Write for JsonSize {
    fn write(&mut self, json: &[u8]) -> io::Result<usize> {
        self.add(json);
        Ok(json.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// For routes that answer with something that can be large: a whole test or its result, or
/// a list of any number of things.
pub struct LargeAnswers {
    places: Places,
    peer: Peer,
}

impl<S: Send + Sync> FromRequestParts<S> for LargeAnswers {
    type Rejection = Refused;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Refused> {
        let places = parts.extensions.get().cloned();
        let peer = parts.extensions.get().cloned();
        Ok(Self {
            places: places.expect("the route was added as a large one"),
            peer: peer.ok_or_else(Refused::unknown_client)?,
        })
    }
}

/// The place of an answer, and its turn.
type Entered = (Place, OwnedMutexGuard<()>);

impl LargeAnswers {
    /// Answer with this as JSON. It is made on another thread, and can take long.
    ///
    /// `bytes` is about how large the answer is, or that from which it is made. `None` if
    /// nobody knows, which counts as large. A large one is made as soon as this client has
    /// received the one before, and nobody else has one made.
    pub async fn make<T: Serialize>(
        self,
        bytes: Option<u64>,
        make: impl FnOnce() -> Result<T, Refused> + Send + 'static,
    ) -> Result<Response, Refused> {
        let write = move || to_json(&make()?);
        self.write("application/json", bytes, write).await
    }

    /// The same for text of another type.
    pub async fn make_text(
        self,
        content_type: &'static str,
        make: impl FnOnce() -> String + Send + 'static,
    ) -> Result<Response, Refused> {
        let write = move || Ok(make().into_bytes());
        self.write(content_type, None, write).await
    }

    /// The same for something that somebody else makes, and whose size nobody knows.
    pub async fn send<T: Serialize + Send + 'static>(
        self,
        made: impl Future<Output = Result<T, Refused>>,
    ) -> Result<Response, Refused> {
        let entered = self.enter().await?;
        let made = made.await?;
        let write = move || to_json(&made);
        self.written("application/json", Some(entered), false, write)
            .await
    }

    async fn write(
        self,
        content_type: &'static str,
        bytes: Option<u64>,
        write: impl FnOnce() -> Result<Vec<u8>, Refused> + Send + 'static,
    ) -> Result<Response, Refused> {
        let entered = match is_large(bytes) {
            true => Some(self.enter().await?),
            false => None,
        };
        let known_as_large = bytes.is_some() && entered.is_some();
        self.written(content_type, entered, known_as_large, write)
            .await
    }

    async fn enter(&self) -> Result<Entered, Refused> {
        let place = self.place().await?;
        let turn = place.turn().await;
        // It can have taken a while.
        self.peer.check()?;
        Ok((place, turn))
    }

    async fn place(&self) -> Result<Place, Refused> {
        let caller = self.peer.client.caller.as_ref();
        let caller = caller.map_err(|_| Refused::unknown_client())?;
        let person = caller.who().person();
        self.places.wait_for(&person, Service::BODY_TIMEOUT).await
    }

    async fn written(
        &self,
        content_type: &'static str,
        entered: Option<Entered>,
        known_as_large: bool,
        write: impl FnOnce() -> Result<Vec<u8>, Refused> + Send + 'static,
    ) -> Result<Response, Refused> {
        // It goes on if the client hangs up, and keeps its place meanwhile.
        let on_its_own = move || {
            let written = write();
            let is_large = |text: &Vec<u8>| is_large(Some(text.len() as u64));
            if known_as_large || written.as_ref().is_ok_and(is_large) {
                give_back_memory();
            }
            (written, entered.map(|(place, _turn)| place))
        };
        let (written, place) = elsewhere(on_its_own).await;
        let text = written?;
        let place = match place {
            // Whoever does not read a small one takes no memory that matters.
            _ if !is_large(Some(text.len() as u64)) => None,
            None => {
                let place = self.place().await?;
                // As after any other wait.
                self.peer.check()?;
                Some(place)
            }
            place => place,
        };
        Ok(answer(content_type, text, place))
    }
}

fn to_json(value: &impl Serialize) -> Result<Vec<u8>, Refused> {
    let json = serde_json::to_vec(value);
    json.map_err(|e| Refused::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// An answer that holds a place until it has been sent.
fn answer(content_type: &'static str, text: Vec<u8>, place: Option<Place>) -> Response {
    let body = match place {
        Some(place) => Body::new(Sent {
            left: text.len(),
            sending: Sending::new(text, place),
        }),
        None => Body::from(text),
    };
    ([(header::CONTENT_TYPE, content_type)], body).into_response()
}

/// An answer on its way to the client. `None` if it has nothing more to give, or if the next
/// one has taken its place.
struct Sending(Mutex<Option<Rest>>);

struct Rest {
    text: Vec<u8>,
    sent: usize,
    /// When there was room for more of it the last time.
    moved: Instant,
    _place: Place,
}

impl Sending {
    fn new(text: Vec<u8>, place: Place) -> Arc<Self> {
        let of_client = place.of_client.clone();
        let sending = Arc::new(Self(Mutex::new(Some(Rest {
            text,
            sent: 0,
            moved: Instant::now(),
            _place: place,
        }))));
        *of_client.sending.lock().unwrap() = Arc::downgrade(&sending);
        sending
    }

    /// The next part. A copy, so that nothing else keeps all of it.
    fn next(&self) -> Option<Bytes> {
        let mut this = self.0.lock().unwrap();
        let rest = this.as_mut()?;
        rest.moved = Instant::now();
        let end = rest.text.len().min(rest.sent + PART);
        let part = Bytes::copy_from_slice(&rest.text[rest.sent..end]);
        rest.sent = end;
        if end == rest.text.len() {
            *this = None;
        }
        Some(part)
    }

    /// If it has not moved for this long, it loses its place and its memory. Returns when to
    /// look again.
    fn end_if_stuck(&self, stuck: Duration) -> Duration {
        let mut this = self.0.lock().unwrap();
        let Some(rest) = &*this else {
            return stuck;
        };
        let left = stuck.saturating_sub(rest.moved.elapsed());
        if left.is_zero() {
            *this = None;
        }
        left
    }
}

/// How much of an answer is given to a connection at a time. The system keeps some more, so
/// it takes about 40 KB/s to have room for the next part before the answer counts as stuck.
const PART: usize = 16 * 1024;

/// What a connection gets of an answer.
struct Sent {
    sending: Arc<Sending>,
    /// How many bytes are still to come. The client was told how many there are.
    left: usize,
}

impl HttpBody for Sent {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        if self.left == 0 {
            return Poll::Ready(None);
        }
        let part = self.sending.next().ok_or_else(|| {
            let error = "the client did not read this answer, and wanted the next one";
            io::Error::new(io::ErrorKind::TimedOut, error)
        });
        self.left -= part.as_ref().map_or(self.left, Bytes::len);
        Poll::Ready(Some(part.map(Frame::data)))
    }

    fn is_end_stream(&self) -> bool {
        self.left == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.left as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STUCK: Duration = Service::STUCK;

    /// The memory of this process, in bytes.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn resident() -> usize {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find(|line| line.starts_with("RssAnon:"));
        let kb = line.unwrap().split_whitespace().nth(1).unwrap();
        kb.parse::<usize>().unwrap() * 1024
    }

    #[test]
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn what_is_freed_is_given_back() {
        const BYTES: usize = 256 << 20;
        let mut parts: Vec<_> = (0..BYTES / 1024).map(|_| vec![1_u8; 1024]).collect();
        // The allocator gives back by itself what nothing comes after.
        let last = parts.pop();
        drop(parts);
        let before = resident();
        trim();
        let after = resident();
        drop(last);
        // Other tests need some, too.
        assert!(after + BYTES / 2 < before, "{before} {after}");
    }

    fn name(name: &str) -> Person {
        Person::Named(name.parse().unwrap())
    }

    #[test]
    fn memory_is_given_back_when_nothing_is_measured() {
        let memory = Memory {
            measurements: AtomicUsize::new(2),
            is_kept: AtomicBool::new(false),
        };
        let trimmed = std::cell::Cell::new(0);
        let trim = || trimmed.set(trimmed.get() + 1);
        memory.give_back(trim);
        memory.end_measurement(trim);
        memory.give_back(trim);
        assert_eq!(trimmed.get(), 0);
        memory.end_measurement(trim);
        assert_eq!(trimmed.get(), 1);
        memory.give_back(trim);
        assert_eq!(trimmed.get(), 2);
        // Nobody has asked for anything large.
        memory.measurements.store(1, SeqCst);
        memory.end_measurement(trim);
        assert_eq!(trimmed.get(), 2);
    }

    #[test]
    fn only_values_are_counted() {
        for (json, values) in [
            ("[0,1,2]", 4),
            (r#"{"a": 1, "b": [1, 2]}"#, 5),
            ("[[[[0]]]]", 5),
            (r#"["a,b\",,", "\\", ","]"#, 4),
            (r#"["[{"]"#, 2),
            (r#""one,,,,""#, 1),
        ] {
            assert_eq!(
                JsonSize::of_json(json.as_bytes()).values(),
                values,
                "{json}"
            );
        }
    }

    /// Without this, whoever opens many connections would have all places.
    #[tokio::test(start_paused = true)]
    async fn everybody_has_one_place_at_most() {
        let places = Places::new(2, STUCK);
        let patience = Duration::from_secs(1);
        let ann = places.wait_for(&name("ann"), patience).await.ok().unwrap();
        let again = places.wait_for(&name("ann"), patience).await.err().unwrap();
        assert_eq!(again.status, StatusCode::SERVICE_UNAVAILABLE);
        let bob = places.wait_for(&name("bob"), patience).await.ok().unwrap();
        // There are no more, whoever comes.
        assert!(places.wait_for(&name("carl"), patience).await.is_err());
        drop(bob);
        let _carl = places.wait_for(&name("carl"), patience).await.ok().unwrap();
        drop(ann);
        let _ann = places.wait_for(&name("ann"), patience).await.ok().unwrap();
        drop((_ann, _carl));
        // Nobody is remembered for good.
        let _dora = places.wait_for(&name("dora"), patience).await;
        assert_eq!(places.of_clients.lock().unwrap().len(), 1);
    }

    /// Ann waits with many requests, and Bob comes after them.
    #[tokio::test(start_paused = true)]
    async fn many_requests_of_one_client_are_not_all_served_before_those_of_others() {
        let places = Places::new(1, STUCK);
        let (served, mut order) = tokio::sync::mpsc::unbounded_channel();
        let clients = ["carl", "ann", "ann", "ann", "bob"];
        for client in clients {
            let (places, served) = (places.clone(), served.clone());
            tokio::spawn(async move {
                let _place = places.wait(&name(client)).await;
                served.send(client).unwrap();
                tokio::time::sleep(Duration::from_secs(1)).await;
            });
            tokio::task::yield_now().await;
        }
        drop(served);
        let mut all = Vec::new();
        while let Some(client) = order.recv().await {
            all.push(client);
        }
        assert_eq!(all, ["carl", "ann", "bob", "ann", "ann"]);
    }
}
