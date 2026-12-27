//! A record of who has changed something, and of whom a service has refused.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use axum::extract::{RawPathParams, Request};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use axum::{Extension, RequestExt};
use rustls::CertificateError;
use serde::Serialize;
use time::OffsetDateTime;
use tokio::time::Instant;

use crate::access::{Client, Needed, Person};
use crate::changes::Changes;
use crate::door::LOGIN_PATH;
use crate::limits::network;
use crate::{Kind, Name, Permission, Refused, Serial, Service, Who};

/// Where a service writes down each change and who has made it, and whom it has
/// refused. That is always the log of the program, and maybe a file as well.
///
/// Refusals and signals can come in any number. So the first one has its line at once.
/// If the same happens again within [`Audit::PAUSE`], then the last one of those has a
/// line at the end of that time, or of the runtime, with the number of the others. Refused
/// logins from one network are always the same, as they can come from anybody.
#[derive(Clone, Default)]
pub struct Audit(Arc<Inner>);

#[derive(Default)]
struct Inner {
    /// Nobody else writes to it meanwhile.
    file: Option<Mutex<PathBuf>>,
    /// What has had a line within the last [`Audit::PAUSE`], and the last time that the
    /// same has happened since then.
    repeated: Mutex<Repeated>,
    logins: Changes,
}

type Repeated = HashMap<Again, Option<(Event, Occurrence)>>;

/// What counts as the same again.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Again {
    Event(Box<Event>),
    /// What one person does beyond [`Audit::DIFFERENT`]. Without a permission, all that was
    /// refused.
    OneOfMany(Option<Person>, Option<Permission>),
    /// From this network, or from anywhere if there are too many of them.
    RefusedLogin(Option<IpAddr>),
}

/// By this, a log can tell the lines of an [`Audit`] from all others. It has to write all
/// of them.
pub const AUDIT_TARGET: &str = "netanvil_serve::audit";

/// What an answer is about, if the path of the request does not say so. A handler adds
/// it to its answer with [`axum::Extension`].
#[derive(Debug, Clone)]
pub enum About {
    /// The ID of a test.
    Test(String),
    /// The name of a signal.
    Signal(String),
    /// Nothing is different now, although the request was all right. So it has no line, and
    /// does not count as a change.
    Nothing,
}

impl About {
    /// For a route that can be asked to do what is already done.
    pub fn nothing_unless(has_changed: bool) -> Option<Extension<Self>> {
        (!has_changed).then_some(Extension(Self::Nothing))
    }
}

/// Somebody who has just proven who he is, and gets a certificate.
#[derive(Debug, Clone, Copy)]
pub struct LoggedIn<'a> {
    pub who: &'a Who,
    pub kind: Kind,
    /// How he has proven it, and who he is for that method.
    pub method: &'a str,
    pub subject: &'a str,
}

impl Audit {
    /// How long the same has no other line. The documentation gives this and the next
    /// ones, and is tested with them.
    pub const PAUSE: Duration = Duration::from_secs(60);

    /// So many different events of one person are told apart within that time, however many
    /// certificates he has. Beyond them, all refusals are the same, and so are all signals.
    pub const DIFFERENT: usize = 100;

    /// So many bytes a text can have in a line that a client has written. A real path is
    /// shorter.
    pub const LONGEST_TEXT: usize = 100;

    /// The same for the reason of a refused login, which can repeat what the client has sent.
    pub const LONGEST_REASON: usize = 500;

    /// So long is a line about a signal or a refusal at most, in bytes.
    pub const LONGEST_LINE: usize = 870;

    /// From so many networks, refused logins are told apart within that time. Everybody
    /// can send one, so there have to be fewer lines than somebody could cause.
    const NETWORKS: usize = 100;

    /// Also append each line to this file. It exists afterwards, and is opened again
    /// for each line, so that it can be moved away at any time.
    pub fn to(file: PathBuf) -> io::Result<Self> {
        open(&file)?;
        Ok(Self(Arc::new(Inner {
            file: Some(file.into()),
            repeated: Mutex::default(),
            logins: Changes::default(),
        })))
    }

    /// Write down what has become of a request, if it is one of those that matter.
    pub(crate) fn record(&self, asked: &Asked, answer: &Response) {
        let status = answer.status();
        let now = || Occurrence::now(asked.client.address);
        match weight(asked.needed.get(), answer) {
            Weight::Always => self.0.write(&asked.event(answer), &now()),
            Weight::Sometimes => self.write_some(asked.event(answer), now()),
            Weight::Never => tracing::debug!("{} {}: {status}", asked.method, asked.path),
        }
    }

    /// Write down that somebody got no connection, if a certificate is the reason. It
    /// does not become known which one. From wherever they come, they are the same.
    pub(crate) fn record_no_connection(&self, address: SocketAddr, error: &io::Error) {
        let error = error.get_ref().and_then(|e| e.downcast_ref());
        if let Some(why) = error.and_then(about_certificate) {
            let event = Event {
                error: Some(why.into()),
                ..Event::default()
            };
            // There are only a few reasons, so nobody can fill the disk with these.
            let again = Again::Event(event.clone().into());
            let repeated = self.0.repeated.lock().unwrap();
            self.write_first_and_last(repeated, again, event, Occurrence::now(address));
        }
    }

    /// Write down that somebody gets a certificate. If this is an error, it may not be on
    /// the disk, or he has had too many, and nobody may get that certificate.
    pub fn record_login(&self, client: SocketAddr, login: &LoggedIn) -> io::Result<()> {
        let event = Event {
            name: Some(login.who.name.clone()),
            user: login.who.user.clone(),
            kind: Some(login.kind.as_str()),
            serial: Some(login.who.serial.clone()),
            proof: Some(Proof {
                method: login.method.into(),
                subject: login.subject.into(),
            }),
            status: Some(StatusCode::OK.as_u16()),
            ..Event::login()
        };
        self.0.count_login(&event)?;
        let line = event.line(&Occurrence::now(client));
        if let Some(file) = self.0.append(&line)? {
            // This can take a while, and others have something to write as well.
            file.sync_data().map_err(|e| self.0.cannot_write(e))?;
        }
        event.show(&line);
        Ok(())
    }

    /// Write down that somebody could not log in, and why. What he has sent has to be quoted
    /// in that. Has to be called in a tokio runtime.
    pub fn record_refused_login(&self, client: SocketAddr, answer: &Refused, why: &str) {
        let event = Event {
            status: Some(answer.status.as_u16()),
            error: Some(shortened(why, Self::LONGEST_REASON)),
            ..Event::login()
        };
        let repeated = self.0.repeated.lock().unwrap();
        let mut again = Again::RefusedLogin(Some(network(client.ip())));
        if !repeated.contains_key(&again) {
            let others = repeated.keys();
            let others = others.filter(|other| matches!(other, Again::RefusedLogin(Some(_))));
            if others.count() >= Self::NETWORKS {
                again = Again::RefusedLogin(None);
            }
        }
        self.write_first_and_last(repeated, again, event, Occurrence::now(client));
    }

    /// Has to be called in a tokio runtime.
    fn write_some(&self, event: Event, now: Occurrence) {
        let repeated = self.0.repeated.lock().unwrap();
        let mut again = Again::Event(event.clone().into());
        if repeated.contains_key(&again) {
            return self.write_first_and_last(repeated, again, event, now);
        }
        let person = event.person();
        let is_other = |other: &&Again| matches!(other, Again::Event(e) if e.person() == person);
        if repeated.keys().filter(is_other).count() < Self::DIFFERENT {
            return self.write_first_and_last(repeated, again, event, now);
        }
        let was_refused = event.status == Some(StatusCode::FORBIDDEN.as_u16());
        let permission = event.permission.filter(|_| !was_refused);
        again = Again::OneOfMany(person, permission);
        self.write_first_and_last(repeated, again, event.one_of_many(), now);
    }

    fn write_first_and_last(
        &self,
        mut repeated: MutexGuard<Repeated>,
        again: Again,
        event: Event,
        now: Occurrence,
    ) {
        match repeated.get_mut(&again) {
            Some(last) => {
                let left_out = last.take().map_or(0, |(_, last)| last.left_out + 1);
                *last = Some((event, Occurrence { left_out, ..now }));
            }
            None => {
                repeated.insert(again.clone(), None);
                drop(repeated);
                self.0.write(&event, &now);
                tokio::spawn(self.clone().write_last(again));
            }
        }
    }

    /// Write down the last one of each pause, until there is none.
    async fn write_last(self, again: Again) {
        loop {
            tokio::time::sleep(Self::PAUSE).await;
            let last = {
                let mut repeated = self.0.repeated.lock().unwrap();
                let last = repeated.get_mut(&again).and_then(Option::take);
                if last.is_none() {
                    repeated.remove(&again);
                }
                last
            };
            match last {
                Some((event, last)) => self.0.write(&event, &last),
                None => return,
            }
        }
    }
}

impl Inner {
    /// Each login has a line, so there cannot be any number of them.
    fn count_login(&self, login: &Event) -> io::Result<()> {
        let Some(person) = login.person() else {
            return Ok(());
        };
        let most = Service::MAX_LOGINS;
        let counted = self.logins.begin(&person, most, Instant::now());
        counted.map_err(|_| {
            let period = Service::CHANGES_PERIOD.as_secs();
            let error = format!("there were {most} within {period} seconds, and cannot be more");
            io::Error::new(io::ErrorKind::QuotaExceeded, error)
        })
    }

    fn write(&self, event: &Event, occurrence: &Occurrence) {
        let line = event.line(occurrence);
        event.show(&line);
        if let Err(e) = self.append(&line) {
            tracing::error!("{e}");
        }
    }

    /// Add a line to the file, if there is one.
    fn append(&self, line: &str) -> io::Result<Option<File>> {
        let Some(path) = &self.file else {
            return Ok(None);
        };
        let written = append(&path.lock().unwrap(), line);
        written.map(Some).map_err(|e| self.cannot_write(e))
    }

    fn cannot_write(&self, error: io::Error) -> io::Error {
        let path = self.file.as_ref().map(|path| path.lock().unwrap().clone());
        let path = path.unwrap_or_default();
        let text = format!("cannot write to the audit log {}: {error}", path.display());
        io::Error::new(error.kind(), text)
    }
}

impl Drop for Inner {
    /// Write what still waits. The tasks that wait with it are gone.
    fn drop(&mut self) {
        let repeated = std::mem::take(&mut self.repeated);
        for (event, last) in repeated
            .into_inner()
            .unwrap_or_default()
            .into_values()
            .flatten()
        {
            self.write(&event, &last);
        }
    }
}

fn open(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.append(true).create(true).mode(0o600).open(path)
}

fn append(path: &Path, line: &str) -> io::Result<File> {
    let mut file = open(path)?;
    // Of the last one, a full disk may have taken only the beginning.
    let start = if ends_within_a_line(path) { "\n" } else { "" };
    file.write_all(format!("{start}{line}\n").as_bytes())?;
    Ok(file)
}

/// Not if that is unknown: it is only about how a file looks that may be a device, or
/// that we may not read.
fn ends_within_a_line(path: &Path) -> bool {
    let last = || {
        let mut file = File::open(path)?;
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        file.read_exact(&mut last)?;
        io::Result::Ok(last)
    };
    last().is_ok_and(|last| last != *b"\n")
}

enum Weight {
    Always,
    Sometimes,
    Never,
}

fn weight(needed: Option<Permission>, answer: &Response) -> Weight {
    let status = answer.status();
    if status == StatusCode::FORBIDDEN {
        return Weight::Sometimes;
    }
    // An error of the service itself can come after the change.
    if !status.is_success() && !status.is_server_error() {
        return Weight::Never;
    }
    match answer.extensions().get() {
        Some(About::Nothing) => Weight::Never,
        _ => weight_of_success(needed),
    }
}

fn weight_of_success(needed: Option<Permission>) -> Weight {
    use Permission::*;
    match needed {
        Some(SubmitTest | SubmitPlugin | ControlOwnTests | ControlAnyTest) => Weight::Always,
        // A program sends one every few seconds.
        Some(PushSignal) => Weight::Sometimes,
        // An agent writes down itself which leader runs which test on it.
        Some(ReadMetrics | ReadTests | DriveAgent) | None => Weight::Never,
    }
}

/// Whether a change with this permission is written down, at least the first one of many.
pub(crate) fn is_recorded(needed: Permission) -> bool {
    !matches!(weight_of_success(Some(needed)), Weight::Never)
}

/// Whether every change with this permission has a line.
pub(crate) fn is_change(needed: Permission) -> bool {
    matches!(weight_of_success(Some(needed)), Weight::Always)
}

/// Whether that has changed something, as far as the answer says.
pub(crate) fn has_changed(needed: Permission, answer: &Response) -> bool {
    matches!(weight(Some(needed), answer), Weight::Always)
}

/// What was wrong with a client, if it was the certificate. The words are always the
/// same, so that repetitions can be counted.
fn about_certificate(error: &rustls::Error) -> Option<&'static str> {
    use CertificateError::*;
    let error = match error {
        rustls::Error::NoCertificatesPresented => return Some("there was no certificate"),
        rustls::Error::InvalidCertificate(error) => error,
        _ => return None,
    };
    Some(match error {
        Expired | ExpiredContext { .. } => "the certificate has ended",
        NotValidYet | NotValidYetContext { .. } => "the certificate is not valid yet",
        Revoked => "the certificate has been revoked",
        UnknownIssuer | BadSignature => "the certificate comes from another CA",
        InvalidPurpose | InvalidPurposeContext { .. } => "the certificate is not for a client",
        Other(_) => {
            "its CA is not valid now, nobody knows whether it was revoked, or too many others came \
             with it"
        }
        _ => "the certificate is not valid",
    })
}

/// What a client wants.
pub(crate) struct Asked {
    pub client: Arc<Client>,
    pub needed: Needed,
    method: Method,
    path: String,
    test: Option<String>,
}

impl Asked {
    /// What the route `needs` is unknown if there is none.
    pub async fn new(
        client: Arc<Client>,
        needs: Option<Permission>,
        request: &mut Request,
    ) -> Self {
        let needed = Needed::new(needs);
        request.extensions_mut().insert(needed.clone());
        let params = request.extract_parts::<RawPathParams>().await.ok();
        let mut params = params.iter().flatten();
        let id = params.find(|(name, _)| *name == "id");
        Self {
            test: id.map(|(_, id)| id.into()),
            client,
            needed,
            method: request.method().clone(),
            path: request.uri().path().into(),
        }
    }

    fn event(&self, answer: &Response) -> Event {
        let caller = self.client.caller.as_ref().ok();
        let of_answer = answer.extensions();
        let (test, signal) = match of_answer.get() {
            Some(About::Test(id)) => (Some(id), None),
            Some(About::Signal(name)) => (None, Some(name)),
            Some(About::Nothing) | None => (None, None),
        };
        let text = |text: &str| shortened(text, Audit::LONGEST_TEXT);
        Event {
            name: caller.map(|caller| caller.who().name.clone()),
            user: caller.and_then(|caller| caller.who().user.clone()),
            kind: caller.map(|caller| caller.kind().as_str()),
            serial: self.client.serial.clone(),
            proof: None,
            permission: self.needed.get(),
            method: Some(text(self.method.as_str())),
            path: Some(text(&self.path)),
            test: self.test.as_ref().or(test).map(|id| text(id)),
            signal: signal.map(|name| text(name)),
            status: Some(answer.status().as_u16()),
            error: of_answer
                .get::<Refused>()
                .map(|refused| shortened(&refused.error, Audit::LONGEST_REASON)),
        }
    }
}

/// No more of it than fits into so many bytes of a line.
fn shortened(text: &str, longest: usize) -> String {
    let mut bytes = 0;
    let is_too_much = |(_, c): &(usize, char)| {
        bytes += match c {
            '"' | '\\' => 2,
            ' '..='~' => 1,
            // As `in_ascii` writes it.
            _ => 6 * c.len_utf16(),
        };
        bytes > longest
    };
    match text.char_indices().find(is_too_much) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.into(),
    }
}

/// The same JSON without characters that could change how a terminal shows it.
fn in_ascii(json: &str) -> String {
    let mut text = String::with_capacity(json.len());
    for c in json.chars() {
        if matches!(c, ' '..='~') {
            text.push(c);
            continue;
        }
        for unit in c.encode_utf16(&mut [0; 2]) {
            let _ = write!(text, "\\u{unit:04x}");
        }
    }
    text
}

/// `docs/architecture.md` explains the fields.
#[derive(Serialize)]
struct Line<'a> {
    time: &'a str,
    address: SocketAddr,
    #[serde(flatten)]
    event: &'a Event,
    left_out: u64,
}

/// If all of this is equal, the same has happened again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize)]
struct Event {
    name: Option<Name>,
    user: Option<String>,
    kind: Option<&'static str>,
    serial: Option<Serial>,
    proof: Option<Proof>,
    permission: Option<Permission>,
    method: Option<String>,
    path: Option<String>,
    test: Option<String>,
    signal: Option<String>,
    status: Option<u16>,
    error: Option<String>,
}

/// How somebody has logged in.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
struct Proof {
    method: String,
    subject: String,
}

impl Event {
    fn login() -> Self {
        Self {
            method: Some(Method::POST.as_str().into()),
            path: Some(LOGIN_PATH.into()),
            ..Self::default()
        }
    }

    fn line(&self, occurrence: &Occurrence) -> String {
        let line = Line {
            time: &occurrence.time,
            address: occurrence.address,
            event: self,
            left_out: occurrence.left_out,
        };
        in_ascii(&serde_json::to_string(&line).expect("nothing in it can fail"))
    }

    fn show(&self, line: &str) {
        match self.error {
            Some(_) => tracing::warn!(target: AUDIT_TARGET, "audit: {line}"),
            None => tracing::info!(target: AUDIT_TARGET, "audit: {line}"),
        }
    }

    /// Whoever it is about, if that is known.
    fn person(&self) -> Option<Person> {
        let name = self.name.as_ref()?;
        Some(Person::new(self.user.as_ref(), name))
    }

    /// What it has in common with others that are too many to tell them apart.
    fn one_of_many(self) -> Self {
        let (number, pause) = (Audit::DIFFERENT, Audit::PAUSE.as_secs());
        let what = match self.status {
            Some(403) => "refusals",
            _ => "signals",
        };
        Self {
            permission: self.permission,
            name: self.name,
            user: self.user,
            kind: self.kind,
            serial: self.serial,
            status: self.status,
            error: Some(format!(
                "one of more than {number} different {what} within {pause} seconds"
            )),
            ..Self::default()
        }
    }
}

/// One time that something has happened.
struct Occurrence {
    time: String,
    address: SocketAddr,
    /// How often it has happened between the last line about it and this time.
    left_out: u64,
}

impl Occurrence {
    fn now(client: SocketAddr) -> Self {
        Self {
            time: timestamp(SystemTime::now()),
            address: (client.ip().to_canonical(), client.port()).into(),
            left_out: 0,
        }
    }
}

/// A time for records, such as `2026-01-31T23:59:59Z`.
pub fn timestamp(time: SystemTime) -> String {
    let time = OffsetDateTime::from(time);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        time.year(),
        u8::from(time.month()),
        time.day(),
        time.hour(),
        time.minute(),
        time.second()
    )
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::time::UNIX_EPOCH;

    use axum::response::IntoResponse;
    use serde_json::{json, Value};

    use super::*;
    use crate::access::Rules;
    use crate::tests::Ca;
    use crate::Port;

    #[test]
    fn a_timestamp_is_in_utc() {
        for (seconds, expected) in [
            (0, "1970-01-01T00:00:00Z"),
            // 2024 has a 29 February.
            (1_709_209_845, "2024-02-29T12:30:45Z"),
            (1_767_225_600, "2026-01-01T00:00:00Z"),
        ] {
            assert_eq!(
                timestamp(UNIX_EPOCH + Duration::from_secs(seconds)),
                expected
            );
        }
    }

    /// Somebody at a leader, who wants something that needs this.
    fn asked(ca: &Ca, mark: &str, needed: Permission) -> Asked {
        let rules = Rules {
            port: Port::LeaderServer,
            only: None,
        };
        let address = (Ipv4Addr::LOCALHOST, 1).into();
        Asked {
            client: rules.client(address, [ca.client(&[mark]).0].into()).into(),
            needed: Needed::new(Some(needed)),
            method: Method::PUT,
            path: "/tests/t-1/hold".into(),
            test: Some("t-1".into()),
        }
    }

    const FORBIDDEN: StatusCode = StatusCode::FORBIDDEN;

    /// A record with a file that is read here.
    struct Written {
        audit: Audit,
        dir: tempfile::TempDir,
        /// How many lines are known already.
        seen: usize,
    }

    impl Written {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            Self {
                audit: Audit::to(dir.path().join("audit")).unwrap(),
                dir,
                seen: 0,
            }
        }

        /// The new lines.
        fn lines(&mut self) -> Vec<Value> {
            let text = std::fs::read_to_string(self.dir.path().join("audit")).unwrap();
            let lines = text.lines().map(|line| serde_json::from_str(line).unwrap());
            let new: Vec<_> = lines.skip(self.seen).collect();
            self.seen += new.len();
            new
        }

        /// The numbers of those that were left out before each of the new lines.
        fn left_out(&mut self) -> Vec<u64> {
            let lines = self.lines();
            let numbers = lines.iter().map(|line| line["left_out"].as_u64().unwrap());
            numbers.collect()
        }

        /// The same request three times, and the lines about it: at once, and after a pause.
        async fn three_times(&mut self, asked: &Asked, status: StatusCode) -> [Vec<u64>; 2] {
            for _ in 0..3 {
                self.audit.record(asked, &status.into_response());
            }
            let at_once = self.left_out();
            // Now and then for as long as somebody wants it.
            tokio::time::sleep(3 * Audit::PAUSE).await;
            [at_once, self.left_out()]
        }
    }

    #[tokio::test(start_paused = true)]
    async fn every_change_has_a_line_and_nothing_else_has_as_many() {
        use Permission::*;
        let ca = Ca::new();
        let ok = StatusCode::OK;
        let every_time = [vec![0; 3], vec![]];
        let first_and_last = [vec![0], vec![1]];
        let never = [vec![], vec![]];
        let same = asked(&ca, "netanvil:operator:ann", ControlOwnTests);
        let mut written = Written::new();
        for _ in 0..3 {
            let answer = (About::nothing_unless(false), "ok").into_response();
            written.audit.record(&same, &answer);
        }
        assert!(written.lines().is_empty());
        for (needed, status, expected) in [
            (SubmitTest, ok, &every_time),
            (ControlOwnTests, ok, &every_time),
            (
                ControlAnyTest,
                StatusCode::INTERNAL_SERVER_ERROR,
                &every_time,
            ),
            (PushSignal, ok, &first_and_last),
            (ControlOwnTests, FORBIDDEN, &first_and_last),
            (ReadTests, FORBIDDEN, &first_and_last),
            // Nothing has changed.
            (ControlOwnTests, StatusCode::CONFLICT, &never),
            (SubmitTest, StatusCode::BAD_REQUEST, &never),
            (ReadTests, ok, &never),
            (ReadMetrics, ok, &never),
            // About these, an agent has its own.
            (DriveAgent, ok, &never),
        ] {
            let asked = asked(&ca, "netanvil:operator:ann", needed);
            let lines = Written::new().three_times(&asked, status).await;
            assert_eq!(&lines, expected, "{needed:?} {status}");
        }
    }

    /// By moving it away, or by making it empty after it was copied.
    #[tokio::test]
    async fn a_file_can_be_rotated_while_it_is_written() {
        use std::os::unix::fs::PermissionsExt;
        let asked = asked(&Ca::new(), "netanvil:operator:ann", Permission::SubmitTest);
        let written = Written::new();
        let write = || {
            written
                .audit
                .record(&asked, &StatusCode::OK.into_response())
        };
        let [path, moved] = ["audit", "audit.1"].map(|name| written.dir.path().join(name));
        let count = |path: &Path| {
            let text = std::fs::read_to_string(path).unwrap();
            // Nothing is left of the old one, not even its length.
            assert!(text
                .lines()
                .all(|line| line.starts_with('{') && line.ends_with('}')));
            text.lines().count()
        };
        (0..3).for_each(|_| write());
        std::fs::rename(&path, &moved).unwrap();
        (0..2).for_each(|_| write());
        assert_eq!((count(&moved), count(&path)), (3, 2));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        std::fs::copy(&path, &moved).unwrap();
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(0).unwrap();
        write();
        assert_eq!((count(&moved), count(&path)), (2, 1));
    }

    /// Of what goes on for a long time, there is a line per minute, and the numbers in
    /// them add up.
    #[tokio::test(start_paused = true)]
    async fn repeated_refusals_are_counted() {
        let ca = Ca::new();
        let submit = |mark| asked(&ca, mark, Permission::SubmitTest);
        let [ann, bob] = ["netanvil:viewer:ann", "netanvil:viewer:bob"].map(submit);
        let mut written = Written::new();
        let mut lines = Vec::new();
        for i in 0..40 {
            if i < 26 {
                written.audit.record(&ann, &FORBIDDEN.into_response());
            }
            if i == 1 {
                // Nobody hides behind the refusals of somebody else.
                written.audit.record(&bob, &FORBIDDEN.into_response());
            }
            // Never at the moment when a minute ends.
            tokio::time::sleep(Duration::from_secs(7)).await;
            lines.extend(written.left_out().into_iter().map(|n| (i, n)));
        }
        assert_eq!(lines, [(0, 0), (1, 0), (8, 7), (17, 8), (25, 7)]);
        assert_eq!(7 + 8 + 7 + 4, 26);
        assert!(written.audit.0.repeated.lock().unwrap().is_empty());
    }

    /// It is not the same if it is about something else.
    #[tokio::test(start_paused = true)]
    async fn different_things_have_lines_of_their_own() {
        let ca = Ca::new();
        let mut written = Written::new();
        let wants = |mark, method, path: &str, needed| Asked {
            method,
            path: path.into(),
            test: path.split('/').nth(2).map(String::from),
            ..asked(&ca, mark, needed)
        };
        let any = Permission::ControlAnyTest;
        for (method, path) in [
            (Method::DELETE, "/tests/t-1"),
            (Method::DELETE, "/tests/t-2"),
            (Method::PUT, "/tests/t-2/hold"),
            (Method::DELETE, "/tests/t-2/hold"),
        ] {
            let asked = wants("netanvil:submitter:ci", method.clone(), path, any);
            for _ in 0..2 {
                written.audit.record(&asked, &FORBIDDEN.into_response());
            }
            let lines = written.lines();
            let seen = lines.iter().map(|l| (&l["method"], &l["path"], &l["test"]));
            let test = asked.test.clone();
            let expected = (json!(method.as_str()), json!(path), json!(test));
            assert!(
                seen.eq([(&expected.0, &expected.1, &expected.2)]),
                "{lines:?}"
            );
        }
        for (test, name) in [("t-1", "load"), ("t-1", "memory"), ("t-2", "load")] {
            let path = format!("/tests/{test}/signal");
            let mark = "netanvil:signal:monitoring";
            let asked = wants(mark, Method::PUT, &path, Permission::PushSignal);
            for _ in 0..2 {
                let about = axum::Extension(About::Signal(name.into()));
                written.audit.record(&asked, &(about, "ok").into_response());
            }
            let lines = written.lines();
            let seen = lines.iter().map(|line| (&line["test"], &line["signal"]));
            assert!(seen.eq([(&json!(test), &json!(name))]), "{lines:?}");
        }
    }

    /// One certificate of a user who has any number of them.
    fn one_of(ca: &Ca, user: &str, mark: &str, needed: Permission) -> Asked {
        let mut asked = asked(ca, mark, needed);
        let client = Arc::into_inner(asked.client).unwrap();
        asked.client = client.of_user(Some(user.into())).into();
        asked
    }

    fn signal(name: String) -> Response {
        (axum::Extension(About::Signal(name)), "ok").into_response()
    }

    /// Whoever does many different things cannot fill the disk, and hides nothing but more of
    /// the same.
    #[tokio::test(start_paused = true)]
    async fn beyond_a_limit_signals_and_refusals_have_a_number() {
        let ca = Ca::new();
        let mut written = Written::new();
        let mark = "netanvil:signal:monitoring";
        let of_one = [(); 3].map(|()| one_of(&ca, "1", mark, Permission::PushSignal));
        for i in 0..Audit::DIFFERENT {
            let one = &of_one[i % of_one.len()];
            written.audit.record(one, &signal(format!("s{i}")));
            assert_eq!(written.lines().len(), 1);
        }
        // The first one that is too much has a line, whichever certificate comes next.
        for i in 0..50 {
            let one = &of_one[i % of_one.len()];
            written.audit.record(one, &signal(format!("more{i}")));
        }
        let lines = written.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let expected = |line: &Value, what: &str| {
            let text = format!("one of more than 100 different {what} within 60 seconds");
            line["error"] == text && line["signal"].is_null() && line["path"].is_null()
        };
        assert!(expected(&lines[0], "signals"), "{lines:?}");
        // Those that are known are still counted for themselves.
        written.audit.record(&of_one[0], &signal("s0".into()));
        assert!(written.lines().is_empty());

        // Neither what others do, nor changes, nor refusals are the same as that.
        let bob = one_of(&ca, "2", mark, Permission::PushSignal);
        written.audit.record(&bob, &signal("more".into()));
        let mut lines = written.lines();
        let line = lines.pop().unwrap();
        assert_eq!(
            (&line["user"], &line["signal"]),
            (&json!("2"), &json!("more"))
        );
        let mut change = one_of(&ca, "1", mark, Permission::ControlOwnTests);
        for _ in 0..2 {
            written.audit.record(&change, &"ok".into_response());
        }
        assert_eq!(written.left_out(), [0, 0]);
        for i in 0..5 {
            change.path = format!("/tests/{i}/hold");
            written.audit.record(&change, &FORBIDDEN.into_response());
        }
        let lines = written.lines();
        assert!(
            lines.len() == 1 && expected(&lines[0], "refusals"),
            "{lines:?}"
        );
        assert_eq!(
            (&lines[0]["name"], &lines[0]["status"]),
            (&json!("monitoring"), &json!(403))
        );

        tokio::time::sleep(2 * Audit::PAUSE).await;
        let lines = written.lines();
        let number = |what| {
            let line = lines.iter().find(|line| expected(line, what));
            line.unwrap()["left_out"].as_u64()
        };
        // The first one has had a line, and this is the last one.
        assert_eq!((number("signals"), number("refusals")), (Some(48), Some(3)));
        assert_eq!(lines.len(), 3);
    }

    /// Whatever somebody who may only send signals sends, and with however many certificates.
    /// The documentation says how much that is in a day, and is tested with these numbers.
    #[tokio::test(start_paused = true)]
    async fn nobody_can_fill_the_disk_with_what_changes_nothing() {
        let ca = Ca::new();
        let written = Written::new();
        // All that he can choose is as long as possible, also in the form in which it is written.
        let mark = format!("netanvil:signal:{}", "m".repeat(Name::MAX_LENGTH));
        let asked = || {
            let mut asked = one_of(
                &ca,
                &"0123456789abcdef".repeat(2),
                &mark,
                Permission::PushSignal,
            );
            Arc::get_mut(&mut asked.client).unwrap().address =
                "[2001:db8:1111:2222:3333:4444:5555:6666]:54321"
                    .parse()
                    .unwrap();
            asked.method = Method::DELETE;
            asked
        };
        let of_one = [(); 4].map(|()| {
            let mut asked = asked();
            asked.path = format!("/tests/{}/signal", "%C3%A4".repeat(1000));
            asked.test = Some("\u{e4}".repeat(1000));
            asked
        });
        let named = |n: usize| signal(format!("{n}{}", "\u{1f600}".repeat(1000)));
        let why = of_one[0].client.refusal(Some(Permission::ControlOwnTests));
        let (minutes, mut n) = (30, 0);
        for _ in 0..minutes * 12 {
            for _ in 0..100 {
                n += 1;
                let one = &of_one[n % of_one.len()];
                written.audit.record(one, &named(n));
                // What was there before, too.
                written.audit.record(one, &named(n / 2));
                let mut refused = asked();
                refused.path = format!("/{n}{}", "x".repeat(1000));
                refused.test = Some(format!("{n}{}", "\u{7f}".repeat(1000)));
                let why = Refused::forbidden(why.clone());
                written.audit.record(&refused, &why.into_response());
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        let path = written.dir.path().join("audit");
        let text = std::fs::read_to_string(path).unwrap();
        let (lines, longest) = (text.lines().count(), text.lines().map(str::len).max());
        let per_minute = lines as f64 / minutes as f64;
        // Each of those that are told apart has one, and so have both kinds of the others. All
        // of them have one more for the first time.
        let most = (Audit::DIFFERENT + 2) as f64;
        let first = most / minutes as f64;
        assert!(
            per_minute <= most + first && per_minute > most / 2.0,
            "{per_minute}"
        );
        let line = longest.unwrap() + "\n".len();
        assert!(line <= Audit::LONGEST_LINE, "{line}");
        assert!(line > Audit::LONGEST_LINE * 9 / 10, "{line}");
    }

    /// Each has a line, for which the disk has to be waited for.
    #[tokio::test(start_paused = true)]
    async fn a_person_can_only_log_in_so_often() {
        let audit = Audit::default();
        let log_in = |user: &str, serial: u8| {
            let who = Who {
                name: "ci".parse().unwrap(),
                user: Some(user.into()),
                serial: Serial::from_bytes(&[1, serial]),
            };
            let login = LoggedIn {
                who: &who,
                kind: Kind::Submitter,
                method: "ssh-key",
                subject: "SHA256:x",
            };
            audit.record_login((Ipv4Addr::LOCALHOST, 1).into(), &login)
        };
        for i in 0..Service::MAX_LOGINS {
            log_in("1", i as u8).unwrap();
        }
        let error = log_in("1", 0).unwrap_err().to_string();
        assert_eq!(
            error,
            "there were 600 within 60 seconds, and cannot be more"
        );
        log_in("2", 0).unwrap();
        tokio::time::sleep(Service::CHANGES_PERIOD).await;
        log_in("1", 0).unwrap();
    }

    /// Everybody can try to log in, so nobody can fill the disk with that, or hide something
    /// else behind it.
    #[tokio::test(start_paused = true)]
    async fn refused_logins_are_counted_for_each_network() {
        let mut written = Written::new();
        let audit = written.audit.clone();
        let refuse = |address: &str, why: &str| {
            let client = SocketAddr::new(address.parse().unwrap(), 1);
            audit.record_refused_login(client, &Refused::forbidden("no"), why);
        };
        let shown = |written: &mut Written| {
            let lines = written.lines().into_iter().map(|line| {
                assert_eq!(
                    (&line["path"], &line["status"]),
                    (&json!("/login"), &json!(403))
                );
                assert!(line["name"].is_null() && line["proof"].is_null());
                [&line["address"], &line["error"], &line["left_out"]].map(Value::to_string)
            });
            let mut lines: Vec<_> = lines.collect();
            lines.sort();
            lines
        };
        for i in 1..=3 {
            refuse("10.0.0.1", &format!("reason {i}"));
            // One network of one owner.
            refuse(&format!("2001:db8::{i}"), "nobody has this key");
        }
        let known = |address: &str, why: &str, left_out: u64| {
            [json!(address), json!(why), json!(left_out)].map(|value| value.to_string())
        };
        let first = [
            known("10.0.0.1:1", "reason 1", 0),
            known("[2001:db8::1]:1", "nobody has this key", 0),
        ];
        assert_eq!(shown(&mut written), first);
        tokio::time::sleep(3 * Audit::PAUSE).await;
        let last = [
            known("10.0.0.1:1", "reason 3", 1),
            known("[2001:db8::3]:1", "nobody has this key", 1),
        ];
        assert_eq!(shown(&mut written), last);

        for i in 0..1000 {
            refuse(
                &format!("10.1.{}.{}", i / 256, i % 256),
                "nobody has this key",
            );
        }
        // One of them stands for all the others.
        assert_eq!(shown(&mut written).len(), Audit::NETWORKS + 1);
        let nothing = io::Error::other(rustls::Error::NoCertificatesPresented);
        audit.record_no_connection((Ipv4Addr::LOCALHOST, 1).into(), &nothing);
        assert_eq!(written.left_out(), [0]);
        tokio::time::sleep(3 * Audit::PAUSE).await;
        assert_eq!(written.left_out(), [1000 - Audit::NETWORKS as u64 - 2]);
    }

    /// Not even if nothing else comes.
    #[test]
    fn what_waits_is_written_at_the_end_of_the_program() {
        let ca = Ca::new();
        let asked = asked(&ca, "netanvil:viewer:v", Permission::SubmitTest);
        let mut written = Written::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            for _ in 0..5 {
                written.audit.record(&asked, &FORBIDDEN.into_response());
            }
        });
        assert_eq!(written.left_out(), [0]);
        drop(runtime);
        written.audit = Audit::default();
        assert_eq!(written.left_out(), [3]);
    }

    /// A full disk can take the beginning of a line.
    #[tokio::test]
    async fn each_line_begins_where_a_line_begins() {
        let ca = Ca::new();
        let asked = asked(&ca, "netanvil:submitter:ci", Permission::SubmitTest);
        let written = Written::new();
        let path = written.dir.path().join("audit");
        let again = || written.audit.record(&asked, &"ok".into_response());
        again();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{text}{{\"time\"")).unwrap();
        again();
        again();
        let text = std::fs::read_to_string(&path).unwrap();
        let lines = text.lines().map(serde_json::from_str::<Value>);
        let good: Vec<_> = lines.map(|line| line.is_ok()).collect();
        assert_eq!(good, [true, false, true, true], "{text}");
        assert!(text.ends_with("}\n"));
    }

    /// The path and the name come from the client.
    #[tokio::test]
    async fn a_line_is_never_long() {
        let in_a_line = |text: &str| in_ascii(&json!(text).to_string()).len() - "\"\"".len();
        let limit = Audit::LONGEST_TEXT;
        for c in [
            'x',
            '~',
            '"',
            '\\',
            '\n',
            '\0',
            '\u{7f}',
            '\u{e4}',
            '\u{1f600}',
        ] {
            let cut = shortened(&c.to_string().repeat(5000), limit);
            let bytes = in_a_line(&cut) - "...".len();
            assert!(cut.ends_with("...") && bytes <= limit, "{c:?}: {bytes}");
            // One more would be too much. Some are shorter than they could be.
            assert!(bytes > limit - 12 || c == '\n', "{c:?}: {bytes}");
        }
        let text = "x".repeat(limit);
        assert_eq!(shortened(&text, limit), text);

        let ca = Ca::new();
        let mut asked = asked(&ca, "netanvil:signal:s", Permission::PushSignal);
        asked.path = format!("/tests/{}/signal", "x".repeat(5000));
        asked.test = Some("t".repeat(5000));
        let about = axum::Extension(About::Signal("x".repeat(100_000)));
        let event = asked.event(&(about, "ok").into_response());
        let refused = asked.event(&Refused::forbidden("x".repeat(5000)).into_response());
        for (text, limit) in [
            (event.path, limit),
            (event.test, limit),
            (event.signal, limit),
            (refused.error, Audit::LONGEST_REASON),
        ] {
            let text = text.unwrap();
            assert!(text.ends_with("...") && text.len() == limit + 3, "{text}");
        }

        // Whoever logs in can have sent all of it.
        let mut written = Written::new();
        let (client, why) = ((Ipv4Addr::LOCALHOST, 1).into(), "\u{e4}".repeat(5000));
        let refused = Refused::invalid("this is no message for a login");
        written.audit.record_refused_login(client, &refused, &why);
        let error = written.lines().remove(0)["error"].take();
        let error = error.as_str().unwrap();
        let limit = Audit::LONGEST_REASON;
        assert!(
            error.ends_with("...") && in_a_line(error) <= limit + 3,
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_line_says_who_wanted_what() {
        let ca = Ca::new();
        let asked = asked(&ca, "netanvil:submitter:ci", Permission::ControlOwnTests);
        let refused = Refused::new(FORBIDDEN, "not yours");
        let mut written = Written::new();
        written.audit.record(&asked, &refused.into_response());
        let mut line = written.lines().remove(0);
        assert!(line["time"].take().as_str().unwrap().ends_with('Z'));
        let serial = asked.client.serial.as_ref().unwrap().to_string();
        let expected = json!({
            "time": null,
            "address": "127.0.0.1:1",
            "name": "ci",
            "user": null,
            "kind": "submitter",
            "serial": serial,
            "proof": null,
            "permission": "control_own_tests",
            "method": "PUT",
            "path": "/tests/t-1/hold",
            "test": "t-1",
            "signal": null,
            "status": 403,
            "error": "not yours",
            "left_out": 0,
        });
        assert_eq!(line, expected);
    }

    #[test]
    fn a_line_changes_no_terminal() {
        let text = "a\"\u{9b}2J\u{7f}\u{202e}\n\u{1f600}";
        let line = in_ascii(&serde_json::to_string(text).unwrap());
        assert_eq!(line, r#""a\"\u009b2J\u007f\u202e\n\ud83d\ude00""#);
        assert_eq!(serde_json::from_str::<String>(&line).unwrap(), text);
    }

    /// The certificate can still be found.
    #[tokio::test]
    async fn somebody_without_a_name_has_a_number() {
        let ca = Ca::new();
        let asked = asked(&ca, "https://example.com/", Permission::ReadTests);
        let event = asked.event(&FORBIDDEN.into_response());
        assert!(event.name.is_none() && event.serial.is_some(), "{event:?}");
    }

    /// Otherwise, each repetition would have a line of its own.
    #[test]
    fn a_wrong_certificate_has_the_same_words_every_time() {
        use rustls::pki_types::UnixTime;
        use rustls::{AlertDescription, Error, OtherError};
        let at = |secs| UnixTime::since_unix_epoch(Duration::from_secs(secs));
        let ended = |secs| CertificateError::ExpiredContext {
            time: at(secs),
            not_after: at(1),
        };
        let early = |secs| CertificateError::NotValidYetContext {
            time: at(secs),
            not_before: at(9),
        };
        let invalid = |error| about_certificate(&Error::InvalidCertificate(error));
        for (errors, expected) in [
            (
                vec![ended(2), ended(3), CertificateError::Expired],
                "the certificate has ended",
            ),
            (
                vec![early(2), early(3), CertificateError::NotValidYet],
                "the certificate is not valid yet",
            ),
            // Two CAs can have the same name.
            (
                vec![
                    CertificateError::UnknownIssuer,
                    CertificateError::BadSignature,
                ],
                "the certificate comes from another CA",
            ),
            (
                vec![CertificateError::InvalidPurpose],
                "the certificate is not for a client",
            ),
            (
                vec![CertificateError::Revoked],
                "the certificate has been revoked",
            ),
            (
                vec![CertificateError::BadEncoding],
                "the certificate is not valid",
            ),
            (
                vec![CertificateError::Other(OtherError(Arc::new(
                    std::fmt::Error,
                )))],
                "its CA is not valid now, nobody knows whether it was revoked, or too many others \
                 came with it",
            ),
        ] {
            for error in errors {
                assert_eq!(invalid(error), Some(expected));
            }
        }
        // It has refused us, or it does something else.
        for other in [
            Error::AlertReceived(AlertDescription::UnknownCA),
            Error::DecryptError,
        ] {
            assert_eq!(about_certificate(&other), None);
        }
    }

    #[test]
    fn a_file_that_cannot_be_written_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Audit::to(dir.path().join("missing/audit")).is_err());
        assert!(Audit::to(dir.path().into()).is_err());
    }
}
