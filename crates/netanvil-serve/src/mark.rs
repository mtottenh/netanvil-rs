//! Who a certificate belongs to.
//!
//! A certificate has one mark, `netanvil:KIND:NAME`, which is a URI among its
//! alternative names. A CA has signed it, so nobody can give himself another
//! one. `netanvil-certs` makes such certificates.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use x509_parser::prelude::*;

/// Whatever is a URI with this scheme is meant to be a mark.
const SCHEME: &str = "netanvil";

macro_rules! kinds {
    ($($(#[$meaning:meta])* $kind:ident = $word:literal,)*) => {
        /// What the owner of a certificate is.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum Kind {
            $($(#[$meaning])* $kind,)*
        }

        impl Kind {
            pub const ALL: &'static [Self] = &[$(Self::$kind),*];

            /// The word for it in marks, options and file names.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$kind => $word,)*
                }
            }
        }
    };
}

kinds! {
    /// Runs the tests that leaders give it.
    Agent = "agent",
    /// Any other server of netanvil, such as the API of a leader.
    Server = "server",
    /// Gives tests to agents.
    Leader = "leader",
    /// Collects metrics.
    Metrics = "metrics",
    /// Looks at tests and their results.
    Viewer = "viewer",
    /// Reports the signal by which the rate of a test is controlled.
    Signal = "signal",
    /// Submits tests, such as a CI job.
    Submitter = "submitter",
    /// Submits tests and looks after those of others.
    Operator = "operator",
}

/// Which side of a connection a certificate is for. No certificate of ours is
/// for both, so a server cannot use its own to be a client of another one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Usage {
    Server,
    Client,
}

impl Kind {
    pub const fn usage(self) -> Usage {
        match self {
            Self::Agent | Self::Server => Usage::Server,
            Self::Leader
            | Self::Metrics
            | Self::Viewer
            | Self::Signal
            | Self::Submitter
            | Self::Operator => Usage::Client,
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Kind {
    type Err = String;

    fn from_str(word: &str) -> Result<Self, String> {
        let kind = Self::ALL.iter().find(|kind| kind.as_str() == word);
        kind.copied().ok_or_else(|| {
            let known: Vec<_> = Self::ALL.iter().map(|kind| kind.as_str()).collect();
            format!("{} is none of {}", quoted(word), known.join(", "))
        })
    }
}

/// The name in a mark. It is the same in a log, a path and a URI, because it
/// has no character that would have to be escaped in one of them.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Name(String);

impl Name {
    /// In characters.
    pub const MAX_LENGTH: usize = 64;

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Name {
    type Err = String;

    /// The only check of names: when a certificate is made, and when one is
    /// read.
    fn from_str(name: &str) -> Result<Self, String> {
        let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        let good = name.len() <= Self::MAX_LENGTH
            && name.bytes().next().is_some_and(plain)
            && name.bytes().all(|b| plain(b) || b"._-".contains(&b));
        match good {
            true => Ok(Self(name.into())),
            false => Err(format!(
                "{} is not a name: it needs 1 to {} characters out of a-z, 0-9, '.', '_' and '-', \
                 the first of them a letter or a digit",
                quoted(name),
                Self::MAX_LENGTH
            )),
        }
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Whom a certificate belongs to: `netanvil:KIND:NAME`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Mark {
    pub kind: Kind,
    pub name: Name,
}

impl Mark {
    /// The mark in a certificate, given as DER, or `None` if there is none. More
    /// than one is an error, as is one that is not exactly right: neither says
    /// for sure who this is.
    pub fn read(certificate: &[u8]) -> Result<Option<Self>, String> {
        let certificate = parse(certificate)?;
        let names = certificate
            .subject_alternative_name()
            .map_err(|e| format!("the alternative names of the certificate: {e}"))?;
        let names = names.iter().flat_map(|names| &names.value.general_names);
        let mut marks = names.filter_map(|name| match name {
            GeneralName::URI(uri) if is_mark(uri) => Some(uri),
            _ => None,
        });
        match (marks.next(), marks.next()) {
            (None, _) => Ok(None),
            (Some(mark), None) => mark.parse().map(Some),
            (Some(_), Some(_)) => Err("the certificate has more than one mark".into()),
        }
    }

    /// Who a client is that has this certificate. It has to say that it is for a
    /// client, as `webpki` also accepts one that does not say what it is for.
    pub fn of_client(certificate: &[u8]) -> Result<Self, String> {
        let without = |what| {
            format!(
                "the certificate does not say {what}. One from 'netanvil-cli certs' does, and \
                 'certs init --ca' can go on with the same CA"
            )
        };
        let mark = Self::read(certificate)?.ok_or_else(|| without("who has it"))?;
        let certificate = parse(certificate)?;
        let usage = certificate
            .extended_key_usage()
            .map_err(|e| format!("the extended key usage of the certificate: {e}"))?;
        match usage.is_some_and(|usage| usage.value.client_auth) {
            true => Ok(mark),
            false => Err(without("that it is for a client")),
        }
    }
}

/// Written differently it is no mark, but nothing else either.
fn is_mark(uri: &str) -> bool {
    let scheme = uri.split(':').next().unwrap_or_default();
    scheme.eq_ignore_ascii_case(SCHEME)
}

impl fmt::Display for Mark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{SCHEME}:{}:{}", self.kind, self.name)
    }
}

impl FromStr for Mark {
    type Err = String;

    fn from_str(mark: &str) -> Result<Self, String> {
        let error = |e: String| format!("{} is not a mark: {e}", quoted(mark));
        let parts = mark
            .strip_prefix(SCHEME)
            .and_then(|rest| rest.strip_prefix(':'))
            .and_then(|rest| rest.split_once(':'));
        let (kind, name) =
            parts.ok_or_else(|| error(format!("it does not look like {SCHEME}:KIND:NAME")))?;
        Ok(Self {
            kind: kind.parse().map_err(error)?,
            name: name.parse().map_err(error)?,
        })
    }
}

/// The number of a certificate, in hexadecimal like that of `openssl`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Serial(Vec<u8>);

impl Serial {
    /// The number of a certificate, given as DER.
    pub fn read(certificate: &[u8]) -> Result<Self, String> {
        parse(certificate).map(|certificate| Self::from_bytes(certificate.raw_serial()))
    }

    /// From the bytes of the number, the highest first.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        // Whether one is there depends on who has written the number.
        let zeros = bytes.iter().take_while(|b| **b == 0).count();
        Self(bytes[zeros.min(bytes.len().saturating_sub(1))..].into())
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Display for Serial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl FromStr for Serial {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let is_hex = text.bytes().all(|b| b.is_ascii_hexdigit());
        if text.is_empty() || !text.len().is_multiple_of(2) || !is_hex {
            let text = quoted(text);
            return Err(format!(
                "{text} is no serial number: it has pairs of hexadecimal digits"
            ));
        }
        let pairs = (0..text.len()).step_by(2).map(|i| &text[i..i + 2]);
        let bytes = pairs.map(|pair| u8::from_str_radix(pair, 16).expect("two digits"));
        Ok(Self::from_bytes(&bytes.collect::<Vec<_>>()))
    }
}

/// In JSON, they are the same text as everywhere.
macro_rules! as_text {
    ($($type:ty),*) => {
        $(
            impl TryFrom<String> for $type {
                type Error = String;

                fn try_from(text: String) -> Result<Self, String> {
                    text.parse()
                }
            }

            impl From<$type> for String {
                fn from(value: $type) -> Self {
                    value.to_string()
                }
            }
        )*
    };
}

as_text!(Name, Serial);

fn parse(certificate: &[u8]) -> Result<X509Certificate<'_>, String> {
    match X509Certificate::from_der(certificate) {
        Ok((&[], certificate)) => Ok(certificate),
        Ok(_) => Err("something follows after the certificate".into()),
        Err(e) => Err(format!("the certificate is damaged: {e}")),
    }
}

/// Text that somebody else has chosen, for an error message.
fn quoted(text: &str) -> String {
    let start: String = text.chars().take(Name::MAX_LENGTH * 2).collect();
    match start.len() < text.len() {
        true => format!("{start:?}..."),
        false => format!("{text:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{CertificateParams, CustomExtension, Ia5String, KeyPair, SanType};

    fn uri(text: &str) -> SanType {
        SanType::URI(Ia5String::try_from(text).unwrap())
    }

    fn certificate(names: Vec<SanType>) -> Vec<u8> {
        let mut params = CertificateParams::default();
        params.subject_alt_names = names;
        signed(params)
    }

    fn signed(params: CertificateParams) -> Vec<u8> {
        let key = KeyPair::generate().unwrap();
        params.self_signed(&key).unwrap().der().to_vec()
    }

    #[test]
    fn a_name_needs_no_escaping() {
        let longest = "a".repeat(64);
        for good in [
            "a",
            "7",
            "ann",
            "ann.smith",
            "node-1_b",
            "10.0.0.2",
            &longest,
        ] {
            assert_eq!(good.parse::<Name>().unwrap().as_str(), good);
        }
        let too_long = "a".repeat(65);
        for bad in [
            "",
            "Ann",
            ".ann",
            "-ann",
            "_ann",
            "ann smith",
            " ann",
            "ann\n",
            "ann:operator",
            "ann/..",
            "ann%41",
            "ann@example",
            "ännchen",
            "ann\u{0}",
            "2001:db8::1",
            "*.example",
            &too_long,
        ] {
            let error = bad.parse::<Name>().unwrap_err();
            assert!(!error.contains(['\n', '\0']), "{error}");
        }
    }

    #[test]
    fn each_kind_has_its_mark() {
        for kind in Kind::ALL {
            let mark = format!("netanvil:{kind}:node-1");
            let read: Mark = mark.parse().unwrap();
            assert_eq!((read.kind, read.name.as_str()), (*kind, "node-1"));
            assert_eq!(read.to_string(), mark);
        }
        let error = "admin".parse::<Kind>().unwrap_err();
        assert!(error.contains("agent, server, leader"), "{error}");
    }

    #[test]
    fn only_an_exact_mark_is_one() {
        for bad in [
            "",
            "netanvil",
            "netanvil:",
            "netanvil:operator",
            "netanvil:operator:",
            "netanvil::ann",
            "netanvil:admin:ann",
            "netanvil:Operator:ann",
            "netanvil:operator :ann",
            "netanvil:operator:Ann",
            "netanvil:operator:ann:leader",
            "netanvil:operator:ann ",
            " netanvil:operator:ann",
            "Netanvil:operator:ann",
            "netanvil//operator/ann",
            "netanvil:operator,leader:ann",
            "spiffe:operator:ann",
        ] {
            assert!(bad.parse::<Mark>().is_err(), "{bad}");
        }
    }

    #[test]
    fn a_certificate_has_one_mark_or_none() {
        let read = |names: Vec<SanType>| Mark::read(&certificate(names));
        let ann = || uri("netanvil:operator:ann");
        let elsewhere = || uri("spiffe://example/netanvil:leader:x");
        let mark = read(vec![elsewhere(), ann()]).unwrap().unwrap();
        assert_eq!(mark.to_string(), "netanvil:operator:ann");

        let text = |text: &str| Ia5String::try_from(text).unwrap();
        for none in [
            vec![],
            vec![elsewhere()],
            // Only a URI is a mark.
            vec![SanType::DnsName(text("netanvil:operator:ann"))],
            vec![SanType::Rfc822Name(text("netanvil:operator:ann"))],
        ] {
            assert_eq!(read(none), Ok(None));
        }
        for bad in [
            vec![ann(), ann()],
            vec![ann(), uri("netanvil:viewer:bob")],
            vec![ann(), uri("NetAnvil:leader:x")],
            vec![ann(), uri("netanvil")],
            vec![uri("NETANVIL:operator:ann")],
            vec![uri("netanvil:admin:ann")],
            vec![uri("netanvil:operator:Ann Smith")],
        ] {
            assert!(read(bad.clone()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_client_needs_a_mark_and_the_right_usage() {
        use rcgen::ExtendedKeyUsagePurpose::{Any, ClientAuth, ServerAuth};
        let read = |names: &[&str], usages: &[rcgen::ExtendedKeyUsagePurpose]| {
            let mut params = CertificateParams::default();
            params.subject_alt_names = names.iter().copied().map(uri).collect();
            params.extended_key_usages = usages.to_vec();
            Mark::of_client(&signed(params))
        };
        let ann = "netanvil:operator:ann";
        for usages in [&[ClientAuth][..], &[ServerAuth, ClientAuth]] {
            assert_eq!(read(&[ann], usages), Ok(ann.parse().unwrap()));
        }
        // `webpki` accepts the first of these.
        for usages in [&[][..], &[ServerAuth], &[Any]] {
            let error = read(&[ann], usages).unwrap_err();
            assert!(error.contains("for a client"), "{error}");
        }
        let error = read(&["spiffe://example/ann"], &[ClientAuth]).unwrap_err();
        assert!(error.contains("netanvil-cli certs"), "{error}");
        assert!(read(&[ann, ann], &[ClientAuth]).is_err());
    }

    #[test]
    fn a_name_of_the_owner_is_no_mark() {
        let mut params = CertificateParams::default();
        let name = "netanvil:operator:ann";
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, name);
        assert_eq!(Mark::read(&signed(params)), Ok(None));
    }

    #[test]
    fn a_strange_certificate_is_an_error() {
        // A second list of alternative names. Which one counts?
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![uri("netanvil:viewer:ann")];
        let names = b"\x30\x17\x86\x15netanvil:operator:ann".to_vec();
        let more = CustomExtension::from_oid_content(&[2, 5, 29, 17], names);
        params.custom_extensions = vec![more.clone()];
        assert!(Mark::read(&signed(params.clone())).is_err());
        // It is a proper one by itself.
        params.subject_alt_names.clear();
        let mark = Mark::read(&signed(params.clone())).unwrap().unwrap();
        assert_eq!(mark.kind, Kind::Operator);
        // Its content is none.
        let broken = CustomExtension::from_oid_content(&[2, 5, 29, 17], vec![0x30, 0x7f]);
        params.custom_extensions = vec![broken];
        assert!(Mark::read(&signed(params)).is_err());

        let mut good = certificate(vec![uri("netanvil:operator:ann")]);
        assert!(Mark::read(&good[..good.len() - 1]).is_err());
        good.push(0);
        assert!(Mark::read(&good).is_err());
        assert!(Mark::read(b"").is_err());
    }

    #[test]
    fn errors_do_not_repeat_long_texts() {
        let long = "netanvil:".to_owned() + &"x".repeat(10_000);
        let error = Mark::read(&certificate(vec![uri(&long)])).unwrap_err();
        assert!(error.len() < 500, "{error}");
    }

    #[test]
    fn a_serial_number_is_shown_like_that_of_openssl() {
        for (bytes, shown) in [
            (&[0x0a, 0xff][..], "0aff"),
            (&[0, 0xff, 0], "ff00"),
            (&[0, 0, 1], "01"),
            (&[0], "00"),
        ] {
            assert_eq!(Serial::from_bytes(bytes).to_string(), shown);
            assert_eq!(shown.parse(), Ok(Serial::from_bytes(bytes)));
        }
        assert_eq!("00FF".parse(), Ok(Serial::from_bytes(&[0xff])));
        for wrong in ["", "f", "0x", "+1", "ff ", "f\u{e9}"] {
            assert!(wrong.parse::<Serial>().is_err(), "{wrong:?}");
        }
        let mut params = CertificateParams::default();
        params.serial_number = Some(vec![0xfe; 16].into());
        let serial = Serial::read(&signed(params)).unwrap();
        assert_eq!(serial.to_string(), "fe".repeat(16));
    }
}
