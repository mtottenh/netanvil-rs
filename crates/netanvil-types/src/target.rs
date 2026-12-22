//! Target address syntax and resolution for the socket protocols.

use std::net::{SocketAddr, ToSocketAddrs};

use crate::config::Protocol;
use crate::error::{NetAnvilError, Result};

/// Check the syntax of a target for `protocol` without touching the network.
pub fn check_target(target: &str, protocol: Protocol) -> Result<()> {
    match protocol {
        Protocol::Http => check_http_target(target),
        _ => host_port(target, protocol).map(drop),
    }
}

/// Resolve a `scheme://host:port` or `host:port` target. Blocks on DNS when
/// the host is a name, so this must not be called from an I/O worker's
/// request path.
pub fn resolve_target(target: &str, protocol: Protocol) -> Result<SocketAddr> {
    let addr = host_port(target, protocol)?;
    addr.to_socket_addrs()
        .map_err(|e| invalid(target, protocol, format!("cannot resolve: {e}")))?
        .next()
        .ok_or_else(|| invalid(target, protocol, "host name has no addresses"))
}

/// Resolve every target, failing on the first bad one.
pub fn resolve_targets(targets: &[String], protocol: Protocol) -> Result<Vec<SocketAddr>> {
    targets
        .iter()
        .map(|t| resolve_target(t, protocol))
        .collect()
}

fn invalid(target: &str, protocol: Protocol, why: impl std::fmt::Display) -> NetAnvilError {
    NetAnvilError::Config(format!("invalid {protocol} target '{target}': {why}"))
}

/// Strip an optional `scheme://` prefix and check that `host:port` remains.
fn host_port(target: &str, protocol: Protocol) -> Result<&str> {
    let addr = match target.split_once("://") {
        Some((scheme, rest)) if scheme == protocol.name() => rest,
        Some((scheme, _)) => {
            return Err(invalid(
                target,
                protocol,
                format!("scheme is '{scheme}', expected '{protocol}'"),
            ))
        }
        None => target,
    };
    let (host, port) = addr
        .rsplit_once(':')
        .ok_or_else(|| invalid(target, protocol, "expected HOST:PORT"))?;
    let bracketed = host.starts_with('[') && host.ends_with(']');
    let host_ok = if bracketed {
        host[1..host.len() - 1]
            .parse::<std::net::Ipv6Addr>()
            .is_ok()
    } else {
        !host.is_empty() && !host.contains([':', '/', '@', '[', ']', '?', '#', ' '])
    };
    if !host_ok {
        return Err(invalid(target, protocol, format!("bad host '{host}'")));
    }
    match port.parse::<u16>() {
        Ok(0) => Err(invalid(target, protocol, "port must not be 0")),
        Ok(_) => Ok(addr),
        Err(_) => Err(invalid(target, protocol, format!("bad port '{port}'"))),
    }
}

/// Only the scheme and authority are checked: the HTTP client percent-encodes
/// paths itself, so characters that are unusual there are not errors.
fn check_http_target(target: &str) -> Result<()> {
    let bad = |why: String| Err(invalid(target, Protocol::Http, why));
    let Some((scheme, rest)) = target.split_once("://") else {
        return bad("expected an http:// or https:// URL".into());
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return bad(format!("scheme is '{scheme}', expected 'http' or 'https'"));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    match authority.parse::<http::uri::Authority>() {
        // `Authority` accepts an unparsable port and reports it as absent.
        Ok(a) if a.host().is_empty() => bad("missing host".into()),
        Ok(a) => {
            let after_host = authority.rsplit('@').next().unwrap_or("");
            let port = after_host.strip_prefix(a.host()).unwrap_or("");
            match port.strip_prefix(':') {
                Some(p) if p.parse::<u16>().map_or(true, |p| p == 0) => {
                    bad(format!("bad port '{p}'"))
                }
                _ => Ok(()),
            }
        }
        Err(e) => bad(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_names_and_addresses_resolve() {
        for target in ["tcp://127.0.0.1:80", "127.0.0.1:80", "tcp://[::1]:80"] {
            assert_eq!(resolve_target(target, Protocol::Tcp).unwrap().port(), 80);
        }
        let addr = resolve_target("udp://localhost:9", Protocol::Udp).unwrap();
        assert!(addr.ip().is_loopback());
    }

    #[test]
    fn malformed_socket_targets_are_errors() {
        for target in [
            "",
            "tcp://",
            "tcp://host",
            "tcp://:80",
            "tcp://host:0",
            "tcp://host:99999",
            "tcp://host:port",
            "tcp://host:80/path",
            "tcp://::1:80",
            "udp://host:80",
            "http://host:80",
        ] {
            let err = check_target(target, Protocol::Tcp).unwrap_err().to_string();
            assert!(err.contains(&format!("'{target}'")), "{err}");
        }
    }

    #[test]
    fn http_targets() {
        for target in [
            "http://localhost:8080",
            "https://example.com/a b?q=\u{e9}",
            "HTTP://[::1]:80/x",
            "http://user:pw@host/",
        ] {
            check_target(target, Protocol::Http).unwrap();
        }
        for target in [
            "",
            "localhost:8080",
            "ftp://host/",
            "http://",
            "http:///path",
            "http://host:99999/",
            "http://host:0/",
            "http://ho st/",
            "tcp://127.0.0.1:80",
        ] {
            assert!(check_target(target, Protocol::Http).is_err(), "{target:?}");
        }
    }
}
