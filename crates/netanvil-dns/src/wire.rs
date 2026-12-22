//! Minimal DNS wire format encoder/decoder (RFC 1035).
//!
//! Just enough to build valid queries and to check that a response answers
//! one. Resource records are not parsed.

use netanvil_net::invalid_request;
use netanvil_types::dns_spec::{DnsQueryType, DnsRequestSpec};
use netanvil_types::ExecutionError;

const HEADER_LEN: usize = 12;

/// Longest name on the wire, including length bytes and the root label.
const MAX_NAME_LEN: usize = 255;
const MAX_LABEL_LEN: usize = 63;

/// RCODE for a name that does not exist.
pub const NXDOMAIN: u8 = 3;

/// Encode a DNS query into wire format. Fails if the name cannot be
/// represented.
pub fn encode_query(spec: &DnsRequestSpec) -> Result<Vec<u8>, ExecutionError> {
    let mut buf = Vec::with_capacity(512);

    // Header (12 bytes)
    let txid = if spec.txid != 0 {
        spec.txid
    } else {
        rand::random()
    };
    buf.extend_from_slice(&txid.to_be_bytes()); // ID
    let flags: u16 = if spec.recursion { 0x0100 } else { 0x0000 }; // RD bit
    buf.extend_from_slice(&flags.to_be_bytes()); // Flags
    buf.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT = 1
    buf.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT = 0
    buf.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT = 0

    // ARCOUNT: 1 if DNSSEC (for EDNS OPT record), else 0
    let arcount: u16 = if spec.dnssec { 1 } else { 0 };
    buf.extend_from_slice(&arcount.to_be_bytes());

    // Question section
    encode_domain_name(&mut buf, &spec.query_name)?;
    buf.extend_from_slice(&spec.query_type.wire_value().to_be_bytes()); // QTYPE
    buf.extend_from_slice(&1u16.to_be_bytes()); // QCLASS = IN

    // EDNS OPT record for DNSSEC
    if spec.dnssec {
        buf.push(0); // NAME = root
        buf.extend_from_slice(&41u16.to_be_bytes()); // TYPE = OPT
        buf.extend_from_slice(&4096u16.to_be_bytes()); // UDP payload size
        buf.push(0); // Extended RCODE
        buf.push(0); // EDNS version
        buf.extend_from_slice(&0x8000u16.to_be_bytes()); // DO bit set
        buf.extend_from_slice(&0u16.to_be_bytes()); // RDLENGTH = 0
    }

    Ok(buf)
}

/// What the header of a valid response says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Response {
    /// 0 = NOERROR, 2 = SERVFAIL, 3 = NXDOMAIN, ...
    pub rcode: u8,
    /// The answer did not fit and has to be requested over TCP.
    pub truncated: bool,
}

/// Check that `response` answers `query`, as encoded by [`encode_query`].
pub fn check_response(query: &[u8], response: &[u8]) -> Result<Response, ExecutionError> {
    let invalid = |why: &str| Err(ExecutionError::Protocol(format!("invalid response: {why}")));
    if response.len() < HEADER_LEN {
        return invalid("shorter than a DNS header");
    }
    if response[..2] != query[..2] {
        return invalid("transaction ID does not match");
    }
    if response[2] & 0x80 == 0 {
        return invalid("not marked as response");
    }
    if response[2] & 0x78 != query[2] & 0x78 {
        return invalid("opcode does not match");
    }

    let rcode = response[3] & 0x0F;
    match u16::from_be_bytes([response[4], response[5]]) {
        // Servers that reject a query without parsing it cannot repeat it.
        0 if rcode != 0 => {}
        1 => {
            // Names are compared without regard to case. That cannot confuse
            // length bytes, which are below the letters.
            let name_end = question_name_end(query);
            let question = response.get(HEADER_LEN..name_end + 4);
            let matches = question.is_some_and(|question| {
                let (name, kind) = question.split_at(name_end - HEADER_LEN);
                name.eq_ignore_ascii_case(&query[HEADER_LEN..name_end])
                    && kind == &query[name_end..name_end + 4]
            });
            if !matches {
                return invalid("answers a different question");
            }
        }
        _ => return invalid("wrong number of questions"),
    }
    Ok(Response {
        rcode,
        truncated: response[2] & 0x02 != 0,
    })
}

/// Offset just after the name in the question of a query we encoded.
fn question_name_end(query: &[u8]) -> usize {
    let mut at = HEADER_LEN;
    while query[at] != 0 {
        at += 1 + usize::from(query[at]);
    }
    at + 1
}

/// Name of an RCODE.
pub fn rcode_name(rcode: u8) -> &'static str {
    match rcode {
        0 => "NOERROR",
        1 => "FORMERR",
        2 => "SERVFAIL",
        3 => "NXDOMAIN",
        4 => "NOTIMP",
        5 => "REFUSED",
        6 => "YXDOMAIN",
        7 => "YXRRSET",
        8 => "NXRRSET",
        9 => "NOTAUTH",
        10 => "NOTZONE",
        _ => "unassigned",
    }
}

/// Encode a domain name in DNS wire format (length-prefixed labels). A
/// trailing dot is optional; `"."` and `""` are the root.
fn encode_domain_name(buf: &mut Vec<u8>, name: &str) -> Result<(), ExecutionError> {
    let start = buf.len();
    let labels = name.strip_suffix('.').unwrap_or(name);
    if !labels.is_empty() {
        for label in labels.split('.') {
            if label.is_empty() || label.len() > MAX_LABEL_LEN {
                return Err(invalid_request(format!(
                    "labels of domain name {name:?} must have 1 to {MAX_LABEL_LEN} bytes"
                )));
            }
            buf.push(label.len() as u8);
            buf.extend_from_slice(label.as_bytes());
        }
    }
    buf.push(0); // root label terminator
    if buf.len() - start > MAX_NAME_LEN {
        return Err(invalid_request(format!("domain name {name:?} is too long")));
    }
    Ok(())
}

/// Parse a query type from its string name.
pub fn parse_query_type(s: &str) -> Option<DnsQueryType> {
    DnsQueryType::from_str_name(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode_domain_name() {
        let mut buf = Vec::new();
        encode_domain_name(&mut buf, "example.com").unwrap();
        // 7 "example" 3 "com" 0
        assert_eq!(
            buf,
            vec![7, b'e', b'x', b'a', b'm', b'p', b'l', b'e', 3, b'c', b'o', b'm', 0]
        );
    }

    #[test]
    fn test_encode_query_basic() {
        let spec = DnsRequestSpec {
            server: "8.8.8.8:53".parse().unwrap(),
            query_name: "example.com".to_string(),
            query_type: DnsQueryType::A,
            recursion: true,
            dnssec: false,
            txid: 0x1234,
        };
        let buf = encode_query(&spec).unwrap();

        // Check header
        assert_eq!(buf[0..2], [0x12, 0x34]); // Transaction ID
        assert_eq!(buf[2..4], [0x01, 0x00]); // Flags (RD=1)
        assert_eq!(buf[4..6], [0x00, 0x01]); // QDCOUNT = 1
        assert_eq!(buf[6..8], [0x00, 0x00]); // ANCOUNT = 0

        // Check question section starts after 12-byte header
        assert_eq!(buf[12], 7); // "example" label length
    }

    fn encode_name(name: &str) -> Result<Vec<u8>, ExecutionError> {
        let mut buf = Vec::new();
        encode_domain_name(&mut buf, name).map(|()| buf)
    }

    #[test]
    fn trailing_dot_and_root() {
        assert_eq!(encode_name("a.b.").unwrap(), b"\x01a\x01b\0");
        assert_eq!(encode_name(".").unwrap(), b"\0");
        assert_eq!(encode_name("").unwrap(), b"\0");
    }

    #[test]
    fn names_that_do_not_fit_are_rejected() {
        let label = "x".repeat(63);
        assert!(encode_name(&label).is_ok());
        assert!(encode_name(&"x".repeat(64)).is_err());
        // Would be truncated to a length byte of 0.
        assert!(encode_name(&"x".repeat(256)).is_err());
        assert!(encode_name("a..b").is_err());
        assert!(encode_name(".a").is_err());

        let longest = format!("{label}.{label}.{label}.{}", "x".repeat(61));
        assert_eq!(encode_name(&longest).unwrap().len(), 255);
        assert!(encode_name(&format!("{longest}x")).is_err());
    }

    fn query() -> Vec<u8> {
        encode_query(&DnsRequestSpec {
            server: "8.8.8.8:53".parse().unwrap(),
            query_name: "example.com".to_string(),
            query_type: DnsQueryType::A,
            recursion: true,
            dnssec: false,
            txid: 0x1234,
        })
        .unwrap()
    }

    /// Turn the query into a response and change it.
    fn check(change: impl FnOnce(&mut Vec<u8>)) -> Result<Response, ExecutionError> {
        let mut response = query();
        response[2] |= 0x80;
        change(&mut response);
        check_response(&query(), &response)
    }

    #[test]
    fn matching_responses_are_accepted() {
        let response = |rcode, truncated| Response { rcode, truncated };
        assert_eq!(check(|_| ()).unwrap(), response(0, false));
        assert_eq!(check(|r| r[3] = 0x83).unwrap(), response(3, false));
        assert_eq!(check(|r| r[2] |= 0x02).unwrap(), response(0, true));
        // Different case of the name.
        assert_eq!(check(|r| r[13] = b'E').unwrap(), response(0, false));
        // Rejected unparsed: header only.
        let rejected = check(|r| {
            r[3] = 1;
            r[5] = 0;
            r.truncate(12);
        });
        assert_eq!(rejected.unwrap(), response(1, false));
    }

    #[test]
    fn responses_to_something_else_are_rejected() {
        type Change = fn(&mut Vec<u8>);
        let changes: [(&str, Change); 10] = [
            ("empty", |r| r.clear()),
            ("short header", |r| r.truncate(11)),
            ("transaction ID", |r| r[1] ^= 1),
            ("query instead of response", |r| r[2] &= 0x7F),
            ("opcode", |r| r[2] |= 0x08),
            ("no question", |r| r[5] = 0),
            ("two questions", |r| r[5] = 2),
            ("name", |r| r[13] = b'x'),
            ("type", |r| *r.iter_mut().rev().nth(2).unwrap() = 28),
            ("cut off in the question", |r| r.truncate(20)),
        ];
        for (what, change) in changes {
            assert!(
                matches!(check(change), Err(ExecutionError::Protocol(_))),
                "{what}"
            );
        }
    }
}
