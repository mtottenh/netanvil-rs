//! A record of who has changed something, and of whom a service has refused.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::extract::{RawPathParams, Request};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use axum::RequestExt;
use rustls::CertificateError;
use serde::Serialize;
use time::OffsetDateTime;
use tokio::time::Instant;

use crate::access::{Client, Needed};
use crate::{Permission, Refused, Serial};

/// Beyond this number, those are forgotten that nobody has to count any more.
const REMEMBERED: usize = 1000;

/// Where a service writes down each change and who has made it, and whom it has
/// refused. That is always the log of the program, and maybe a file as well.
///
/// Refusals and signals can come in any number. So if the same certificate does the
/// same again within [`Audit::PAUSE`], that is only counted. The next line about it has
/// the number. The same goes for connections that are refused for the same reason.
#[derive(Clone, Default)]
pub struct Audit(Arc<Inner>);

#[derive(Default)]
struct Inner {
    file: Option<PathBuf>,
    repeated: Mutex<HashMap<Again, Repeated>>,
}

/// What counts as the same again.
#[derive(PartialEq, Eq, Hash)]
enum Again {
    Request(Option<Serial>, Option<Permission>, StatusCode),
    /// From anywhere: there is no end of addresses.
    Connection(&'static str),
}

struct Repeated {
    since: Instant,
    left_out: u64,
}

/// Says which test an answer is about, if the path of the request does not. A
/// handler adds it to its answer with [`axum::Extension`].
#[derive(Debug, Clone)]
pub struct AboutTest(pub String);

impl Audit {
    /// How long the same is only counted after it was written down. The documentation
    /// gives this, and is tested with it.
    pub const PAUSE: Duration = Duration::from_secs(60);

    /// Also append each line to this file. It exists afterwards, and is opened again
    /// for each line, so that it can be moved away at any time.
    pub fn to(file: PathBuf) -> io::Result<Self> {
        open(&file)?;
        Ok(Self(Arc::new(Inner {
            file: Some(file),
            repeated: Mutex::default(),
        })))
    }

    /// Write down what has become of a request, if it is one of those that matter.
    pub(crate) fn record(&self, asked: &Asked, answer: &Response) {
        let status = answer.status();
        let needed = asked.needed.get();
        let left_out = match weight(needed, status) {
            Weight::Always => Some(0),
            Weight::Sometimes => {
                let serial = asked.client.serial.clone();
                self.count(Again::Request(serial, needed, status))
            }
            Weight::Never => None,
        };
        match left_out {
            Some(left_out) => self.write(&asked.line(answer, left_out)),
            None => tracing::debug!("{} {}: {status}", asked.method, asked.path),
        }
    }

    /// Write down that somebody got no connection, if a certificate is the reason. It
    /// does not become known which one.
    pub(crate) fn record_no_connection(&self, address: SocketAddr, error: &io::Error) {
        let error = error.get_ref().and_then(|e| e.downcast_ref());
        let Some(why) = error.and_then(about_certificate) else {
            return;
        };
        if let Some(left_out) = self.count(Again::Connection(why)) {
            self.write(&Line {
                error: Some(why),
                left_out,
                ..Line::from(address)
            });
        }
    }

    fn write(&self, line: &Line) {
        let is_refusal = line.error.is_some();
        let line = in_ascii(&serde_json::to_string(line).expect("nothing in it can fail"));
        match is_refusal {
            true => tracing::warn!("audit: {line}"),
            false => tracing::info!("audit: {line}"),
        }
        if let Some(path) = &self.0.file {
            // In one piece, so that lines are never mixed.
            let line = line + "\n";
            let written = open(path).and_then(|mut file| file.write_all(line.as_bytes()));
            if let Err(e) = written {
                tracing::error!("cannot write to the audit log {}: {e}", path.display());
            }
        }
    }

    /// How many of the same were left out since the last line about it, or `None` if
    /// this one is left out, too.
    fn count(&self, again: Again) -> Option<u64> {
        let now = Instant::now();
        let is_recent = |r: &Repeated| now.duration_since(r.since) < Self::PAUSE;
        let mut repeated = self.0.repeated.lock().unwrap();
        if repeated.len() >= REMEMBERED {
            repeated.retain(|_, r| is_recent(r));
        }
        if let Some(r) = repeated.get_mut(&again).filter(|r| is_recent(r)) {
            r.left_out += 1;
            return None;
        }
        let new = Repeated {
            since: now,
            left_out: 0,
        };
        let old = repeated.insert(again, new);
        Some(old.map_or(0, |r| r.left_out))
    }
}

fn open(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.append(true).create(true).mode(0o600).open(path)
}

enum Weight {
    Always,
    Sometimes,
    Never,
}

fn weight(needed: Option<Permission>, status: StatusCode) -> Weight {
    use Permission::*;
    if status == StatusCode::FORBIDDEN {
        return Weight::Sometimes;
    }
    // An error of the service itself can come after the change.
    if !status.is_success() && !status.is_server_error() {
        return Weight::Never;
    }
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
    !matches!(weight(Some(needed), StatusCode::OK), Weight::Never)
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
        UnknownIssuer | BadSignature => "the certificate comes from another CA",
        InvalidPurpose | InvalidPurposeContext { .. } => "the certificate is not for a client",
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

    fn line<'a>(&'a self, answer: &'a Response, left_out: u64) -> Line<'a> {
        let caller = self.client.caller.as_ref().ok();
        let of_answer = answer.extensions();
        Line {
            name: caller.map(|caller| caller.who().name.as_str()),
            kind: caller.map(|caller| caller.kind().as_str()),
            serial: self.client.serial.as_ref(),
            permission: self.needed.get(),
            method: Some(self.method.as_str()),
            path: Some(&self.path),
            test: match &self.test {
                Some(id) => Some(id),
                None => of_answer.get::<AboutTest>().map(|about| &about.0),
            },
            status: Some(answer.status().as_u16()),
            error: of_answer.get::<Refused>().map(|r| r.error.as_str()),
            left_out,
            ..Line::from(self.client.address)
        }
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
    time: String,
    name: Option<&'a str>,
    kind: Option<&'a str>,
    serial: Option<&'a Serial>,
    address: SocketAddr,
    permission: Option<Permission>,
    method: Option<&'a str>,
    path: Option<&'a str>,
    test: Option<&'a String>,
    status: Option<u16>,
    error: Option<&'a str>,
    left_out: u64,
}

impl From<SocketAddr> for Line<'_> {
    /// What is known about everybody.
    fn from(client: SocketAddr) -> Self {
        Self {
            time: timestamp(SystemTime::now()),
            name: None,
            kind: None,
            serial: None,
            address: (client.ip().to_canonical(), client.port()).into(),
            permission: None,
            method: None,
            path: None,
            test: None,
            status: None,
            error: None,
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
            client: rules.client(address, Some(&ca.client(&[mark]).0)).into(),
            needed: Needed::new(Some(needed)),
            method: Method::PUT,
            path: "/tests/t-1/hold".into(),
            test: Some("t-1".into()),
        }
    }

    const FORBIDDEN: StatusCode = StatusCode::FORBIDDEN;

    /// Requests with their answers, and how many earlier ones the line about each of
    /// them counts, or `None` if there is no line.
    async fn lines(requests: &[(&Asked, StatusCode)]) -> Vec<Option<u64>> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit");
        let audit = Audit::to(path.clone()).unwrap();
        let mut seen = 0;
        let mut lines = Vec::new();
        for (asked, status) in requests {
            tokio::time::advance(Duration::from_secs(1)).await;
            audit.record(asked, &status.into_response());
            let text = std::fs::read_to_string(&path).unwrap();
            let new = text.lines().skip(seen).map(|line| {
                let line: serde_json::Value = serde_json::from_str(line).unwrap();
                line["left_out"].as_u64().unwrap()
            });
            let new: Vec<_> = new.collect();
            assert!(new.len() <= 1);
            seen += new.len();
            lines.push(new.first().copied());
        }
        lines
    }

    #[tokio::test(start_paused = true)]
    async fn every_change_has_a_line_and_nothing_else_has_as_many() {
        use Permission::*;
        let ca = Ca::new();
        let ann = |needed| asked(&ca, "netanvil:operator:ann", needed);
        let ok = StatusCode::OK;
        for (needed, status, expected) in [
            (SubmitTest, ok, [Some(0); 3]),
            (ControlOwnTests, ok, [Some(0); 3]),
            (
                ControlAnyTest,
                StatusCode::INTERNAL_SERVER_ERROR,
                [Some(0); 3],
            ),
            (PushSignal, ok, [Some(0), None, None]),
            (ControlOwnTests, FORBIDDEN, [Some(0), None, None]),
            (ReadTests, FORBIDDEN, [Some(0), None, None]),
            // Nothing has changed.
            (ControlOwnTests, StatusCode::CONFLICT, [None; 3]),
            (SubmitTest, StatusCode::BAD_REQUEST, [None; 3]),
            (ReadTests, ok, [None; 3]),
            (ReadMetrics, ok, [None; 3]),
            // About these, an agent has its own.
            (DriveAgent, ok, [None; 3]),
        ] {
            let asked = ann(needed);
            let lines = lines(&[(&asked, status); 3]).await;
            assert_eq!(lines, expected, "{needed:?} {status}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_refusals_are_counted() {
        let ca = Ca::new();
        let submit = |mark| asked(&ca, mark, Permission::SubmitTest);
        let [ann, bob] = ["netanvil:viewer:ann", "netanvil:viewer:bob"].map(submit);
        // One per second.
        let mut requests = vec![(&ann, FORBIDDEN); 130];
        // Nobody hides behind the refusals of somebody else.
        requests[10] = (&bob, FORBIDDEN);
        let lines = lines(&requests).await;
        let written: Vec<_> = lines
            .iter()
            .enumerate()
            .filter_map(|(i, n)| Some((i, (*n)?)))
            .collect();
        assert_eq!(written, [(0, 0), (10, 0), (60, 58), (120, 59)]);
    }

    #[tokio::test]
    async fn a_line_says_who_wanted_what() {
        let ca = Ca::new();
        let asked = asked(&ca, "netanvil:submitter:ci", Permission::ControlOwnTests);
        let refused = Refused::new(FORBIDDEN, "not yours");
        let mut line = serde_json::json!(asked.line(&refused.into_response(), 7));
        assert!(line["time"].take().as_str().unwrap().ends_with('Z'));
        let serial = asked.client.serial.as_ref().unwrap().to_string();
        let expected = serde_json::json!({
            "time": null,
            "name": "ci",
            "kind": "submitter",
            "serial": serial,
            "address": "127.0.0.1:1",
            "permission": "control_own_tests",
            "method": "PUT",
            "path": "/tests/t-1/hold",
            "test": "t-1",
            "status": 403,
            "error": "not yours",
            "left_out": 7,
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
        let line = serde_json::json!(asked.line(&FORBIDDEN.into_response(), 0));
        assert!(
            line["name"].is_null() && line["serial"].is_string(),
            "{line}"
        );
    }

    /// Otherwise, each repetition would have a line of its own.
    #[test]
    fn a_wrong_certificate_has_the_same_words_every_time() {
        use rustls::pki_types::UnixTime;
        use rustls::{AlertDescription, Error};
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
                vec![CertificateError::BadEncoding, CertificateError::Revoked],
                "the certificate is not valid",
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
