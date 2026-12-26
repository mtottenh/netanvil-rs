//! Large bodies: how many there can be at a time, and where they are worked on.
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
//! Commands are small and need no place, so they never wait for any of this.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::panic::resume_unwind;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::guard::Peer;
use crate::{Caller, Name, Refused, Service};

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
    of_clients: Arc<Mutex<HashMap<Name, Weak<Semaphore>>>>,
    turn: Arc<Mutex<()>>,
}

/// A place for something large, until it is dropped.
pub struct Place {
    _of_client: OwnedSemaphorePermit,
    _one: OwnedSemaphorePermit,
    turn: Arc<Mutex<()>>,
}

impl Places {
    pub fn new(places: usize) -> Self {
        Self {
            all: Arc::new(Semaphore::new(places)),
            of_clients: Arc::default(),
            turn: Arc::default(),
        }
    }

    /// Wait for a place. Everybody who waits gets one in turn, whatever others do.
    async fn wait(&self, client: &Name) -> Place {
        let own = {
            let mut clients = self.of_clients.lock().unwrap();
            let known = clients.get(client).and_then(Weak::upgrade);
            known.unwrap_or_else(|| {
                clients.retain(|_, one| one.strong_count() > 0);
                let one = Arc::new(Semaphore::new(1));
                clients.insert(client.clone(), Arc::downgrade(&one));
                one
            })
        };
        // In this order, so that one client waits only once for a place of all.
        let of_client = own.acquire_owned().await.expect("never closed");
        let one = self.all.clone().acquire_owned().await;
        Place {
            _of_client: of_client,
            _one: one.expect("never closed"),
            turn: self.turn.clone(),
        }
    }

    /// The same, but not for longer than this.
    pub async fn wait_for(&self, client: &Name, patience: Duration) -> Result<Place, Refused> {
        let place = tokio::time::timeout(patience, self.wait(client)).await;
        place.map_err(|_| {
            let error = "others are sending or receiving something large: try again later. One \
                         client can only do that once at a time";
            Refused::new(StatusCode::SERVICE_UNAVAILABLE, error)
        })
    }
}

impl Place {
    /// Wait until no other large body of this route is worked on.
    fn turn(&self) -> MutexGuard<'_, ()> {
        // Whatever has gone wrong with another one says nothing about this one.
        self.turn.lock().unwrap_or_else(PoisonError::into_inner)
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
    let on_its_own = move || {
        let _turn = place.as_ref().map(|place| place.turn());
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
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: it can be called at any time, by any thread.
    unsafe {
        libc::malloc_trim(0);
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

/// For routes that answer with something as large as the bodies that they get.
pub struct LargeAnswers(Places, Peer);

impl<S: Send + Sync> FromRequestParts<S> for LargeAnswers {
    type Rejection = Refused;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Refused> {
        let places = parts.extensions.get().cloned();
        let places = places.expect("the route was added as a large one");
        let peer = parts.extensions.get().cloned();
        Ok(Self(places, peer.ok_or_else(Refused::unknown_client)?))
    }
}

impl LargeAnswers {
    /// Wait until this client has received the large answer before, if this one has so
    /// many bytes that it matters. The answer has to hold the place: see [`json`].
    pub async fn wait(&self, client: &Caller, bytes: u64) -> Result<Option<Place>, Refused> {
        if !is_large(Some(bytes)) {
            return Ok(None);
        }
        let place = self.0.wait_for(&client.who().name, Service::BODY_TIMEOUT);
        let place = place.await?;
        // The one before can have taken a while.
        self.1.check()?;
        Ok(Some(place))
    }

    /// Answer with this as JSON, for something whose size nobody knows before. While that
    /// is made, there is a place for it in any case.
    pub async fn send<T: Serialize + Send + 'static>(
        &self,
        client: &Caller,
        make: impl Future<Output = Result<T, Refused>>,
    ) -> Result<Response, Refused> {
        let place = self.wait(client, u64::MAX).await?;
        let made = make.await?;
        let written = elsewhere(move || (serde_json::to_vec(&made), place)).await;
        let (json, place) = written;
        let failed =
            |e: serde_json::Error| Refused::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        Ok(self::json(json.map_err(failed)?, place))
    }
}

/// An answer that holds a place until it has been sent. For a small one, that is at once.
pub fn json(json: Vec<u8>, place: Option<Place>) -> Response {
    struct Held(Vec<u8>, #[allow(dead_code)] Option<Place>);
    impl AsRef<[u8]> for Held {
        fn as_ref(&self) -> &[u8] {
            &self.0
        }
    }
    let body = Body::from(Bytes::from_owner(Held(json, place)));
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(name: &str) -> Name {
        name.parse().unwrap()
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
        let places = Places::new(2);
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
        let places = Places::new(1);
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
