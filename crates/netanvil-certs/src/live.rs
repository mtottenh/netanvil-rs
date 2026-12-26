//! Certificates while they are in use.
//!
//! Their files are read again and again. So a renewed certificate counts without a
//! restart, and so does a new list of revoked ones. What cannot be used changes nothing.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use netanvil_serve::{
    timestamp, ClientTls, Kind, Name, Refused, RevocationList, Serial, ServerTls,
};
use rustls::client::Resumption;
use rustls::pki_types::{CertificateDer, UnixTime};
use rustls::server::NoServerSessionStorage;
use rustls::sign::SingleCertAndKey;
use rustls::time_provider::TimeProvider;
use rustls::{CertificateError, ClientConfig, ServerConfig};
use tracing::Level;

use crate::beside::Elsewhere;
use crate::certificate::{how_to_renew, utc};
use crate::files::{self, Step};
use crate::tls::{
    has_been_revoked, is_of_another_ca, provider, unix_time, CaWithoutList, Clients, Kept, Own,
    OwnContent, Servers, Taken, Trust, TrustContent, Validity, LOCK,
};
use crate::{Error, Files, Fingerprint, Lifetime, List};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Where the time comes from.
#[derive(Clone)]
pub struct Clock(Arc<dyn Fn() -> SystemTime + Send + Sync>);

impl Clock {
    /// That of this machine.
    pub fn system() -> Self {
        Self::new(SystemTime::now)
    }

    /// One that a test can turn, as it cannot wait until a certificate ends.
    pub fn new(now: impl Fn() -> SystemTime + Send + Sync + 'static) -> Self {
        Self(Arc::new(now))
    }

    pub fn now(&self) -> SystemTime {
        (self.0)()
    }
}

impl fmt::Debug for Clock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Clock").field(&self.now()).finish()
    }
}

impl TimeProvider for Clock {
    fn current_time(&self) -> Option<UnixTime> {
        unix_time(self.now()).ok()
    }
}

/// Something that people have to know about certificates in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub level: Level,
    pub text: String,
}

/// What a notice is about.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Topic {
    /// Files that cannot be used.
    Unusable(&'static str),
    Revoked(Serial),
    Ends(Serial),
    Ended(Serial),
    OfAnotherCa(Serial),
    CaEnds(Fingerprint),
    CaEnded(Fingerprint),
    NoList(Fingerprint),
    /// Somebody has brought this list, but it does not count here.
    OnlyByHand(Fingerprint),
    /// There is no room for this list in the files.
    LeftOut(Fingerprint),
    /// The files have an older list than this one of the same CA, or none.
    OldFile(Fingerprint),
    OldList(Fingerprint),
}

impl Topic {
    /// Whether it is not even said again on the next day.
    fn is_said_once(&self) -> bool {
        matches!(self, Self::OfAnotherCa(_))
    }
}

/// Whether to say something again that was said `last` then.
fn is_due(last: SystemTime, now: SystemTime) -> bool {
    // Somebody can have set the clock back.
    now.duration_since(last).map_or(true, |since| since >= DAY)
}

/// Notices that are not said again and again.
pub(crate) struct Notices<'a> {
    /// When each of them was said last.
    said: &'a mut HashMap<Topic, SystemTime>,
    now: SystemTime,
    pub new: Vec<Notice>,
}

impl<'a> Notices<'a> {
    pub fn new(said: &'a mut HashMap<Topic, SystemTime>, now: SystemTime) -> Self {
        // Whatever is due again needs no entry. Some topics come from others, who could make
        // as many as they like.
        said.retain(|topic, last| topic.is_said_once() || !is_due(*last, now));
        Self {
            said,
            now,
            new: Vec::new(),
        }
    }

    pub fn say(&mut self, level: Level, text: String) {
        self.new.push(Notice { level, text });
    }

    /// Say this now if it is so, and again every day as long as it is so.
    fn daily(&mut self, topic: Topic, level: Level, is_so: bool, text: impl FnOnce() -> String) {
        let last = self.said.get(&topic);
        if !is_so {
            self.said.remove(&topic);
        } else if last.is_none_or(|last| is_due(*last, self.now)) {
            self.said.insert(topic, self.now);
            self.say(level, text());
        }
    }

    /// Say this now if it is so, and never again unless it was not so for a while.
    fn once(&mut self, topic: Topic, level: Level, is_so: bool, text: impl FnOnce() -> String) {
        if !is_so {
            self.said.remove(&topic);
        } else if self.said.insert(topic, self.now).is_none() {
            self.say(level, text());
        }
    }
}

/// Files that only make sense together, and what was made from them.
pub(crate) struct Part<C, V> {
    content: C,
    pub value: V,
    /// Why the files cannot be used now, and how often in a row that was so.
    failure: Option<(Error, u32)>,
}

impl<C: PartialEq, V> Part<C, V> {
    pub fn new(content: C, value: V) -> Self {
        Self {
            content,
            value,
            failure: None,
        }
    }

    /// Look at the files again. Returns whether there is something new to use.
    pub fn refresh(
        &mut self,
        content: Result<C, Error>,
        make: impl FnOnce(&C, &V) -> Result<V, Error>,
    ) -> bool {
        let made = match content {
            Ok(content) if content == self.content => Ok(None),
            Ok(content) => make(&content, &self.value).map(|value| Some((content, value))),
            Err(e) => Err(e),
        };
        let new = match made {
            Ok(new) => {
                self.failure = None;
                new
            }
            Err(e) => {
                let before = self.failure.take().map_or(0, |(_, times)| times);
                self.failure = Some((e, before + 1));
                None
            }
        };
        let is_new = new.is_some();
        if let Some((content, value)) = new {
            (self.content, self.value) = (content, value);
        }
        is_new
    }

    pub fn report(&self, what: &'static str, notices: &mut Notices) {
        // Somebody may be replacing one file after the other. So the first time says
        // nothing.
        let failure = self.failure.as_ref().filter(|(_, times)| *times > 1);
        notices.daily(
            Topic::Unusable(what),
            Level::ERROR,
            failure.is_some(),
            || {
                let why = failure.map(|(e, _)| e.to_string()).unwrap_or_default();
                format!("cannot use {what}, so what was read before stays in use: {why}")
            },
        );
    }
}

/// The looks at files that a thread does again and again. Without them, nobody would notice
/// any more what was revoked.
pub struct Looks {
    looking: Mutex<Looking>,
    /// How long one may take.
    longest: Duration,
}

impl Default for Looks {
    fn default() -> Self {
        Self {
            looking: Mutex::default(),
            longest: Files::LONGEST_LOOK,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Looking {
    /// Nobody has promised to look again and again.
    #[default]
    Unwatched,
    /// Between two looks. A pause of the whole program almost always comes here, and does
    /// not count.
    Waits,
    /// A look that began then has not ended yet.
    Since(Instant),
    /// An error in the program has ended the looks.
    Failed,
}

/// Why nobody looks at the files any more.
const ENDED_BY_AN_ERROR: &str = "cannot look at its files any more because of an error in the \
                                 program, and has to be started again";

impl Looking {
    /// Whether a look has not ended for longer than the `longest` one `now`, or nobody looks
    /// any more.
    fn check(self, now: Instant, longest: Duration) -> Result<(), String> {
        let since = match self {
            Self::Since(began) => now.saturating_duration_since(began),
            Self::Failed => return Err(ENDED_BY_AN_ERROR.into()),
            Self::Unwatched | Self::Waits => return Ok(()),
        };
        match since > longest {
            false => Ok(()),
            true => Err(format!(
                "has not been able to look at its files for {} seconds, so nobody knows what was \
                 revoked since. Does the disk that they are on still answer?",
                since.as_secs()
            )),
        }
    }
}

impl Looks {
    /// Each change is one value, so it is whole also if the program has failed elsewhere.
    fn looking(&self) -> MutexGuard<'_, Looking> {
        let looking = self.looking.lock();
        looking.unwrap_or_else(PoisonError::into_inner)
    }

    /// From now on, a thread looks again and again.
    fn watch(&self) {
        *self.looking() = Looking::Waits;
    }

    /// A look begins `now`.
    fn begin(&self, now: Instant) {
        let mut looking = self.looking();
        if *looking == Looking::Waits {
            *looking = Looking::Since(now);
        }
    }

    /// The look has ended `now`. Returns how long it took.
    fn end(&self, now: Instant) -> Option<Duration> {
        let mut looking = self.looking();
        let Looking::Since(began) = *looking else {
            return None;
        };
        *looking = Looking::Waits;
        Some(now.saturating_duration_since(began))
    }

    /// Nobody looks any more. Then only a restart helps.
    pub fn fail(&self) {
        *self.looking() = Looking::Failed;
    }

    /// Whether an error in the program has ended the looks.
    pub fn have_failed(&self) -> bool {
        *self.looking() == Looking::Failed
    }

    /// Whether a look has not ended for too long `now`, or nobody looks any more.
    pub fn check(&self, now: Instant) -> Result<(), String> {
        self.looking().check(now, self.longest)
    }

    /// As if a look had begun as long ago as nobody may look.
    #[cfg(any(test, feature = "testing"))]
    pub fn miss(&self) {
        let long_ago = Instant::now().checked_sub(self.longest + Duration::from_secs(1));
        let long_ago = long_ago.expect("a machine that has run for more than 2 minutes");
        *self.looking() = Looking::Since(long_ago);
    }

    /// The look under way ends now, as after [`Self::miss`].
    #[cfg(any(test, feature = "testing"))]
    pub fn end_look(&self) {
        self.end(Instant::now());
    }
}

/// Says in the log when looks stop for too long, once for each look, as otherwise only those
/// would notice it who are refused.
#[derive(Default)]
struct Watch(Option<Looking>);

impl Watch {
    /// What to say about these looks `now`, if anything.
    fn look(&mut self, looks: &Looks, now: Instant) -> Option<String> {
        let looking = *looks.looking();
        let why = looking.check(now, looks.longest).err()?;
        let is_new = self.0 != Some(looking);
        self.0 = Some(looking);
        is_new.then_some(why)
    }
}

/// Notes that nobody looks any more when the thread that does it ends by an error.
struct Failing<T> {
    files: Weak<T>,
    looks: fn(&T) -> &Looks,
}

impl<T> Drop for Failing<T> {
    fn drop(&mut self) {
        if let (true, Some(files)) = (std::thread::panicking(), self.files.upgrade()) {
            (self.looks)(&files).fail();
        }
    }
}

/// Whom to believe, and with what this is checked.
struct Believed<V> {
    trust: Arc<Trust>,
    verifier: Arc<V>,
    /// What is older in the files, or missing there, and belongs there.
    kept: Vec<Kept>,
    /// What is missing there because there is no room for it.
    left_out: Vec<Kept>,
}

/// One side of connections: a service or a client.
pub(crate) trait Side: Sized + Send + Sync + 'static {
    /// Whether it believes the other side because of the CAs and the lists in its files. All
    /// others leave it to those who do to look after these files.
    const BELIEVES_THEM: bool;

    /// Checks the other side.
    type Verifier: Send + Sync;

    /// `peer` is what the other side has to be.
    fn verifier(peer: Kind, trust: &Trust) -> Result<Self::Verifier, String>;

    /// What the verifier has noticed so far.
    fn cas_without_list(verifier: &Self::Verifier) -> Vec<CaWithoutList>;

    fn new(trust: Arc<Trust>, verifier: Arc<Self::Verifier>, own: &Own, clock: &Clock) -> Self;
}

/// The files of one side.
pub(crate) struct Live<S: Side> {
    files: Files,
    kind: Kind,
    peer: Kind,
    clock: Clock,
    looks: Looks,
    read: Mutex<Read<S::Verifier>>,
    /// What connections use. It is made from what was read.
    side: RwLock<Arc<S>>,
}

struct Read<V> {
    trust: Part<TrustContent, Believed<V>>,
    own: Part<OwnContent, Own>,
    /// Lists that somebody has brought, until they are in the files.
    brought: Vec<List>,
    /// Whether none of the CAs has signed the own certificate.
    is_of_another_ca: bool,
    said: HashMap<Topic, SystemTime>,
}

impl<S: Side> Live<S> {
    /// What cannot work is an error now, and not only a notice.
    pub fn start(files: &Files, kind: Kind, peer: Kind, clock: Clock) -> Result<Self, Error> {
        let now = clock.now();
        let content = files.read_trust()?;
        let trust = Self::believed(files, peer, files.trust(&content)?, Vec::new())?;
        files.check_cas(&trust.trust, now)?;
        let trust = Part::new(content, trust);
        let content = files.read_own()?;
        let own = files.own(&content, kind, files.dir(kind), now)?;
        if has_been_revoked(&trust.value.trust, &own.certificate.cert, kind, now) {
            let revoked = format!("it has been revoked. {}", another(files, kind, &own));
            return Err(Error::file(&files.certificate)(revoked));
        }
        let side = Self::make(&trust.value, &own, &clock);
        Ok(Self {
            files: files.clone(),
            kind,
            peer,
            clock,
            looks: Looks::default(),
            read: Mutex::new(Read {
                is_of_another_ca: is_of_another_ca(&trust.value.trust, &own.certificate.cert, kind),
                trust,
                own: Part::new(content, own),
                brought: Vec::new(),
                said: HashMap::new(),
            }),
            side: RwLock::new(side),
        })
    }

    /// `kept` is what the files do not have.
    fn believed(
        files: &Files,
        peer: Kind,
        trust: Trust,
        kept: Vec<Kept>,
    ) -> Result<Believed<S::Verifier>, Error> {
        let verifier = S::verifier(peer, &trust).map_err(Error::file(&files.trusted))?;
        let for_file = trust.lists_for_file();
        let has_room = |kept: &Kept| for_file.contains(&&kept.list);
        let (kept, left_out) = kept.into_iter().partition(has_room);
        Ok(Believed {
            verifier: Arc::new(verifier),
            trust: Arc::new(trust),
            kept,
            left_out,
        })
    }

    fn make(believed: &Believed<S::Verifier>, own: &Own, clock: &Clock) -> Arc<S> {
        let (trust, verifier) = (believed.trust.clone(), believed.verifier.clone());
        Arc::new(S::new(trust, verifier, own, clock))
    }

    pub fn side(&self) -> Arc<S> {
        self.side.read().unwrap().clone()
    }

    /// Whether somebody still looks at the files. An error in the program can end that, and
    /// a disk that does not answer.
    fn is_kept_fresh(&self) -> Result<(), String> {
        still_looks(&self.read)?;
        self.looks.check(Instant::now())
    }

    /// Look at the files again, and take over what is new. Returns what people should
    /// know now.
    pub fn refresh(&self) -> Vec<Notice> {
        let files = &self.files;
        let mut read = self.read.lock().unwrap();
        let now = self.clock.now();
        let Read {
            trust,
            own,
            brought,
            is_of_another_ca: is_foreign,
            said,
        } = &mut *read;
        let mut notices = Notices::new(said, now);
        // Then a list of one of them is not lost if the files are older.
        trust.value.trust.show(&own.value.certificate.cert[1..]);

        // Each part on its own: a mistake in one of them must not keep the other from
        // being used.
        let before = trust.value.trust.clone();
        let new_trust = trust.refresh(files.read_trust(), |content, before| {
            let mut trust = files.trust(content)?;
            let kept = trust.keep(&before.trust);
            let kept = kept.map_err(Error::file(&files.lists()))?;
            Self::believed(files, self.peer, trust, kept)
        });
        // A list in use can be newer: somebody has brought it, or has put an older file
        // there.
        let stored = match S::BELIEVES_THEM && !trust.value.kept.is_empty() {
            true => self.store(&trust.value.trust),
            false => Ok(Some(Vec::new())),
        };
        let new_own = own.refresh(files.read_own(), |content, _| {
            files.own(content, self.kind, files.dir(self.kind), now)
        });
        let (trust, own) = (&*trust, &*own);
        if new_trust || new_own {
            *self.side.write().unwrap() = Self::make(&trust.value, &own.value, &self.clock);
            let certificate = &own.value.certificate.cert;
            *is_foreign = is_of_another_ca(&trust.value.trust, certificate, self.kind);
        }
        let (before, present) = (describe(&before), describe(&trust.value.trust));
        if S::BELIEVES_THEM && before != present {
            let place = files.trusted.display();
            let text = format!("from now on, trusts what is in {place}: {present}");
            notices.say(Level::INFO, text);
        }
        if new_own {
            let text = format!(
                "from now on, uses the new certificate in {}: number {}, valid until {}",
                files.certificate.display(),
                own.value.serial,
                utc(own.value.validity.until)
            );
            notices.say(Level::INFO, text);
        }
        trust.report("the files that say whom to trust", &mut notices);
        own.report("the new certificate", &mut notices);
        self.about_own(&own.value, &trust.value.trust, &mut notices);
        let topic = Topic::OfAnotherCa(own.value.serial.clone());
        let is_strange = *is_foreign && !own.value.is_login;
        notices.once(topic, Level::WARN, is_strange, || {
            let next = match files.dir(self.kind) {
                Some(dir) => format!(
                    ". To have one of these sign the next: {}",
                    how_to_renew(self.kind, Some(dir))
                ),
                None => String::new(),
            };
            format!(
                "no CA in {} has signed {}. That is only right if the other side trusts \
                 others{next}",
                files.trusted.display(),
                files.certificate.display()
            )
        });
        if S::BELIEVES_THEM {
            // Whoever logs in gets no lists, and can do nothing about that.
            let is_strange = !own.value.is_login;
            self.about_trust(
                &trust.value,
                is_strange,
                stored.as_ref().err(),
                &mut notices,
            );
        }
        if let Ok(Some(replaced)) = stored {
            // Whoever has put an older one there should know that it does not count.
            for Kept { ca, was, list } in replaced {
                if brought.contains(&list) {
                    continue;
                }
                let was = match was {
                    Some(number) => format!("has been replaced by number {number}"),
                    None => "has been taken out".into(),
                };
                let text = format!(
                    "the list of the CA {ca} in {} {was}. That does not know all revoked \
                     certificates, so number {}, which is in use here, was put back",
                    files.lists().display(),
                    list.number()
                );
                notices.say(Level::WARN, text);
            }
            brought.clear();
        }
        notices.new
    }

    /// Go by these lists where they are newer than those in use, whoever has brought them.
    /// The CAs `between` that somebody and a trusted one count as well. The next
    /// [`refresh`](Self::refresh) also writes the lists into the files. Returns what people
    /// should know now, and whether a list counts from now on.
    fn take(&self, lists: &str, between: &[CertificateDer]) -> Result<(Vec<Notice>, bool), String> {
        if lists.len() as u64 > files::MAX_BYTES {
            return Err(format!(
                "lists of revoked certificates have {} bytes at most, and these have {}",
                files::MAX_BYTES,
                lists.len()
            ));
        }
        let lists = List::all_in(lists.as_bytes())?;
        let mut read = self.read.lock().unwrap();
        let Read {
            trust,
            own,
            brought,
            said,
            ..
        } = &mut *read;
        let mut notices = Notices::new(said, self.clock.now());
        let mut new = Trust::clone(&trust.value.trust);
        let mut taken = Vec::new();
        for list in lists {
            match new.take(&list, between)? {
                Taken::Yes => taken.push(list),
                Taken::No => {}
                Taken::OnlyByHand(why) => {
                    let (ca, lists) = (list.name_of_ca(), self.files.lists());
                    let lists = lists.display();
                    notices.daily(Topic::OnlyByHand(list.id()), Level::WARN, true, || {
                        format!(
                            "somebody has brought a new list of the CA {ca}, but it does not \
                             count here: {why}. So what this CA has revoked since the last one is \
                             still accepted. Add the list to {lists} yourself"
                        )
                    });
                }
            }
        }
        if taken.is_empty() {
            return Ok((notices.new, false));
        }
        let text = format!("has got a new list: from now on, trusts {}", describe(&new));
        let in_files = self.files.trust(&trust.content);
        let kept = in_files.map_err(|e| e.to_string())?.keep(&new)?;
        let believed = Self::believed(&self.files, self.peer, new, kept);
        trust.value = believed.map_err(|e| e.to_string())?;
        brought.extend(taken);
        brought.retain(|list| trust.value.trust.lists().any(|used| used == list));
        *self.side.write().unwrap() = Self::make(&trust.value, &own.value, &self.clock);
        notices.say(Level::INFO, text);
        Ok((notices.new, true))
    }

    /// Write these lists into the files where those are older or missing. Returns what it
    /// has replaced, or `None` if that has to wait, because somebody else is changing the
    /// files.
    fn store(&self, trust: &Trust) -> Result<Option<Vec<Kept>>, Error> {
        let lists = self.files.lists();
        let Some(_lock) = files::try_lock(&files::above(&lists).join(LOCK))? else {
            return Ok(None);
        };
        let mut present = self.files.trust(&self.files.read_trust()?)?;
        let mut older = present.keep(trust).map_err(Error::file(&lists))?;
        let for_file = present.lists_for_file();
        older.retain(|kept| for_file.contains(&&kept.list));
        if !older.is_empty() {
            let content = List::to_pem(for_file).into_bytes();
            files::change(&[Step::Public(lists, content)])?;
        }
        Ok(Some(older))
    }

    fn about_own(&self, own: &Own, trust: &Trust, notices: &mut Notices) {
        let (now, until) = (notices.now, own.validity.until);
        let place = self.files.certificate.display();
        let another = another(&self.files, self.kind, own);
        let revoked = has_been_revoked(trust, &own.certificate.cert, self.kind, now);
        notices.daily(
            Topic::Revoked(own.serial.clone()),
            Level::ERROR,
            revoked,
            || format!("the certificate in {place} has been revoked. {another}"),
        );
        let ended = now >= until;
        notices.daily(
            Topic::Ended(own.serial.clone()),
            Level::ERROR,
            ended,
            || {
                format!(
                    "the certificate in {place} was valid until {}, and nobody accepts it any \
                     more. {another}",
                    utc(until)
                )
            },
        );
        let ends_soon = !ended && own.validity.ends_soon(now);
        notices.daily(
            Topic::Ends(own.serial.clone()),
            Level::WARN,
            ends_soon,
            || {
                format!(
                    "the certificate in {place} is only valid until {}. {another}",
                    utc(until)
                )
            },
        );
    }

    /// `needs_lists` says whether it is strange if there is none.
    fn about_trust(
        &self,
        believed: &Believed<S::Verifier>,
        needs_lists: bool,
        not_stored: Option<&Error>,
        notices: &mut Notices,
    ) {
        let now = notices.now;
        let (place, lists) = (&self.files.trusted, self.files.lists());
        let (place, lists) = (place.display(), lists.display());
        for ca in &believed.trust.cas {
            let id = Fingerprint::of(&ca.der);
            let until = ca.validity.until;
            let renew = "Where the CA is: netanvil-cli certs renew ca";
            let ended = now >= until;
            notices.daily(Topic::CaEnded(id), Level::ERROR, ended, || {
                format!(
                    "the CA {id} in {place} was valid until {}, and with it all that it has \
                     signed. {renew}",
                    utc(until)
                )
            });
            let ends_soon = !ended && ca.validity.ends_soon(now);
            notices.daily(Topic::CaEnds(id), Level::WARN, ends_soon, || {
                format!(
                    "the CA {id} in {place} is only valid until {}, and with it all that it has \
                     signed. {renew}",
                    utc(until)
                )
            });

            let is_missing = needs_lists && ca.list.is_none();
            notices.daily(Topic::NoList(id), Level::WARN, is_missing, || {
                format!(
                    "there is no list of the CA {id} in {lists}. So whatever it has revoked is \
                     still accepted here"
                )
            });
        }
        for CaWithoutList { id, name } in S::cas_without_list(&believed.verifier) {
            notices.daily(Topic::NoList(id), Level::WARN, needs_lists, || {
                format!(
                    "there is no list of the CA {id} in {lists}. Its name is {name:?}, and it is \
                     between a CA in {place} and a certificate that somebody uses. So whatever \
                     it has revoked is still accepted here. Add its newest list to that file"
                )
            });
        }
        for (ca, list) in believed.trust.lists_by_ca() {
            let is_kept = believed.kept.iter().any(|kept| kept.list == *list);
            // If somebody else is changing the files, there is another attempt soon.
            let not_stored = not_stored.filter(|_| is_kept);
            let topic = Topic::OldFile(list.id());
            notices.daily(topic, Level::ERROR, not_stored.is_some(), || {
                let why = not_stored.map(Error::to_string).unwrap_or_default();
                format!(
                    "the list of the CA {ca} in {lists} is older than the one in use, or missing, \
                     and cannot be replaced from here: {why}. Put the newest one there, as only \
                     that knows all revoked certificates after a restart"
                )
            });
            let has_no_room = believed.left_out.iter().any(|kept| kept.list == *list);
            notices.daily(Topic::LeftOut(list.id()), Level::WARN, has_no_room, || {
                format!(
                    "there is no room in {lists} for the list of the CA {ca}, so it only counts \
                     until the next start. This CA has been revoked itself, so that only matters \
                     if it has another certificate with the same key"
                )
            });
            let is_old = list.until().is_some_and(|until| now >= until);
            let topic = Topic::OldList(list.id());
            notices.daily(topic, Level::WARN, is_old, || {
                format!(
                    "the list of the CA {ca} in {lists} was to be replaced by {}. There is a \
                     new one where the CA is, after each certificate that it signs",
                    list.until().map(utc).unwrap_or_default()
                )
            });
        }
    }
}

/// How to get another certificate for these files, which now have this one.
fn another(files: &Files, kind: Kind, own: &Own) -> String {
    match files.dir(kind) {
        _ if own.is_login => {
            let dir = files::quoted(files::above(&files.certificate));
            format!("To log in again: netanvil-cli login --out {dir}")
        }
        Some(dir) => format!("For another one: {}", how_to_renew(kind, Some(dir))),
        None => "Replace it by another one".into(),
    }
}

/// The CAs for people, with what they have revoked. It is the same as before if they are.
fn describe(trust: &Trust) -> String {
    let cas = trust.cas.iter().map(|ca| match ca.list() {
        Some(list) => format!("CA {ca}, whose list is {list}"),
        None => format!("CA {ca}, which has no list"),
    });
    let others = trust.others.iter();
    let others = others.map(|list| format!("a list of the CA {}: {list}", list.name_of_ca()));
    // Their order depends on who has been here.
    let mut others: Vec<_> = others.collect();
    others.sort();
    cas.chain(others).collect::<Vec<_>>().join("; ")
}

impl Validity {
    /// Whether it is time for the next certificate.
    fn ends_soon(&self, now: SystemTime) -> bool {
        let life = self.until.duration_since(self.from).unwrap_or_default();
        let last = Lifetime::LAST_DAYS.as_duration().min(life / 3);
        self.until
            .checked_sub(last)
            .is_none_or(|start| now >= start)
    }
}

impl Files {
    /// How often those that are in use are read again. The documentation gives this, and is
    /// tested with it.
    pub const READ_AGAIN: Duration = Duration::from_secs(10);

    /// After this time without reading them to the end, a service trusts nobody.
    pub const LONGEST_LOOK: Duration = Duration::from_secs(2 * 60);

    /// For a service of this kind. Nobody can talk to it without a certificate of a
    /// CA that it trusts. What such a client may do is not decided here.
    pub fn server(&self, kind: Kind, clock: Clock) -> Result<Arc<ServerFiles>, Error> {
        self.server_beside(kind, clock, Elsewhere::usual())
    }

    /// The same on a machine that can have other keys there.
    pub(crate) fn server_beside(
        &self,
        kind: Kind,
        clock: Clock,
        elsewhere: Elsewhere,
    ) -> Result<Arc<ServerFiles>, Error> {
        // What a client has to be depends on what it wants.
        let live = Live::start(self, kind, kind, clock)?;
        Ok(Arc::new(ServerFiles { live, elsewhere }))
    }

    /// For a client of this kind. It only talks to services of the kind `server` with a
    /// certificate of a CA that it trusts.
    pub fn client(
        &self,
        kind: Kind,
        server: Kind,
        clock: Clock,
    ) -> Result<Arc<ClientFiles>, Error> {
        let live = Live::start(self, kind, server, clock)?;
        Ok(Arc::new(ClientFiles(live)))
    }
}

/// Both sides use the same versions and ciphers.
pub(crate) const HAS_CIPHERS: &str = "the provider has ciphers for the usual versions of TLS";

/// The files of a service while it runs.
pub struct ServerFiles {
    live: Live<ServerSide>,
    elsewhere: Elsewhere,
}

/// The side of a service whose clients have certificates.
pub(crate) struct ServerSide {
    pub config: Arc<ServerConfig>,
    trust: Arc<Trust>,
    clients: Arc<Clients>,
    pub until: SystemTime,
}

impl Side for ServerSide {
    const BELIEVES_THEM: bool = true;

    type Verifier = Clients;

    fn verifier(_: Kind, trust: &Trust) -> Result<Clients, String> {
        Clients::new(trust)
    }

    fn cas_without_list(clients: &Clients) -> Vec<CaWithoutList> {
        clients.cas_without_list()
    }

    fn new(trust: Arc<Trust>, clients: Arc<Clients>, own: &Own, clock: &Clock) -> Self {
        let mut config = ServerConfig::builder_with_details(provider(), Arc::new(clock.clone()))
            .with_safe_default_protocol_versions()
            .expect(HAS_CIPHERS)
            .with_client_cert_verifier(clients.clone())
            .with_cert_resolver(Arc::new(SingleCertAndKey::from(own.certificate.clone())));
        forget_everybody(&mut config);
        Self {
            config: Arc::new(config),
            trust,
            clients,
            until: own.validity.until,
        }
    }
}

impl ServerSide {
    /// The CAs between a trusted one and the certificate of a client that is still good.
    /// The error is for the client.
    pub fn between(
        &self,
        client: &[CertificateDer<'static>],
        now: SystemTime,
    ) -> Result<Vec<CertificateDer<'static>>, String> {
        let between = self.clients.between(client, unix_time(now)?);
        between.map_err(|e| what_has_changed(&e))
    }
}

/// A client that comes back would keep the certificate of its last visit, without another
/// look at it.
pub(crate) fn forget_everybody(config: &mut ServerConfig) {
    config.session_storage = Arc::new(NoServerSessionStorage {});
}

impl ServerFiles {
    /// See [`ClientFiles::refresh`].
    pub fn refresh(&self) -> Vec<Notice> {
        self.live.refresh()
    }

    /// The same as [`take_lists`](ServerTls::take_lists). Returns what people should
    /// know now.
    pub fn take(
        &self,
        lists: &str,
        client: &[CertificateDer<'static>],
    ) -> Result<Vec<Notice>, String> {
        let between = self.between(client)?;
        let (mut notices, is_new) = self.live.take(lists, &between)?;
        if is_new {
            notices.extend(self.refresh());
        }
        Ok(notices)
    }

    fn between(
        &self,
        client: &[CertificateDer<'static>],
    ) -> Result<Vec<CertificateDer<'static>>, String> {
        self.live.side().between(client, self.live.clock.now())
    }

    /// See [`ClientFiles::keep_fresh`].
    pub fn keep_fresh(self: &Arc<Self>) -> std::io::Result<()> {
        let who = format!("this {}", self.live.kind);
        keep_fresh(self, |files| &files.live.looks, Self::refresh, who)
    }
}

impl ServerTls for ServerFiles {
    fn kind(&self) -> Kind {
        self.live.kind
    }

    fn config(&self) -> Arc<ServerConfig> {
        self.live.side().config.clone()
    }

    fn needs_restart(&self) -> bool {
        still_looks(&self.live.read).is_err() || self.live.looks.have_failed()
    }

    fn check(&self, certificates: &[CertificateDer<'static>]) -> Result<(), Refused> {
        let is_fresh = self.live.is_kept_fresh();
        is_fresh.map_err(|why| Refused::unavailable(format!("this {} {why}", self.kind())))?;
        let checked = self.between(certificates);
        checked.map(drop).map_err(Refused::forbidden)
    }

    fn user(&self, _: &CertificateDer<'static>) -> Option<String> {
        // Nobody can log in at the CA of a cluster.
        None
    }

    fn until(&self) -> SystemTime {
        self.live.side().until
    }

    fn revocation_lists(&self, client: &[CertificateDer<'static>]) -> Vec<RevocationList> {
        // Whoever is not let in any more hears nothing about its CAs.
        let between = self.between(client).unwrap_or_default();
        self.live.side().trust.newest_lists(&between)
    }

    fn take_lists(&self, lists: &str, client: &[CertificateDer<'static>]) -> Result<(), String> {
        self.take(lists, client).map(log)
    }

    fn may_run_code(&self) -> Result<(), String> {
        let who = self.kind();
        match self.elsewhere.key_to_other_machines(&self.live.files) {
            Ok(None) => Ok(()),
            Ok(Some(key)) => Err(format!(
                "this {who} runs no plugins, because it can read the private key in {}. Whoever \
                 broke out of a plugin could use it, for example to control other machines. \
                 Remove it if nobody needs it, or let the {who} run as a user who cannot read \
                 it, see AN AGENT BESIDE A LEADER in netanvil-cli-certs(1)",
                key.display()
            )),
            Err(e) => Err(format!(
                "this {who} runs no plugins, because it cannot look for other private keys \
                 beside its own: {e}"
            )),
        }
    }
}

/// What to tell a client whose certificate was good when it connected.
fn what_has_changed(error: &rustls::Error) -> String {
    let time =
        |time: &UnixTime| timestamp(SystemTime::UNIX_EPOCH + Duration::from_secs(time.as_secs()));
    match error {
        rustls::Error::InvalidCertificate(CertificateError::Revoked) => {
            "your certificate has been revoked".into()
        }
        rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer) => {
            "this service does not trust the CA of your certificate any more".into()
        }
        rustls::Error::InvalidCertificate(CertificateError::ExpiredContext {
            time: now,
            not_after,
        }) => format!(
            "your certificate was valid until {}, and here it is {}",
            time(not_after),
            time(now)
        ),
        rustls::Error::NoCertificatesPresented => "a client certificate is required".into(),
        rustls::Error::InvalidCertificate(CertificateError::Other(why)) => {
            format!("your certificate does not count here any more: {why}")
        }
        e => format!("your certificate is not good any more: {e}"),
    }
}

/// The files of a client while it runs.
pub struct ClientFiles(Live<ClientSide>);

struct ClientSide {
    config: Arc<ClientConfig>,
    trust: Arc<Trust>,
    servers: Arc<Servers>,
    own: Own,
}

impl Side for ClientSide {
    const BELIEVES_THEM: bool = true;

    type Verifier = Servers;

    fn verifier(peer: Kind, trust: &Trust) -> Result<Servers, String> {
        Servers::new(peer, trust)
    }

    fn cas_without_list(servers: &Servers) -> Vec<CaWithoutList> {
        servers.cas_without_list()
    }

    fn new(trust: Arc<Trust>, servers: Arc<Servers>, own: &Own, clock: &Clock) -> Self {
        // Whom it accepts from now on has nothing to do with earlier connections.
        let servers = Arc::new(servers.afresh());
        let mut config = ClientConfig::builder_with_details(provider(), Arc::new(clock.clone()))
            .with_safe_default_protocol_versions()
            .expect(HAS_CIPHERS)
            .dangerous()
            .with_custom_certificate_verifier(servers.clone())
            .with_client_cert_resolver(Arc::new(SingleCertAndKey::from(own.certificate.clone())));
        config.resumption = Resumption::disabled();
        Self {
            config: Arc::new(config),
            trust,
            servers,
            own: own.clone(),
        }
    }
}

impl ClientFiles {
    /// Look at the files again, and take over what is new. Returns what people should
    /// know now.
    pub fn refresh(&self) -> Vec<Notice> {
        self.0.refresh()
    }

    /// Do this again and again for as long as somebody uses the files, and write the result
    /// to the log. See [`Files::READ_AGAIN`].
    pub fn keep_fresh(self: &Arc<Self>) -> std::io::Result<()> {
        let who = format!("this {}", self.0.kind);
        keep_fresh(self, |files| &files.0.looks, Self::refresh, who)
    }
}

impl ClientTls for ClientFiles {
    fn config(&self) -> Arc<ClientConfig> {
        let Live { side, clock, .. } = &self.0;
        let now = clock.now();
        let present = self.0.side();
        if present.servers.still_accepts_all(now) {
            return present.config.clone();
        }
        // The certificate of a server has ended, for example. So all of them have to
        // show theirs again.
        let mut side = side.write().unwrap();
        // Somebody else may have been faster.
        if !side.servers.still_accepts_all(now) {
            let (trust, servers) = (side.trust.clone(), side.servers.clone());
            *side = Arc::new(ClientSide::new(trust, servers, &side.own, clock));
        }
        side.config.clone()
    }

    fn needs_restart(&self) -> bool {
        still_looks(&self.0.read).is_err() || self.0.looks.have_failed()
    }

    fn until(&self) -> SystemTime {
        self.0.side().own.validity.until
    }

    fn now(&self) -> SystemTime {
        self.0.clock.now()
    }

    fn lasts(&self, time: Duration) -> Result<Option<String>, String> {
        self.0.is_kept_fresh()?;
        let side = self.0.side();
        let remedy = another(&self.0.files, self.0.kind, &side.own);
        let now = self.0.clock.now();
        lasts(self.0.kind, side.own.validity, now, time, &remedy)
    }

    fn server_lasts(&self, certificate: &[u8], time: Duration) -> Result<Option<String>, String> {
        let validity = Validity::of(&certificate.into())?;
        let (now, peer) = (self.0.clock.now(), self.0.peer);
        let next = how_to_renew(peer, None);
        let remedy = format!("For the next one, on its machine: {next}");
        let known = lasts(peer, validity, now, time, &remedy)?;
        let ends_soon = validity.ends_soon(now);
        Ok(known.or_else(|| ends_soon.then(|| only_until(validity, &remedy))))
    }

    fn server_until(&self, certificate: &[u8]) -> Result<SystemTime, String> {
        Validity::of(&certificate.into()).map(|validity| validity.until)
    }

    fn name(&self) -> Name {
        let mark = self.0.side().own.mark.clone();
        mark.expect("no client starts without one").name
    }

    fn revocation_lists(&self) -> (Vec<RevocationList>, String) {
        let side = self.0.side();
        // Whoever gets them sees the same certificates.
        let between = &side.own.certificate.cert[1..];
        let trust = &side.trust;
        (trust.newest_lists(between), trust.lists_for_others(between))
    }
}

fn only_until(validity: Validity, remedy: &str) -> String {
    let until = utc(validity.until);
    format!("its certificate is only valid until {until}. {remedy}")
}

/// Whether a certificate is good for as long as this takes from now on. The `remedy`
/// says how to get another one.
fn lasts(
    kind: Kind,
    validity: Validity,
    now: SystemTime,
    time: Duration,
    remedy: &str,
) -> Result<Option<String>, String> {
    if now
        .checked_add(time)
        .is_some_and(|end| end <= validity.until)
    {
        return Ok(None);
    }
    let only_until = only_until(validity, remedy);
    match time > Lifetime::longest(kind).as_duration() {
        // It can be replaced in the meantime. It has to be.
        true => Ok(Some(format!(
            "{only_until}. No certificate lasts as long as this test, so replace it while the \
             test runs"
        ))),
        false => Err(format!("{only_until}. The test would take longer")),
    }
}

/// Write them to the log.
pub fn log(notices: Vec<Notice>) {
    for Notice { level, text } in notices {
        match level {
            Level::ERROR => tracing::error!("{text}"),
            Level::WARN => tracing::warn!("{text}"),
            _ => tracing::info!("{text}"),
        }
    }
}

/// Whether somebody still looks at the files behind this lock. An error in the program can
/// end that.
pub(crate) fn still_looks<T>(read: &Mutex<T>) -> Result<(), String> {
    match read.is_poisoned() {
        false => Ok(()),
        true => Err(ENDED_BY_AN_ERROR.into()),
    }
}

/// See [`ClientFiles::keep_fresh`]. `who` is what the log calls the program, as in "this
/// agent".
pub fn keep_fresh<T: Send + Sync + 'static>(
    files: &Arc<T>,
    looks: fn(&T) -> &Looks,
    refresh: fn(&T) -> Vec<Notice>,
    who: String,
) -> std::io::Result<()> {
    look_every(Files::READ_AGAIN, files, looks, refresh, who)
}

/// The same with another pause between two looks.
fn look_every<T: Send + Sync + 'static>(
    pause: Duration,
    files: &Arc<T>,
    looks: fn(&T) -> &Looks,
    refresh: fn(&T) -> Vec<Notice>,
    who: String,
) -> std::io::Result<()> {
    // What is wrong with them can be the reason for whatever goes wrong next, so it is in the
    // log before that.
    log(refresh(files));
    looks(files).watch();
    let watched = Arc::downgrade(files);
    let failing = Failing {
        files: watched.clone(),
        looks,
    };
    let whose = who.clone();
    let thread = |name: &str| std::thread::Builder::new().name(name.into());
    thread("certificates").spawn(move || {
        // All of it, as it notes the end of the looks if this thread ends by an error.
        let failing = failing;
        loop {
            std::thread::sleep(pause);
            let Some(files) = failing.files.upgrade() else {
                return;
            };
            look(looks(&files), &whose, || refresh(&files));
        }
    })?;
    let mut watch = Watch::default();
    let watching = move || loop {
        std::thread::sleep(pause);
        let Some(files) = watched.upgrade() else {
            return;
        };
        if let Some(why) = watch.look(looks(&files), Instant::now()) {
            tracing::error!("{who} {why}");
        }
    };
    thread("looks").spawn(watching).map(drop)
}

/// One look of this program, with what it finds in the log. It has not ended if the program
/// fails on the way.
fn look(looks: &Looks, who: &str, refresh: impl FnOnce() -> Vec<Notice>) {
    looks.begin(Instant::now());
    log(refresh());
    let took = looks.end(Instant::now());
    if let Some(took) = took.filter(|took| *took > looks.longest) {
        let took = took.as_secs();
        tracing::info!("{who} can look at its files again, after {took} seconds");
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::{fs, io};

    use rustls::pki_types::pem::PemObject;

    use super::*;
    use crate::{Ca, Dir, Scope};

    /// The machine with the CA of a cluster, which is also an agent and a leader of it.
    fn cluster(tmp: &tempfile::TempDir, name: &str) -> Dir {
        let dir = Dir::at(tmp.path().join(name));
        let now = SystemTime::now();
        let ca = Ca::new(Scope::Cluster, now).unwrap();
        dir.init(&ca, &[Kind::Agent, Kind::Leader], now).unwrap();
        dir
    }

    /// Somebody can put it there after the files were read.
    #[test]
    fn a_newer_list_is_not_replaced_by_the_one_in_use() {
        let tmp = tempfile::tempdir().unwrap();
        let [ours, other] = ["ours", "other"].map(|name| cluster(&tmp, name));
        let of_ca = |dir: &Dir| fs::read_to_string(dir.of_ca().join("crl.pem")).unwrap();
        let cas = [&ours, &other].map(|dir| fs::read_to_string(dir.trusted()).unwrap());
        fs::write(ours.trusted(), cas.concat()).unwrap();
        fs::write(ours.revoked(), of_ca(&ours) + &of_ca(&other)).unwrap();
        let clock = Clock::new(SystemTime::now);
        let agent = ours.files(Kind::Agent);
        let agent = agent
            .server_beside(Kind::Agent, clock, Elsewhere::default())
            .unwrap();

        let revoke = |dir: &Dir| {
            let ca = dir.ca().unwrap();
            let serial = Serial::from_bytes(&[1; 20]);
            dir.revoke(&ca, &[serial], SystemTime::now()).unwrap()
        };
        let mut in_use = Trust::clone(&agent.live.side().trust);
        assert_eq!(in_use.take(&revoke(&other), &[]), Ok(Taken::Yes));
        revoke(&ours);
        assert_eq!(agent.live.store(&in_use).unwrap().unwrap().len(), 1);
        let newest = of_ca(&ours) + &of_ca(&other);
        assert_eq!(fs::read_to_string(ours.revoked()).unwrap(), newest);
    }

    /// Otherwise a program that ends at once could keep the reason for itself.
    #[test]
    fn whoever_uses_files_first_hears_what_is_wrong_with_them() {
        let tmp = tempfile::tempdir().unwrap();
        let cluster = cluster(&tmp, "cluster");
        let looks: Arc<Mutex<Vec<_>>> = Arc::default();
        let clock = {
            let looks = looks.clone();
            Clock::new(move || {
                looks.lock().unwrap().push(std::thread::current().id());
                SystemTime::now()
            })
        };
        let agent = cluster.files(Kind::Agent);
        let agent = agent.server_beside(Kind::Agent, clock.clone(), Elsewhere::default());
        let leader = cluster.files(Kind::Leader);
        let leader = leader.client(Kind::Leader, Kind::Agent, clock);
        let (agent, leader) = (agent.unwrap(), leader.unwrap());
        let watch: [&dyn Fn() -> std::io::Result<()>; 2] =
            [&|| agent.keep_fresh(), &|| leader.keep_fresh()];
        for watch in watch {
            looks.lock().unwrap().clear();
            watch().unwrap();
            let looks = looks.lock().unwrap();
            assert!(looks.contains(&std::thread::current().id()));
        }
    }

    /// A disk in the network can stop answering.
    #[test]
    fn a_look_at_the_files_that_does_not_end_is_noticed() {
        let tmp = tempfile::tempdir().unwrap();
        let cluster = cluster(&tmp, "cluster");
        let clock = Clock::new(SystemTime::now);
        let agent = || {
            let files = cluster.files(Kind::Agent);
            let agent = files.server_beside(Kind::Agent, clock.clone(), Elsewhere::default());
            agent.unwrap()
        };
        let leader = || {
            let files = cluster.files(Kind::Leader);
            let leader = files.client(Kind::Leader, Kind::Agent, clock.clone());
            leader.unwrap()
        };
        let looking = |looks: &Looks| *looks.looking();
        let (watched_agent, watched_leader) = (agent(), leader());
        watched_agent.keep_fresh().unwrap();
        watched_leader.keep_fresh().unwrap();
        for watched in [&watched_agent.live.looks, &watched_leader.0.looks] {
            assert_ne!(looking(watched), Looking::Unwatched);
        }

        // Without the threads, so that only this test looks.
        let (agent, leader) = (agent(), leader());
        let certificate = fs::read(cluster.certificate(Kind::Leader)).unwrap();
        let shown = [CertificateDer::from_pem_slice(&certificate).unwrap()];
        let asked = || agent.check(&shown).map_err(|refused| refused.error);
        let both = || [asked(), leader.lasts(Duration::ZERO).map(drop)];
        let look = || (agent.refresh(), leader.refresh());
        look();
        let looks = [&agent.live.looks, &leader.0.looks];
        // Nobody has promised to do so again.
        assert_eq!(looks.map(looking), [Looking::Unwatched; 2]);
        assert_eq!(both(), [Ok(()), Ok(())]);
        let long_ago = Instant::now().checked_sub(Files::LONGEST_LOOK + Duration::from_secs(1));
        let long_ago = long_ago.expect("a machine that has run for more than 2 minutes");
        for looks in looks {
            looks.watch();
            // As after a pause of the whole program between two looks.
            looks.begin(long_ago);
            looks.end(long_ago);
            assert_eq!(looks.check(Instant::now()), Ok(()));
            looks.begin(long_ago);
        }
        for (error, who) in both().into_iter().zip(["this agent has", "has"]) {
            let error = error.unwrap_err();
            let expected = format!("{who} not been able to look at its files for ");
            let seconds = error
                .strip_prefix(&expected)
                .and_then(|rest| rest.split(' ').next());
            let seconds = seconds.and_then(|seconds| seconds.parse::<u64>().ok());
            // At least that, however long this test has taken so far.
            let longest = Files::LONGEST_LOOK.as_secs();
            assert!(seconds.is_some_and(|seconds| seconds > longest), "{error}");
        }
        // That does not repair a disk.
        assert!(!agent.needs_restart() && !leader.needs_restart());
        for looks in looks {
            assert!(looks.end(Instant::now()).unwrap() > Files::LONGEST_LOOK);
        }
        assert_eq!(both(), [Ok(()), Ok(())]);
        // An error in the program does, wherever it has ended the looks.
        for looks in looks {
            looks.fail();
        }
        assert!(agent.needs_restart() && leader.needs_restart());
    }

    /// A pause of the whole program comes almost always between two looks. Only one that
    /// has begun and not ended counts, from its beginning.
    #[test]
    fn a_look_counts_from_its_beginning_until_its_end() {
        let looks = Looks::default();
        let start = Instant::now();
        let limit = Files::LONGEST_LOOK;
        let at = |after: Duration| start + after;
        looks.begin(start);
        // Nobody has promised to look again and again.
        assert_eq!(looks.check(at(limit * 10)), Ok(()));
        looks.watch();
        looks.begin(start);
        assert_eq!(looks.end(at(limit)), Some(limit));
        assert_eq!(looks.end(at(limit)), None);
        assert_eq!(looks.check(at(limit * 10)), Ok(()));
        looks.begin(at(limit * 10));
        // Another one does not begin while one is under way.
        looks.begin(at(limit * 11));
        assert_eq!(looks.check(at(limit * 11)), Ok(()));
        let error = looks
            .check(at(limit * 11 + Duration::from_secs(1)))
            .unwrap_err();
        let seconds = limit.as_secs() + 1;
        assert!(
            error.starts_with(&format!(
                "has not been able to look at its files for {seconds} seconds"
            )),
            "{error}"
        );
        looks.end(at(limit * 12));
        assert_eq!(looks.check(at(limit * 20)), Ok(()));
    }

    /// Then nobody can say any more what is revoked.
    #[test]
    fn a_look_that_fails_on_the_way_does_not_end() {
        let looks = Looks::default();
        looks.watch();
        let failed = std::panic::catch_unwind(|| {
            look(&looks, "this program", || panic!("an error in the program"));
        });
        assert!(failed.is_err());
        let Looking::Since(began) = *looks.looking() else {
            panic!("{:?}", *looks.looking());
        };
        let later = began + Files::LONGEST_LOOK + Duration::from_secs(1);
        assert!(looks.check(later).is_err());
        look(&looks, "this program", Vec::new);
        assert_eq!(*looks.looking(), Looking::Waits);
    }

    #[test]
    fn a_thread_that_ends_by_an_error_is_noticed() {
        let looks = Arc::new(Looks::default());
        looks.watch();
        let failing = |looks: &Arc<Looks>| Failing {
            files: Arc::downgrade(looks),
            looks: |looks| looks,
        };
        let ends = failing(&looks);
        std::thread::spawn(move || drop(ends)).join().unwrap();
        assert_eq!(looks.check(Instant::now()), Ok(()));
        let fails = failing(&looks);
        let thread = std::thread::spawn(move || {
            let _fails = fails;
            panic!("an error in the program");
        });
        thread.join().unwrap_err();
        assert_eq!(looks.check(Instant::now()), Err(ENDED_BY_AN_ERROR.into()));
    }

    /// The log says so once for each look that does not end, and once when nobody looks
    /// any more.
    #[test]
    fn a_look_that_does_not_end_is_in_the_log_once() {
        let looks = Looks::default();
        let mut watch = Watch::default();
        let start = Instant::now();
        let late = |began: Instant| began + Files::LONGEST_LOOK + Duration::from_secs(1);
        looks.watch();
        looks.begin(start);
        assert_eq!(watch.look(&looks, start + Files::LONGEST_LOOK), None);
        let said = watch.look(&looks, late(start)).unwrap();
        assert!(said.starts_with("has not been able to look"), "{said}");
        assert_eq!(watch.look(&looks, late(late(start))), None);
        looks.end(late(start));
        assert_eq!(watch.look(&looks, late(late(start))), None);
        let again = late(start);
        looks.begin(again);
        assert!(watch.look(&looks, late(again)).is_some());
        looks.fail();
        assert_eq!(
            watch.look(&looks, late(again)),
            Some(ENDED_BY_AN_ERROR.into())
        );
        assert_eq!(watch.look(&looks, late(late(again))), None);
    }

    /// Others choose what some of them are about, and there is no end to that.
    #[test]
    fn what_was_said_is_only_remembered_as_long_as_it_matters() {
        let every_day = Topic::OnlyByHand(Fingerprint::of(&[1]));
        let once = Topic::OfAnotherCa(Serial::from_bytes(&[1]));
        let start = SystemTime::now();
        let mut said = HashMap::new();
        let mut notices = Notices::new(&mut said, start);
        notices.daily(every_day.clone(), Level::WARN, true, String::new);
        notices.once(once.clone(), Level::WARN, true, String::new);
        assert_eq!(notices.new.len(), 2);
        let minute = Duration::from_secs(60);
        for (now, remembered) in [
            (start + DAY - minute, vec![&every_day, &once]),
            // Somebody has set the clock back.
            (start - minute, vec![&once]),
        ] {
            let mut said = said.clone();
            Notices::new(&mut said, now);
            assert_eq!(said.len(), remembered.len());
            assert!(remembered.iter().all(|topic| said.contains_key(topic)));
        }
        Notices::new(&mut said, start + DAY);
        assert_eq!(said.into_keys().collect::<Vec<_>>(), [once]);
    }

    /// Files at which each look lasts until the test says what it finds.
    struct Held {
        looks: Looks,
        begun: Sender<()>,
        found: Mutex<Receiver<Notice>>,
    }

    impl Held {
        fn refresh(&self) -> Vec<Notice> {
            if *self.looks.looking() == Looking::Unwatched {
                // Before there is a thread for that.
                return Vec::new();
            }
            self.begun.send(()).unwrap();
            let found = self.found.lock().unwrap().recv();
            vec![found.expect("an error in the program")]
        }
    }

    /// The log, with what the looks were doing when each line was written.
    #[derive(Clone)]
    struct Log {
        lines: Arc<Mutex<Vec<(String, Looking)>>>,
        held: Weak<Held>,
    }

    impl Log {
        /// What the looks were doing at the first line of this level with these words.
        fn at(&self, level: Level, words: &str) -> Option<Looking> {
            let lines = self.lines.lock().unwrap();
            let is_it = |line: &str| line.contains(&format!(" {level} ")) && line.contains(words);
            let line = lines.iter().find(|(line, _)| is_it(line));
            line.map(|(_, looking)| *looking)
        }
    }

    impl io::Write for Log {
        fn write(&mut self, line: &[u8]) -> io::Result<usize> {
            if let Some(held) = self.held.upgrade() {
                let line = String::from_utf8_lossy(line).into_owned();
                let looking = *held.looks.looking();
                self.lines.lock().unwrap().push((line, looking));
            }
            Ok(line.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// With both threads, and in the words that people find in the log.
    #[test]
    fn a_program_says_what_has_become_of_its_looks() {
        let (begun, begins) = mpsc::channel();
        let (finds, found) = mpsc::channel();
        let held = Arc::new(Held {
            looks: Looks {
                // Each of them takes longer.
                longest: Duration::ZERO,
                ..Looks::default()
            },
            begun,
            found: Mutex::new(found),
        });
        let log = Log {
            lines: Arc::default(),
            held: Arc::downgrade(&held),
        };
        let writer = log.clone();
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .init();
        let patience = Duration::from_secs(60);
        let until = |is_so: &dyn Fn() -> bool| {
            let begun = Instant::now();
            while !is_so() {
                assert!(begun.elapsed() < patience, "{:?}", log.lines);
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let check = || held.looks.check(Instant::now());

        let pause = Duration::from_millis(1);
        // No other test has this name in the log.
        let who = "a program with all its looks".to_string();
        look_every(pause, &held, |held| &held.looks, Held::refresh, who).unwrap();
        begins.recv_timeout(patience).unwrap();
        let first = *held.looks.looking();
        let late = "a program with all its looks has not been able to look at its files for ";
        until(&|| log.at(Level::ERROR, late).is_some());
        assert!(check().unwrap_err().starts_with("has not been able to"));

        // It is not over before people can read what it has found.
        let text = "this is new".to_string();
        let level = Level::WARN;
        finds.send(Notice { level, text }).unwrap();
        begins.recv_timeout(patience).unwrap();
        assert_eq!(log.at(level, "this is new"), Some(first));
        let again = "a program with all its looks can look at its files again, after ";
        assert_eq!(log.at(Level::INFO, again), Some(Looking::Waits));

        drop(finds);
        until(&|| check() == Err(ENDED_BY_AN_ERROR.into()));
        let ended = format!("a program with all its looks {ENDED_BY_AN_ERROR}");
        until(&|| log.at(Level::ERROR, &ended).is_some());

        // Nobody looks at files that nobody uses.
        let left = Arc::downgrade(&held);
        drop(held);
        until(&|| left.strong_count() == 0);
    }

    /// Its own files can be in several directories.
    #[test]
    fn a_service_looks_for_keys_beside_each_of_its_files() {
        let tmp = tempfile::tempdir().unwrap();
        let cluster = cluster(&tmp, "cluster");
        let usual = cluster.files(Kind::Agent);
        let elsewhere = |path: PathBuf, dir: &str| {
            let dir = tmp.path().join(dir);
            fs::create_dir(&dir).unwrap();
            let copy = dir.join(path.file_name().unwrap());
            fs::copy(path, &copy).unwrap();
            copy
        };
        let files = Files {
            trusted: elsewhere(usual.trusted, "a"),
            certificate: elsewhere(usual.certificate, "b"),
            key: elsewhere(usual.key, "c"),
        };
        let clock = Clock::new(SystemTime::now);
        let agent = files
            .server_beside(Kind::Agent, clock, Elsewhere::default())
            .unwrap();
        for dir in ["a", "b", "c"] {
            assert_eq!(agent.may_run_code(), Ok(()));
            let key = tmp.path().join(dir).join("leader.key");
            fs::copy(cluster.key(Kind::Leader), &key).unwrap();
            let why = agent.may_run_code().unwrap_err();
            assert!(why.contains(key.to_str().unwrap()), "{why}");
            fs::remove_file(key).unwrap();
        }
    }
}
