//! When certificates end, for those who collect metrics.

use std::fmt::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::FromRequestParts;
use axum::http::request::Parts;

use crate::guard::Peer;
use crate::{Kind, Refused};

/// The certificate that the service has shown the client of a request. A handler that
/// tells programs about it takes it as an argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnCertificate {
    kind: Kind,
    until: SystemTime,
}

impl OwnCertificate {
    /// When it ends, as a metric in the text format of Prometheus. `others` are those
    /// with which the service is a client itself.
    pub fn exposition(self, others: &[(Kind, SystemTime)]) -> String {
        const NAME: &str = "netanvil_certificate_end_timestamp_seconds";
        let mut out = format!(
            "# HELP {NAME} When a certificate that is in use here ends.\n# TYPE {NAME} gauge\n"
        );
        for (kind, until) in [&[(self.kind, self.until)], others].concat() {
            let until = unix_seconds(until);
            writeln!(out, "{NAME}{{kind=\"{kind}\"}} {until}").expect("a string has room");
        }
        out
    }
}

/// A date as programs that collect metrics want it.
pub fn unix_seconds(time: SystemTime) -> u64 {
    let since = time.duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs())
}

impl<S: Send + Sync> FromRequestParts<S> for OwnCertificate {
    type Rejection = Refused;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Refused> {
        let peer = parts.extensions.get::<Peer>();
        let peer = peer.ok_or_else(Refused::unknown_client)?;
        Ok(Self {
            kind: peer.service.kind(),
            until: peer.service.until(),
        })
    }
}
